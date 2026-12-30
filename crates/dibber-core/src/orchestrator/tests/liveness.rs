//! Stopping, stalls, locking, and restart recovery.

use super::*;

/// A model that thinks forever (until cancelled).
pub(super) struct Slow;
impl Provider for Slow {
    fn chat(&self, _: &[Msg], _: &[ToolSpec], f: &mut dyn FnMut(Delta)) -> Result<ChatResponse> {
        std::thread::sleep(Duration::from_millis(50));
        f(Delta::Thinking("still thinking"));
        Ok(S::say("hmm"))
    }
    fn model_name(&self) -> String {
        "slow".into()
    }
}

#[test]
fn stop_now_requeues_and_stays_paused_across_restart() {
    let repo = temp_repo("stop");
    init_project(&repo).unwrap();
    git::commit_path(&repo, DIBBER_DIR, "init").unwrap();
    let cfg = |repo: &PathBuf| OrchestratorConfig {
        repo: repo.clone(),
        project: ProjectConfig::load(repo).unwrap(),
        worktrees_dir: std::env::temp_dir().join(format!("dibber-wt-stop-{}", std::process::id())),
        providers: Arc::new(|_| Ok(Box::new(Slow) as Box<dyn Provider>)),
        code_host: Arc::new(GhCli),
        reloadable: false,
        secret_vars: Default::default(),
        onboard: false,
        assets: None,
    };
    let (handle, events, thread) = spawn(cfg(&repo)).unwrap();
    let mut w = World {
        repo: repo.clone(),
        handle,
        events,
        board: HashMap::new(),
        log: Arc::default(),
        ceremonies: vec![],
        runnable: false,
        merges_wait: None,
    };
    w.handle.send(Command::NewRequest { title: "x".into(), text: "y".into() });
    w.wait("R-001", Status::Refining);
    w.handle.send(Command::StopNow);
    w.wait("R-001", Status::Intake); // back in the queue, not escalated
    assert!(paused_marker(&repo).exists());
    w.handle.send(Command::Shutdown);
    thread.join().unwrap();

    // Restart: still paused, so nothing gets picked up.
    let (handle, events, _) = spawn(cfg(&repo)).unwrap();
    let paused = events.iter().find_map(|e| if let Event::Paused(p) = e { Some(p) } else { None });
    assert_eq!(paused, Some(true));
    handle.send(Command::SetPaused(false));
    let mut w = World {
        repo: repo.clone(),
        handle,
        events,
        board: HashMap::new(),
        log: Arc::default(),
        ceremonies: vec![],
        runnable: false,
        merges_wait: None,
    };
    w.wait("R-001", Status::Refining); // resumes where it left off
    assert!(!paused_marker(&repo).exists());
    w.handle.send(Command::Shutdown);
}

/// A model server that never answers and ignores cancel.
pub(super) struct Hung;
impl Provider for Hung {
    fn chat(&self, _: &[Msg], _: &[ToolSpec], _: &mut dyn FnMut(Delta)) -> Result<ChatResponse> {
        std::thread::sleep(Duration::from_secs(120));
        Ok(S::say("too late"))
    }
    fn model_name(&self) -> String {
        "hung".into()
    }
}

/// The watchdog stops a silent run, gives up on its thread when it doesn't
/// come back, and hands the ticket to the human saying what it was doing.
#[test]
fn stalled_run_is_stopped_and_handed_to_the_human() {
    let repo = temp_repo("stall");
    init_project(&repo).unwrap();
    git::commit_path(&repo, DIBBER_DIR, "init").unwrap();
    let mut project = ProjectConfig::load(&repo).unwrap();
    project.stall_secs = 1;
    let cfg = OrchestratorConfig {
        repo: repo.clone(),
        project,
        worktrees_dir: std::env::temp_dir().join(format!("dibber-wt-stall-{}", std::process::id())),
        providers: Arc::new(|_| Ok(Box::new(Hung) as Box<dyn Provider>)),
        code_host: Arc::new(GhCli),
        reloadable: false,
        secret_vars: Default::default(),
        onboard: false,
        assets: None,
    };
    let (handle, events, _) = spawn(cfg).unwrap();
    let mut w = World {
        repo,
        handle,
        events,
        board: HashMap::new(),
        log: Arc::default(),
        ceremonies: vec![],
        runnable: false,
        merges_wait: None,
    };
    w.handle.send(Command::NewRequest { title: "x".into(), text: "y".into() });
    let t = w.wait("R-001", Status::NeedsHuman);
    let e = t.meta.escalation.expect("escalated");
    assert!(e.summary.contains("No progress for 1 second while waiting for the model"), "{}", e.summary);
    w.handle.send(Command::Shutdown);
}

#[test]
fn second_orchestrator_on_same_project_is_refused() {
    let repo = temp_repo("lock");
    init_project(&repo).unwrap();
    let cfg = || OrchestratorConfig {
        repo: repo.clone(),
        project: ProjectConfig::load(&repo).unwrap(),
        worktrees_dir: std::env::temp_dir().join("dibber-wt-lock"),
        providers: Arc::new(|_| anyhow::bail!("none")),
        code_host: Arc::new(GhCli),
        reloadable: false,
        secret_vars: Default::default(),
        onboard: false,
        assets: None,
    };
    let (h, _ev, t) = spawn(cfg()).unwrap();
    let err = spawn(cfg()).err().expect("second open must fail").to_string();
    assert!(err.contains("already open"), "{err}");
    h.send(Command::Shutdown);
    t.join().unwrap();
    assert!(spawn(cfg()).is_ok(), "lock is released after shutdown");
}

#[test]
fn restart_releases_interrupted_claims() {
    let repo = temp_repo("recover");
    init_project(&repo).unwrap();
    let mut b = Board::load(&repo).unwrap();
    let mut t = b.create(Kind::Task, "half done", Status::Todo).unwrap();
    workflow::start_claim(&mut t).unwrap(); // in_progress, as if we crashed mid-run
    b.save(t).unwrap();

    let cfg = OrchestratorConfig {
        repo: repo.clone(),
        project: ProjectConfig::load(&repo).unwrap(),
        worktrees_dir: std::env::temp_dir().join(format!("dibber-wt-recover-{}", std::process::id())),
        providers: Arc::new(|_| anyhow::bail!("no models in this test")),
        code_host: Arc::new(GhCli),
        reloadable: false,
        secret_vars: Default::default(),
        onboard: false,
        assets: None,
    };
    let (handle, events, _) = spawn(cfg).unwrap();
    handle.send(Command::SetPaused(true)); // don't start new work
    let snap = events.iter().find_map(|e| if let Event::Snapshot(s) = e { Some(s) } else { None }).unwrap();
    assert_eq!(snap[0].meta.status, Status::Todo);
    handle.send(Command::Shutdown);
}
