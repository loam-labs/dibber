//! Integration test at the crate boundary.
//!
//! This file compiles as a *separate crate* and can therefore only see `pub`
//! items, exactly like `dibber-app` does. It drives the orchestrator through
//! the public API alone — `OrchestratorConfig` + `spawn` + `Handle::send` +
//! `Receiver<Event>` — to prove an outside consumer can run a real ticket from
//! request to merge without touching any internals.
//!
//! The in-module `orchestrator/tests` suite exercises the same flow through
//! private helpers (`git::testutil::temp_repo`, the `World` builder), and
//! `smoke` asserts the final git state. Neither checks that the *shipped*
//! public surface is by itself a complete contract, which is what this does.
//!
//! The scenario is the canonical consumer flow; the assertions focus on what a
//! consumer actually depends on — the event stream, command injection, and a
//! clean shutdown — not just the outcome on disk.

use std::collections::HashMap;
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::mpsc::RecvTimeoutError;
use std::time::{Duration, Instant};

use anyhow::Result;
use serde_json::json;

use dibber_core::autonomy::Autonomy;
use dibber_core::config::{DIBBER_DIR, ProjectConfig, init_project};
use dibber_core::events::{Command, Event};
use dibber_core::git::{self, commit_path};
use dibber_core::github::GhCli;
use dibber_core::llm::{ChatResponse, Delta, Msg, Provider, ScriptedProvider, ToolSpec};
use dibber_core::orchestrator::{OrchestratorConfig, spawn};
use dibber_core::ticket::Status;
use dibber_core::workflow::HumanAction;

/// One scripted model plays every role, replying in call order.
struct Shared(Arc<ScriptedProvider>);

impl Provider for Shared {
    fn chat(&self, m: &[Msg], t: &[ToolSpec], f: &mut dyn FnMut(Delta)) -> Result<ChatResponse> {
        self.0.chat(m, t, f)
    }
    fn model_name(&self) -> String {
        "scripted".into()
    }
}

/// A hermetic project root under the system temp dir. The name carries the
/// test tag, the process id, a per-process counter and the clock, so parallel
/// `cargo test` runs and repeated runs never collide on the git lock.
fn temp_root(tag: &str) -> std::path::PathBuf {
    static SEQ: AtomicUsize = AtomicUsize::new(0);
    let seq = SEQ.fetch_add(1, Ordering::SeqCst);
    let nanos = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos();
    let root = std::env::temp_dir().join(format!("dibber-boundary-{tag}-{}-{seq}-{nanos}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    root
}

/// Initialise a git repo with a committed `.dibber/` project, like a real one.
fn init_repo(root: &Path) -> std::path::PathBuf {
    let repo = root.join("repo");
    std::fs::create_dir_all(&repo).unwrap();
    git::git(&repo, &["init", "-q", "-b", "main"]).unwrap();
    git::git(&repo, &["config", "user.email", "boundary@example.invalid"]).unwrap();
    git::git(&repo, &["config", "user.name", "Dibber Boundary"]).unwrap();
    git::git(&repo, &["config", "core.autocrlf", "false"]).unwrap();
    std::fs::write(repo.join("README.md"), "boundary\n").unwrap();
    git::git(&repo, &["add", "-A"]).unwrap();
    git::git(&repo, &["commit", "-q", "-m", "init"]).unwrap();
    init_project(&repo).unwrap();
    commit_path(&repo, DIBBER_DIR, "init dibber").unwrap();
    repo
}

/// The public config a consumer builds to inject a test model. Mirrors what
/// `dibber-app` assembles, minus the real provider.
fn config(repo: &Path, worktrees: std::path::PathBuf, model: Arc<ScriptedProvider>) -> OrchestratorConfig {
    let mut project = ProjectConfig::load(repo).unwrap();
    project.autonomy = Autonomy::default();
    OrchestratorConfig {
        repo: repo.to_path_buf(),
        project,
        worktrees_dir: worktrees,
        providers: Arc::new(move |_| Ok(Box::new(Shared(model.clone())) as Box<dyn Provider>)),
        code_host: Arc::new(GhCli),
        reloadable: false,
        secret_vars: Default::default(),
        onboard: false,
        assets: None,
    }
}

#[test]
fn the_public_api_alone_drives_a_request_to_merge() {
    let root = temp_root("lifecycle");
    let repo = init_repo(&root);
    let worktrees = root.join("worktrees");

    let spec = json!({
        "user_story": "As a visitor, I want a greeting",
        "scenarios": "GIVEN the repo WHEN I read hello.txt THEN it says hello",
        "tickets": [{
            "title": "Add hello file", "user_story": "As a visitor...", "goal": "hello.txt exists",
            "bdd": "GIVEN the repo WHEN I read hello.txt THEN it says hello", "size": "XS"
        }]
    });
    let model = Arc::new(ScriptedProvider::new(vec![
        ScriptedProvider::call("propose_spec", spec),
        ScriptedProvider::call("write_file", json!({"path": "hello.txt", "content": "hello\n"})),
        ScriptedProvider::call("submit_for_review", json!({"work_log": "added hello.txt"})),
        ScriptedProvider::call("approve", json!({"notes": "matches scenario", "summary": "Visitors are greeted."})),
    ]));

    let started = Instant::now();
    let (handle, events, thread) = spawn(config(&repo, worktrees, model)).expect("spawn via the public API");
    handle.send(Command::NewRequest { title: "Greet visitors".into(), text: "Say hello".into() });

    let mut board: HashMap<String, Status> = HashMap::new();
    let mut saw_snapshot = false;
    let mut saw_ticket_changed = false;
    let mut approved_spec = false;
    let mut approved_merge = false;
    let deadline = started + Duration::from_secs(60);

    loop {
        if board.get("T-001") == Some(&Status::Done) {
            break;
        }
        let left = deadline.saturating_duration_since(Instant::now());
        match events.recv_timeout(left) {
            Ok(Event::Snapshot(ts)) => {
                saw_snapshot = true;
                for t in ts.iter() {
                    board.insert(t.id().to_string(), t.meta.status);
                }
            }
            Ok(Event::TicketChanged(t)) => {
                saw_ticket_changed = true;
                board.insert(t.id().to_string(), t.meta.status);
            }
            Ok(Event::Error(e)) => panic!("orchestrator reported an error over the public channel: {e}"),
            Ok(_) => {}
            Err(RecvTimeoutError::Timeout) => panic!("timed out driving the public API; board: {board:?}"),
            Err(RecvTimeoutError::Disconnected) => panic!("orchestrator channel closed before the ticket finished"),
        }
        if !approved_spec && board.get("R-001") == Some(&Status::SpecReview) {
            approved_spec = true;
            handle.send(Command::Human {
                ticket: "R-001".into(),
                action: HumanAction::ApproveSpec { note: String::new() },
            });
        }
        if !approved_merge && board.get("T-001") == Some(&Status::MergeReview) {
            approved_merge = true;
            handle.send(Command::Human { ticket: "T-001".into(), action: HumanAction::ApproveMerge });
        }
    }

    // What a consumer relies on: a snapshot on startup, per-ticket updates as
    // work moves, and its own decisions accepted through the same channel.
    assert!(saw_snapshot, "a consumer expects an initial Snapshot");
    assert!(saw_ticket_changed, "a consumer expects TicketChanged events");
    assert!(approved_spec, "the spec-approval decision should have been reached");
    assert!(approved_merge, "the merge-approval decision should have been reached");

    // A clean shutdown is part of the contract: the thread must exit on request.
    handle.send(Command::Shutdown);
    assert!(thread.join().is_ok(), "the orchestrator thread should shut down without panicking");

    // The outcome the whole flow exists for.
    assert_eq!(
        std::fs::read_to_string(repo.join("hello.txt")).ok().as_deref(),
        Some("hello\n"),
        "hello.txt should land on main"
    );

    let _ = std::fs::remove_dir_all(&root);
}
