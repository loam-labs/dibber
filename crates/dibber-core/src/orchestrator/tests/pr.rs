//! GitHub PR mode: opening, reviews, CI, screenshots.

use super::*;

/// A pretend GitHub: records opened PRs; the test decides their state.
#[derive(Default)]
pub(super) struct FakeHost {
    opened: Mutex<Vec<String>>,
    bodies: Mutex<Vec<String>>,
    state: Mutex<Option<PrState>>,
    /// What `failed_log` says (the tail of a failed CI log).
    log: Mutex<Option<String>>,
    /// The PM's reviews on the PR, and the PRs Dibber merged for them.
    reviews: Mutex<Vec<crate::github::PrReview>>,
    merged: Mutex<Vec<String>>,
}

impl CodeHost for FakeHost {
    fn reviews(&self, _: &Path, _: &str) -> Result<Vec<crate::github::PrReview>> {
        Ok(self.reviews.lock().unwrap().clone())
    }
    fn merge_pr(&self, _: &Path, url: &str) -> Result<()> {
        self.merged.lock().unwrap().push(url.to_string());
        Ok(())
    }
    fn ready(&self, _: &Path, _: &str) -> std::result::Result<(), String> {
        Ok(())
    }
    fn open_pr(&self, _: &Path, pr: &NewPr) -> Result<String> {
        self.opened.lock().unwrap().push(format!("{} -> {}: {}", pr.branch, pr.base, pr.title));
        self.bodies.lock().unwrap().push(pr.body.to_string());
        Ok("https://example.invalid/pull/1".into())
    }
    fn pr_state(&self, _: &Path, _: &str) -> Result<PrState> {
        Ok(self.state.lock().unwrap().clone().unwrap_or(PrState::Open { conflicting: false, checks: Checks::None }))
    }
    fn failed_log(&self, _: &Path, _: &crate::github::FailedCheck) -> Result<Option<String>> {
        Ok(self.log.lock().unwrap().clone())
    }
}

/// A project with `merge = "github_pr"`, a bare "GitHub" remote, a
/// local-only ticket commit on main, and T-001 coded and reviewed.
pub(super) fn pr_world(name: &str, initial: Option<PrState>) -> (World, Arc<FakeHost>, PathBuf) {
    pr_world_with(
        name,
        initial,
        vec![
            S::call(
                "write_file",
                json!({"path": "hello.txt", "content": "hello
"}),
            ),
            S::call("submit_for_review", json!({"work_log": "added hello.txt"})),
            S::call("approve", json!({"notes": "ok", "summary": "Visitors are greeted."})),
        ],
    )
}

pub(super) fn pr_world_with(
    name: &str,
    initial: Option<PrState>,
    script: Vec<ChatResponse>,
) -> (World, Arc<FakeHost>, PathBuf) {
    let repo = temp_repo(name);
    let remote = std::env::temp_dir().join(format!("dibber-git-{name}-remote-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&remote);
    git::git(&repo, &["init", "-q", "--bare", "-b", "main", &remote.to_string_lossy()]).unwrap();
    git::git(&repo, &["remote", "add", "origin", &remote.to_string_lossy()]).unwrap();
    git::git(&repo, &["push", "-q", "origin", "main"]).unwrap();
    init_project(&repo).unwrap();
    let mut b = Board::load(&repo).unwrap();
    b.create(Kind::Task, "Add hello file", Status::Todo).unwrap();
    git::commit_path(&repo, DIBBER_DIR, "init dibber").unwrap();

    let host = Arc::new(FakeHost { state: Mutex::new(initial), ..Default::default() });
    let model = Arc::new(S::new(script));
    let mut project = ProjectConfig::load(&repo).unwrap();
    project.merge = MergeMode::GithubPr;
    let cfg = OrchestratorConfig {
        repo: repo.clone(),
        project,
        worktrees_dir: std::env::temp_dir().join(format!("dibber-wt-{name}-{}", std::process::id())),
        providers: Arc::new(move |_| Ok(Box::new(Shared(model.clone())) as Box<dyn Provider>)),
        code_host: host.clone(),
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
    w.wait("T-001", Status::MergeReview);
    (w, host, remote)
}

#[test]
fn a_github_review_changes_a_waiting_pr() {
    use crate::github::PrReview;
    use crate::workflow::{ReviewComment, ReviewVerdict};
    let (mut w, host, _) = pr_world("prreview", None);
    w.human("T-001", HumanAction::ApproveMerge);
    w.wait_until("T-001", "pr opened", |t| t.meta.pr.is_some());

    // An approval merges the PR (the fake host then reports it merged elsewhere: not needed here).
    host.reviews.lock().unwrap().push(PrReview {
        id: 3,
        verdict: ReviewVerdict::Approve,
        note: "ship it".into(),
        comments: vec![],
    });
    w.handle.send(Command::Reload);
    w.wait_until("T-001", "approval handled", |t| t.meta.pr_review_seen == 3);
    // The ticket is saved before the merge call, so give the call a moment.
    let start = std::time::Instant::now();
    while host.merged.lock().unwrap().is_empty() && start.elapsed() < std::time::Duration::from_secs(10) {
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
    assert_eq!(host.merged.lock().unwrap().as_slice(), ["https://example.invalid/pull/1"]);

    // Requested changes (with a line comment) go back to the coder, once.
    host.reviews.lock().unwrap().push(PrReview {
        id: 4,
        verdict: ReviewVerdict::RequestChanges,
        note: String::new(),
        comments: vec![ReviewComment { file: "hello.txt".into(), line: 1, end_line: None, body: "say hi".into() }],
    });
    w.handle.send(Command::Reload);
    let t = w.wait_until("T-001", "changes requested", |t| t.meta.status == Status::ChangesRequested);
    assert_eq!((t.meta.pr_review_seen, t.meta.open_items.clone()), (4, vec!["P1".to_string()]));
    assert_eq!(host.merged.lock().unwrap().len(), 1, "the approval isn't acted on twice");
}

#[test]
fn github_pr_waits_for_the_merge_then_finishes() {
    let (mut w, host, remote) = pr_world("pr", None);
    let repo = w.repo.clone();
    w.human("T-001", HumanAction::ApproveMerge);
    let t = w.wait_until("T-001", "pr opened", |t| t.meta.pr.is_some());
    assert_eq!(t.meta.status, Status::Merging, "waits for the PR");
    assert_eq!(host.opened.lock().unwrap().as_slice(), ["dibber/T-001 -> main: Add hello file"]);

    // The pushed branch carries only code, not the local .dibber commits.
    let files = git::git(&remote, &["diff", "--name-only", "main", "dibber/T-001"]).unwrap();
    assert_eq!(files.trim(), "hello.txt");

    // Someone merges the PR on "GitHub"; a refresh notices.
    git::git(&remote, &["update-ref", "refs/heads/main", "refs/heads/dibber/T-001"]).unwrap();
    *host.state.lock().unwrap() = Some(PrState::Merged { commit: Some("abc123".into()) });
    w.handle.send(Command::Reload);
    let t = w.wait("T-001", Status::Done);
    assert!(t.section(sections::SUMMARY).unwrap().contains("https://example.invalid/pull/1 as abc123"));

    // Local main caught up, the ticket branch and worktree are gone.
    assert_eq!(
        std::fs::read_to_string(repo.join("hello.txt")).unwrap(),
        "hello
"
    );
    assert!(!git::branch_exists(&repo, "dibber/T-001"));
    w.handle.send(Command::Shutdown);
}

#[test]
fn approved_skill_opens_a_pr_and_leaves_the_base_alone() {
    let (mut w, host, remote) = pr_world("prskill", None);
    let repo = w.repo.clone();
    let draft = crate::workflow::SkillDraft {
        action: crate::ticket::SkillAction::Add,
        name: "seed-db".into(),
        summary: "Before tests that touch the db, load this".into(),
        roles: vec![],
        body: "1. Run `npm run seed` first.".into(),
        watch: "relation does not exist".into(),
        why: "3 runs".into(),
        overlap: "none".into(),
        evidence: vec![],
    };
    let t = skillsmith::proposal(&repo, "T-002".into(), &draft).unwrap();
    Board::load(&repo).unwrap().save(t).unwrap();
    w.handle.send(Command::Reload);
    let base_before = git::git(&repo, &["rev-parse", "main"]).unwrap();

    w.human("T-002", HumanAction::Promote);
    let t = w.wait_until("T-002", "pr opened", |t| t.meta.pr.is_some());
    assert_eq!(t.meta.status, Status::Merging, "waits for the PR like any ticket");
    assert!(host.opened.lock().unwrap().iter().any(|p| p.starts_with("dibber/T-002 -> main")));
    let files = git::git(&remote, &["diff", "--name-only", "main", "dibber/T-002"]).unwrap();
    assert_eq!(files.trim(), ".agents/skills/seed-db/SKILL.md", "the PR carries only the skill");
    // Local main only gained `.dibber/` ticket commits, never code.
    let changed = git::git(&repo, &["diff", "--name-only", base_before.trim(), "main"]).unwrap();
    assert!(changed.lines().all(|f| f.starts_with(".dibber/")), "{changed}");
    w.handle.send(Command::Shutdown);
}

#[test]
fn adopting_the_standards_files_one_chore_and_cleans_up_after_it() {
    let repo = temp_repo("adopt");
    init_project(&repo).unwrap();
    std::fs::write(repo.join(".dibber/context.md"), "# Project context\n\nRun `make test`.\n").unwrap();
    git::commit_path(&repo, DIBBER_DIR, "init").unwrap();
    let ask = setup::adopt_ask(&repo);
    assert!(ask.contains("Create `AGENTS.md` at the repo root from `.dibber/context.md`"), "{ask}");
    assert!(setup::has_legacy_instructions(&repo));

    // The roles read the legacy file until AGENTS.md exists.
    let p = ProjectConfig::default();
    assert!(
        roles::build(Role::Coder, &repo, &p)
            .unwrap()
            .system_prompt
            .contains("# Project instructions (`.dibber/context.md`)")
    );
    std::fs::write(repo.join("AGENTS.md"), "# Agents\n\nRun `make test -j4`.\n").unwrap();
    let prompt = roles::build(Role::Coder, &repo, &p).unwrap().system_prompt;
    assert!(
        prompt.contains("# Project instructions (`AGENTS.md`)\n\n# Agents") && !prompt.contains("`make test`."),
        "{prompt}"
    );

    // Once merged (here: AGENTS.md is on disk), the old file goes; it stays until then.
    assert!(setup::remove_legacy_instructions(&repo).unwrap());
    assert!(!repo.join(".dibber/context.md").exists());
    assert!(!setup::has_legacy_instructions(&repo), "nothing left to adopt");
}

#[test]
fn named_pages_get_before_after_screenshots_in_the_ticket_and_pr() {
    if crate::browser::find_browser("").is_err() {
        eprintln!("skipping: no Chrome/Edge/Chromium installed");
        return;
    }
    let (mut w, host, _) = pr_world_with(
        "prshots",
        None,
        vec![
            S::call("write_file", json!({"path": "index.html", "content": "<title>Hi</title><h1>Hello</h1>"})),
            S::call(
                "submit_for_review",
                json!({"work_log": "added a home page", "screenshots": [
                    {"name": "Home", "target": "index.html", "caption": "The new greeting"}
                ]}),
            ),
            S::call("approve", json!({"notes": "ok", "summary": "Visitors are greeted."})),
        ],
    );
    let t = w.board["T-001"].clone();
    let (round, shots) = latest_shots(&t).expect("screenshots section");
    assert_eq!(round, 0);
    assert_eq!(shots[0].name, "home");
    assert_eq!(shots[0].caption, "The new greeting");
    let after = shots[0].after.clone().expect("after shot");
    assert!(w.repo.join(&after).is_file(), "{after}");
    assert!(shots[0].before.is_none() && shots[0].note.contains("new page"), "{:?}", shots[0]);

    // Not a GitHub remote here, so the PR says where to find them.
    w.human("T-001", HumanAction::ApproveMerge);
    w.wait_until("T-001", "pr opened", |t| t.meta.pr.is_some());
    let body = host.bodies.lock().unwrap()[0].clone();
    assert!(body.contains("## Screenshots") && body.contains("in Dibber"), "{body}");
    w.handle.send(Command::Shutdown);
}

#[test]
fn pr_body_shows_before_and_after() {
    let mut t = Ticket::new("T-007", "t", Kind::Task, Status::Merging);
    let shot = shots::Shot {
        name: "home".into(),
        caption: "Greeting".into(),
        before: Some(".dibber/shots/T-007/r1/home.before.png".into()),
        after: Some(".dibber/shots/T-007/r1/home.after.png".into()),
        note: String::new(),
    };
    t.append_section(sections::SCREENSHOTS, &shots::section_markdown(1, &[shot]));
    let body = pr_body(&t, Some("https://github.com/o/r/raw/abc"));
    assert!(body.contains("| | Before | After |"), "{body}");
    assert!(body.contains("https://github.com/o/r/raw/abc/T-007/r1/home.before.png"), "{body}");
    assert!(body.contains("https://github.com/o/r/raw/abc/T-007/r1/home.after.png"), "{body}");
    assert!(body.contains("Greeting"));
}

#[test]
fn conflicting_pr_goes_back_to_the_coder() {
    let (mut w, _host, _) = pr_world("prconf", Some(PrState::Open { conflicting: true, checks: Checks::None }));
    w.human("T-001", HumanAction::ApproveMerge);
    let t = w.wait("T-001", Status::ChangesRequested);
    let log = t.section(sections::REVIEW_LOG).unwrap();
    // The branch already had origin/main, so Dibber couldn't fix it itself.
    assert!(log.contains("git merge origin/main"), "{log}");
    assert_eq!((t.meta.merge_attempts, t.meta.open_items.clone()), (1, vec!["M1".to_string()]));
    assert!(t.meta.pr.is_some(), "the fix round updates the same PR");
    w.handle.send(Command::Shutdown);
}

#[test]
fn closed_pr_asks_the_human_and_reapproval_opens_a_new_one() {
    let (mut w, host, _) = pr_world("prclosed", Some(PrState::Closed));
    w.human("T-001", HumanAction::ApproveMerge);
    let t = w.wait("T-001", Status::NeedsHuman);
    assert!(t.meta.escalation.unwrap().summary.contains("closed without merging"));
    assert_eq!(t.meta.pr, None);
    assert_eq!(t.meta.resume_status, Some(Status::MergeReview));
    assert_eq!(host.opened.lock().unwrap().len(), 1);
    w.handle.send(Command::Shutdown);
}

pub(super) fn open_with(checks: Checks) -> PrState {
    PrState::Open { conflicting: false, checks }
}

#[test]
fn failing_ci_goes_back_to_the_coder_with_the_failure() {
    let failed = crate::github::FailedCheck {
        name: "unit tests".into(),
        link: "https://example.invalid/actions/runs/9/job/1".into(),
    };
    let (mut w, host, _) = pr_world("prci", Some(open_with(Checks::Failing(vec![failed]))));
    *host.log.lock().unwrap() = Some("assertion failed: left == right".into());
    w.human("T-001", HumanAction::ApproveMerge);
    let t = w.wait("T-001", Status::ChangesRequested);
    let log = t.section(sections::REVIEW_LOG).unwrap();
    assert!(log.contains("the CI checks on https://example.invalid/pull/1 fail"), "{log}");
    assert!(log.contains("`unit tests` https://example.invalid/actions/runs/9/job/1"), "{log}");
    assert!(log.contains("assertion failed: left == right"), "the log tail is included: {log}");
    assert!(!log.contains("git merge origin/main"), "not sent down the conflict path: {log}");
    assert_eq!((t.meta.merge_attempts, t.meta.open_items.clone()), (1, vec!["M1".to_string()]));
    assert!(t.meta.pr.is_some(), "the fix round updates the same PR");
    w.handle.send(Command::Shutdown);
}

#[test]
fn pending_ci_keeps_waiting() {
    let (mut w, _host, _) = pr_world("prpending", Some(open_with(Checks::Pending)));
    w.human("T-001", HumanAction::ApproveMerge);
    w.wait_until("T-001", "pr opened", |t| t.meta.pr.is_some());
    w.handle.send(Command::Reload); // polls the PR again
    while let Ok(e) = w.events.recv_timeout(Duration::from_millis(500)) {
        if let Event::TicketChanged(t) = e {
            w.board.insert(t.id().to_string(), *t);
        }
    }
    assert_eq!(w.board["T-001"].meta.status, Status::Merging);
    w.handle.send(Command::Shutdown);
}
