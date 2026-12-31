//! Headless smoke test of the whole core: `dibber --smoke` runs this, so the
//! release workflow can prove a built binary works end to end (git, the
//! orchestrator thread, the workflow gates, merging) with no window, no
//! network and no real model. One scripted model plays every role.

use std::collections::HashMap;
use std::path::Path;
use std::sync::Arc;
use std::sync::mpsc::RecvTimeoutError;
use std::time::{Duration, Instant};

use anyhow::{Result, bail};
use serde_json::json;

use crate::autonomy::Autonomy;
use crate::config::{DIBBER_DIR, ProjectConfig, init_project};
use crate::events::{Command, Event};
use crate::git;
use crate::github::GhCli;
use crate::llm::{ChatResponse, Delta, Msg, Provider, ScriptedProvider as S, ToolSpec};
use crate::orchestrator::{OrchestratorConfig, spawn};
use crate::ticket::Status;
use crate::workflow::HumanAction;

/// Every role shares one scripted model, replies in call order.
struct Shared(Arc<S>);

impl Provider for Shared {
    fn chat(&self, m: &[Msg], t: &[ToolSpec], f: &mut dyn FnMut(Delta)) -> Result<ChatResponse> {
        self.0.chat(m, t, f)
    }
    fn model_name(&self) -> String {
        "scripted".into()
    }
}

/// Runs one request through spec, code, review and merge in a throwaway git
/// repo under the system temp dir (removed afterwards). Returns a one-line
/// summary, or an error saying where it got stuck.
pub fn run() -> Result<String> {
    let root = std::env::temp_dir().join(format!("dibber-smoke-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    let repo = root.join("repo");
    std::fs::create_dir_all(&repo)?;
    let result = run_in(&repo, &root.join("worktrees"));
    let _ = std::fs::remove_dir_all(&root);
    result
}

fn run_in(repo: &Path, worktrees: &Path) -> Result<String> {
    git::git(repo, &["init", "-q", "-b", "main"])?;
    git::git(repo, &["config", "user.email", "smoke@example.invalid"])?;
    git::git(repo, &["config", "user.name", "Dibber Smoke"])?;
    git::git(repo, &["config", "core.autocrlf", "false"])?;
    std::fs::write(repo.join("README.md"), "smoke\n")?;
    git::git(repo, &["add", "-A"])?;
    git::git(repo, &["commit", "-q", "-m", "init"])?;
    init_project(repo)?;
    git::commit_path(repo, DIBBER_DIR, "init dibber")?;

    let spec = json!({
        "user_story": "As a visitor, I want a greeting",
        "scenarios": "GIVEN the repo WHEN I read hello.txt THEN it says hello",
        "tickets": [{
            "title": "Add hello file", "user_story": "As a visitor...", "goal": "hello.txt exists",
            "bdd": "GIVEN the repo WHEN I read hello.txt THEN it says hello", "size": "XS"
        }]
    });
    let model = Arc::new(S::new(vec![
        S::call("propose_spec", spec),
        S::call("write_file", json!({"path": "hello.txt", "content": "hello\n"})),
        S::call("submit_for_review", json!({"work_log": "added hello.txt"})),
        S::call("approve", json!({"notes": "matches scenario", "summary": "Visitors are greeted."})),
    ]));
    let mut project = ProjectConfig::load(repo)?;
    project.autonomy = Autonomy::default();
    let cfg = OrchestratorConfig {
        repo: repo.to_path_buf(),
        project,
        worktrees_dir: worktrees.to_path_buf(),
        providers: Arc::new(move |_| Ok(Box::new(Shared(model.clone())) as Box<dyn Provider>)),
        code_host: Arc::new(GhCli),
        reloadable: false,
        secret_vars: Default::default(),
        onboard: false,
        assets: None,
    };
    let started = Instant::now();
    let (handle, events, thread) = spawn(cfg)?;
    handle.send(Command::NewRequest { title: "Greet visitors".into(), text: "Say hello".into() });

    let mut board: HashMap<String, Status> = HashMap::new();
    let mut approved_spec = false;
    let mut approved_merge = false;
    let deadline = started + Duration::from_secs(60);
    let outcome = loop {
        if board.get("T-001") == Some(&Status::Done) {
            break Ok(());
        }
        let left = deadline.saturating_duration_since(Instant::now());
        match events.recv_timeout(left) {
            Ok(Event::Snapshot(ts)) => ts.iter().for_each(|t| {
                board.insert(t.id().to_string(), t.meta.status);
            }),
            Ok(Event::TicketChanged(t)) => {
                board.insert(t.id().to_string(), t.meta.status);
            }
            Ok(Event::Error(e)) => break Err(format!("orchestrator error: {e}")),
            Ok(_) => {}
            Err(RecvTimeoutError::Timeout) => break Err(format!("timed out; board: {board:?}")),
            Err(RecvTimeoutError::Disconnected) => break Err("orchestrator stopped early".into()),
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
    };
    handle.send(Command::Shutdown);
    let _ = thread.join();
    if let Err(e) = outcome {
        bail!("smoke failed: {e}");
    }
    if std::fs::read_to_string(repo.join("hello.txt")).ok().as_deref() != Some("hello\n") {
        bail!("smoke failed: T-001 is done but hello.txt did not land on main");
    }
    Ok(format!("smoke ok: request -> spec -> code -> review -> merge in {:.1}s", started.elapsed().as_secs_f32()))
}

#[cfg(test)]
mod tests {
    #[test]
    fn smoke_runs_a_ticket_to_done() {
        let line = super::run().unwrap();
        assert!(line.starts_with("smoke ok"), "{line}");
    }
}
