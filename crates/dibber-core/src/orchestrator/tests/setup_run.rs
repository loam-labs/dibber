//! Onboarding and setup: the setup card and the first commit.

use super::*;

/// A command that succeeds in whichever shell the tests run in.
pub(super) fn passing_check() -> String {
    if ProjectConfig::default().shell_prefix()[0] == "cmd" { "exit 0".into() } else { "true".into() }
}

#[test]
fn a_new_project_is_set_up_by_one_card_you_approve() {
    let (pass, fail) = (passing_check(), failing_check());
    let args = json!({
        "checks": [pass, fail],
        "preview": {"setup": pass, "start": "serve --port {port}", "url": "http://localhost:{port}/"},
        "agents_md": "# AGENTS.md\n\nRun the checks.",
        "notes": "A tiny repo: one check passes, one fails."
    });
    // No checks and no preview, and code on the base: the setup run starts by itself.
    let mut w = World::launched("onboard", S::new(vec![S::call("propose_setup", args)]), |_| {}, commit_source, true);
    let card = w.wait_until("T-001", "the setup card", |t| t.meta.setup.is_some());
    assert_eq!((card.meta.kind, card.meta.status), (Kind::Proposal, Status::Backlog), "it waits for you");
    let shown = card.section(sections::SETUP).unwrap();
    assert!(shown.contains(&format!("- ✓ `{pass}`")) && shown.contains(&format!("- ✗ `{fail}`")), "{shown}");
    assert!(shown.contains("(preview setup)"), "the setup command was run too:\n{shown}");
    assert!(shown.contains(&format!("checks = [\"{pass}\", \"{fail}\"]")), "the exact TOML:\n{shown}");
    assert!(shown.contains("[preview]") && shown.contains("start = \"serve --port {port}\""), "{shown}");
    assert!(card.section(sections::AGENTS_DRAFT).unwrap().contains("    # AGENTS.md"), "the draft, indented");
    assert!(card.section(sections::CONTEXT).unwrap().contains("one check passes"), "the notes");
    // Nothing is written until you approve, and the run itself never changed anything.
    assert!(ProjectConfig::load(&w.repo).unwrap().checks.is_empty());
    assert!(!w.repo.join("AGENTS.md").exists());
    // It is in the Inbox, and you can approve it right there.
    let est = crate::forecast::Estimates::guesses(&crate::config::ForecastConfig::default());
    let items = crate::inbox::items([&card], &crate::config::PriorityConfig::default(), &est);
    assert_eq!((items.len(), items[0].ask.as_str()), (1, "Approve this project's setup"));
    assert_eq!(items[0].actions[0].action, HumanAction::Promote);

    // Approving writes the settings and files the AGENTS.md chore (paused, so no agent takes it yet).
    w.handle.send(Command::SetPaused(true));
    w.human("T-001", HumanAction::Promote);
    let done = w.wait("T-001", Status::Done);
    let p = ProjectConfig::load(&w.repo).unwrap();
    assert_eq!(p.checks, vec![pass.clone(), fail.clone()], "failed checks are applied too: you approved them");
    assert_eq!((p.preview.setup.as_str(), p.preview.start.as_str()), (pass.as_str(), "serve --port {port}"));
    assert!(!p.onboarding.fingerprint.is_empty(), "the base it looked at is recorded");
    assert!(done.section(sections::SUMMARY).unwrap().contains("Filed T-002"), "{:?}", done.section(sections::SUMMARY));
    let chore = w.wait_until("T-002", "the AGENTS.md chore", |t| t.meta.title == onboarding::AGENTS_TITLE);
    assert_eq!((chore.meta.kind, chore.meta.status), (Kind::Chore, Status::Todo));
    assert!(chore.section(sections::CONTEXT).unwrap().contains("    # AGENTS.md"));
    assert!(!w.repo.join("AGENTS.md").exists(), "AGENTS.md goes through a branch, never written directly");
    assert!(
        git::git(&w.repo, &["log", "--format=%s"]).unwrap().contains("dibber: T-001"),
        "committed with the other .dibber/ changes"
    );
    assert_eq!(
        git::git(&w.repo, &["status", "--porcelain", "--", ".dibber"]).unwrap().trim(),
        "",
        "nothing left uncommitted"
    );
    w.handle.send(Command::Shutdown);

    // A second start doesn't set the project up again.
    let cfg = || OrchestratorConfig {
        repo: w.repo.clone(),
        project: ProjectConfig::load(&w.repo).unwrap(),
        worktrees_dir: std::env::temp_dir().join(format!("dibber-wt-onboard-{}", std::process::id())),
        providers: Arc::new(|_| Ok(Box::new(Shared(Arc::new(S::new(vec![])))) as Box<dyn Provider>)),
        code_host: Arc::new(GhCli),
        reloadable: false,
        secret_vars: Default::default(),
        onboard: true,
        assets: None,
    };
    let deadline = Instant::now() + Duration::from_secs(10);
    let (handle, events, _) = loop {
        match spawn(cfg()) {
            Ok(started) => break started,
            Err(e) => assert!(Instant::now() < deadline, "the first orchestrator never let go: {e:#}"),
        }
        std::thread::sleep(Duration::from_millis(100));
    };
    // Wait out a quiet moment: the setup run would have started within it.
    while let Ok(e) = events.recv_timeout(Duration::from_millis(1500)) {
        assert!(!matches!(e, Event::RunStarted { .. }), "no run starts by itself: {e:?}");
    }
    let fp = onboarding::fingerprint(&w.repo, "main");
    assert_eq!(onboarding::due(&ProjectConfig::load(&w.repo).unwrap(), &fp), onboarding::Due::No);
    handle.send(Command::Shutdown);
}

#[test]
fn after_the_walking_skeleton_a_passing_setup_applies_by_itself() {
    let pass = passing_check();
    let args = json!({"checks": [pass], "notes": "The skeleton's test runner."});
    let mut w = World::launched(
        "onboard-skeleton",
        S::new(vec![S::call("propose_setup", args)]),
        |p| p.preview = Default::default(), // not known yet when Dibber started
        |repo| {
            commit_source(repo);
            ProjectConfig::set_in_table(repo, "preview", "start", "serve").unwrap();
            let skeleton = Ticket::new("T-001", "Walking skeleton: a page", Kind::Task, Status::Done);
            Board::load(repo).unwrap().save(skeleton).unwrap();
        },
        true,
    );
    let card = w.wait("T-002", Status::Done);
    assert!(
        card.section(sections::SUMMARY).unwrap().contains("Applied automatically"),
        "{:?}",
        card.section(sections::SUMMARY)
    );
    assert_eq!(ProjectConfig::load(&w.repo).unwrap().checks, vec![pass], "no click needed");
    w.pump("the Run button", |w| w.runnable);
    w.handle.send(Command::Shutdown);
}

/// The coffee store: T-001's skeleton merged and T-002 took the only slot
/// before the setup run, so it was built with no checks and no preview.
/// The next ticket now waits until setup has applied.
#[test]
fn the_ticket_after_the_skeleton_waits_for_setup() {
    let pass = passing_check();
    let setup = json!({"checks": [pass], "notes": "The skeleton's test runner."});
    let esc = json!({"summary": "s", "decision": "d", "options": [{"label": "a"}]});
    let mut w = World::launched(
        "onboard-first",
        S::new(vec![S::call("propose_setup", setup), S::call("escalate", esc)]),
        |p| p.max_parallel = 1,
        |repo| {
            commit_source(repo);
            let mut board = Board::load(repo).unwrap();
            board.save(Ticket::new("T-001", "Walking skeleton: a page", Kind::Task, Status::Done)).unwrap();
            let mut next = Ticket::new("T-002", "Catalog", Kind::Task, Status::Todo);
            next.meta.depends_on = vec!["T-001".into()];
            board.save(next).unwrap();
        },
        true,
    );
    w.wait("T-002", Status::NeedsHuman);
    let log = w.log.lock().unwrap().clone();
    let applied = log.iter().position(|l| l == "T-003 done").expect("the setup card applied");
    let started = log.iter().position(|l| l == "T-002 in_progress").expect("T-002 started");
    assert!(applied < started, "setup applied before T-002 started: {log:?}");
    assert_eq!(ProjectConfig::load(&w.repo).unwrap().checks, vec![pass]);
    w.handle.send(Command::Shutdown);
}

/// A source file on the base branch, so setup has something to set up.
pub(super) fn commit_source(repo: &Path) {
    std::fs::write(
        repo.join("main.txt"),
        "code
",
    )
    .unwrap();
    git::commit_all(repo, "some code").unwrap();
}

#[test]
fn setup_waits_for_code_and_runs_again_when_the_setup_files_change() {
    let args = json!({"checks": [passing_check()], "notes": "One check."});
    let mut w = World::launched("onboard-wait", S::new(vec![S::call("propose_setup", args)]), |_| {}, |_| {}, true);
    // An empty repo (a README and .dibber/): nothing to set up, so nothing starts.
    while let Ok(e) = w.events.recv_timeout(Duration::from_millis(1500)) {
        assert!(!matches!(e, Event::RunStarted { .. }), "no setup run on an empty repo: {e:?}");
    }
    // The walking skeleton lands (here: by hand) with a manifest: setup runs by itself.
    std::fs::write(
        w.repo.join("package.json"),
        "{}
",
    )
    .unwrap();
    git::commit_all(&w.repo, "skeleton").unwrap();
    w.handle.send(Command::Reload);
    let card = w.wait_until("T-001", "the setup card", |t| t.meta.setup.is_some());
    assert_eq!(card.meta.status, Status::Backlog);
    // Recorded right after the card is saved.
    let want = onboarding::fingerprint(&w.repo, "main").hash;
    let deadline = Instant::now() + Duration::from_secs(10);
    while ProjectConfig::load(&w.repo).unwrap().onboarding.fingerprint != want {
        assert!(Instant::now() < deadline, "the base it looked at was never recorded");
        std::thread::sleep(Duration::from_millis(50));
    }
    w.handle.send(Command::Shutdown);
}

#[test]
fn the_setup_card_keeps_what_you_already_set() {
    let pass = passing_check();
    let args = json!({
        "checks": [pass],
        "preview": {"start": "serve --port {port}"},
        "notes": "The repo's CI runs `make test`."
    });
    let before = |repo: &Path| {
        let path = ProjectConfig::path(repo);
        let text = std::fs::read_to_string(&path).unwrap();
        let text = text.replace("checks = []", "# what CI runs\nchecks = [\"make test\"]");
        std::fs::write(path, text).unwrap();
    };
    // Already has checks, so nothing starts by itself; the button runs it anyway.
    let mut w = World::launched("onboard-kept", S::new(vec![S::call("propose_setup", args)]), |_| {}, before, true);
    w.handle.send(Command::RunOnboarding);
    let card = w.wait_until("T-001", "the setup card", |t| t.meta.setup.is_some());
    assert_eq!(card.meta.title, "Update the project setup: the Run button", "it says what it would change");
    let shown = card.section(sections::SETUP).unwrap();
    assert!(
        shown.contains("**Kept, because you already set it:**") && shown.contains("`checks`: you have 1 already"),
        "{shown}"
    );
    let written = shown.split("```toml").nth(1).and_then(|s| s.split("```").next()).unwrap_or_default();
    assert!(!written.contains("checks"), "your checks are not in what gets written:\n{shown}");
    assert!(written.contains("[preview]\nstart = \"serve --port {port}\""), "{shown}");

    w.human("T-001", HumanAction::Promote);
    w.wait("T-001", Status::Done);
    let text = std::fs::read_to_string(ProjectConfig::path(&w.repo)).unwrap();
    assert!(text.contains("# what CI runs\nchecks = [\"make test\"]"), "{text}");
    let p = ProjectConfig::load(&w.repo).unwrap();
    assert_eq!((p.checks, p.preview.start.as_str()), (vec!["make test".to_string()], "serve --port {port}"));
    w.handle.send(Command::Shutdown);
}

#[test]
fn a_folder_with_files_gets_its_first_commit_and_work_starts() {
    // Your files, no commit yet: Dibber commits them (minus secrets and build output) and carries on.
    let repo = std::env::temp_dir().join(format!("dibber-git-nocommit-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&repo);
    std::fs::create_dir_all(&repo).unwrap();
    git::git(&repo, &["init", "-q", "-b", "main"]).unwrap();
    git::git(&repo, &["config", "user.email", "dibber@example.invalid"]).unwrap();
    git::git(&repo, &["config", "user.name", "Dibber Test"]).unwrap();
    std::fs::write(
        repo.join("app.txt"),
        "my app
",
    )
    .unwrap();
    init_project(&repo).unwrap();
    Board::load(&repo).unwrap().create(Kind::Task, "Add hello file", Status::Todo).unwrap();

    let model = Arc::new(S::new(vec![
        S::call(
            "write_file",
            json!({"path": "hello.txt", "content": "hello
"}),
        ),
        S::call("submit_for_review", json!({"work_log": "added hello.txt"})),
        S::call("approve", json!({"notes": "ok", "summary": "Visitors are greeted."})),
    ]));
    let cfg = OrchestratorConfig {
        repo: repo.clone(),
        project: ProjectConfig::load(&repo).unwrap(),
        worktrees_dir: std::env::temp_dir().join(format!("dibber-wt-nocommit-{}", std::process::id())),
        providers: Arc::new(move |_| Ok(Box::new(Shared(model.clone())) as Box<dyn Provider>)),
        code_host: Arc::new(GhCli),
        reloadable: false,
        secret_vars: Default::default(),
        onboard: false,
        assets: None,
    };
    let (handle, events, _) = spawn(cfg).unwrap();
    let setup = events.iter().find_map(|e| if let Event::Setup(s) = e { Some(s) } else { None }).unwrap();
    assert!(setup.code_ready, "{:?}", setup.issues);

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
    let t = w.wait("T-001", Status::MergeReview);
    assert!(t.meta.escalation.is_none());
    let log = git::git(&repo, &["log", "--oneline"]).unwrap();
    assert!(log.contains("Initial commit"), "{log}");
    assert!(git::git(&repo, &["ls-files", "app.txt"]).unwrap().contains("app.txt"));
    w.handle.send(Command::Shutdown);
}
