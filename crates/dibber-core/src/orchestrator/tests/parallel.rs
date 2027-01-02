//! Parallel agents and merging branches that conflict or break together.

use super::*;

/// One script per ticket, picked by the `id:` of the ticket a run starts
/// from, so parallel runs don't take each other's replies. Each ticket's
/// first call waits (up to 10 s) until every ticket has made one, and the
/// peak of calls in flight is recorded: proof that runs overlapped.
pub(super) struct Routed {
    scripts: HashMap<String, Arc<S>>,
    active: std::sync::atomic::AtomicUsize,
    peak: std::sync::atomic::AtomicUsize,
    started: (Mutex<std::collections::HashSet<String>>, std::sync::Condvar),
}

pub(super) struct RoutedRun(Arc<Routed>);

impl Provider for RoutedRun {
    fn chat(&self, m: &[Msg], t: &[ToolSpec], f: &mut dyn FnMut(Delta)) -> Result<ChatResponse> {
        let id = m
            .iter()
            .find_map(|msg| match msg {
                Msg::User(text) => text.lines().find_map(|l| l.strip_prefix("id: ")).map(str::trim),
                _ => None,
            })
            .context("no ticket id in the run's input")?;
        let script = self.0.scripts.get(id).with_context(|| format!("no script for {id}"))?.clone();
        let now = self.0.active.fetch_add(1, Ordering::SeqCst) + 1;
        self.0.peak.fetch_max(now, Ordering::SeqCst);
        let (lock, cvar) = &self.0.started;
        let mut started = lock.lock().unwrap();
        if started.insert(id.to_string()) {
            cvar.notify_all();
            let all = self.0.scripts.len();
            started = cvar.wait_timeout_while(started, Duration::from_secs(10), |s| s.len() < all).unwrap().0;
            self.0.peak.fetch_max(self.0.active.load(Ordering::SeqCst), Ordering::SeqCst);
        }
        drop(started);
        let out = script.chat(m, t, f);
        self.0.active.fetch_sub(1, Ordering::SeqCst);
        out
    }
    fn model_name(&self) -> String {
        "routed".into()
    }
}

/// Two Todo tasks, two agents at once, one script each.
pub(super) fn parallel_world(
    name: &str,
    scripts: [Vec<ChatResponse>; 2],
    tweak: impl FnOnce(&mut ProjectConfig),
) -> (World, Arc<Routed>) {
    let repo = temp_repo(name);
    init_project(&repo).unwrap();
    let mut b = Board::load(&repo).unwrap();
    b.create(Kind::Task, "First", Status::Todo).unwrap();
    b.create(Kind::Task, "Second", Status::Todo).unwrap();
    git::commit_path(&repo, DIBBER_DIR, "init dibber").unwrap();
    let [one, two] = scripts;
    let routed = Arc::new(Routed {
        scripts: [("T-001".to_string(), Arc::new(S::new(one))), ("T-002".to_string(), Arc::new(S::new(two)))]
            .into_iter()
            .collect(),
        active: Default::default(),
        peak: Default::default(),
        started: Default::default(),
    });
    let mut project = ProjectConfig::load(&repo).unwrap();
    project.max_parallel = 2;
    tweak(&mut project);
    let r = routed.clone();
    let cfg = OrchestratorConfig {
        repo: repo.clone(),
        project,
        worktrees_dir: std::env::temp_dir().join(format!("dibber-wt-{name}-{}", std::process::id())),
        providers: Arc::new(move |_| Ok(Box::new(RoutedRun(r.clone())) as Box<dyn Provider>)),
        code_host: Arc::new(GhCli),
        reloadable: false,
        secret_vars: Default::default(),
        onboard: false,
        assets: None,
    };
    let (handle, events, _) = spawn(cfg).unwrap();
    (
        World {
            repo,
            handle,
            events,
            board: HashMap::new(),
            log: Arc::default(),
            ceremonies: vec![],
            runnable: false,
            merges_wait: None,
        },
        routed,
    )
}

/// Coder writes `file`, reviewer approves.
pub(super) fn writes(file: &str, content: &str) -> Vec<ChatResponse> {
    vec![
        S::call("write_file", json!({"path": file, "content": content})),
        S::call("submit_for_review", json!({"work_log": format!("wrote {file}")})),
        S::call("approve", json!({"notes": "ok", "summary": format!("{file} is there.")})),
    ]
}

pub(super) fn give_up() -> ChatResponse {
    S::call("escalate", json!({"summary": "s", "decision": "d", "options": [{"label": "a"}]}))
}

#[test]
fn two_agents_work_at_once_and_both_merge() {
    let (mut w, routed) = parallel_world("par", [writes("a.txt", "a\n"), writes("b.txt", "b\n")], |_| {});
    w.handle.send(Command::Reload);
    w.wait("T-001", Status::MergeReview);
    w.wait("T-002", Status::MergeReview);
    assert!(
        routed.peak.load(Ordering::SeqCst) >= 2,
        "both agents ran at the same time: peak {} {:?}",
        routed.peak.load(Ordering::SeqCst),
        w.log.lock().unwrap()
    );

    w.human("T-001", HumanAction::ApproveMerge);
    w.wait("T-001", Status::Done);
    // main moved under T-002: Dibber brings it into the branch (no checks
    // configured), then merges.
    w.human("T-002", HumanAction::ApproveMerge);
    w.wait("T-002", Status::Done);
    assert_eq!(std::fs::read_to_string(w.repo.join("a.txt")).unwrap(), "a\n");
    assert_eq!(std::fs::read_to_string(w.repo.join("b.txt")).unwrap(), "b\n");
    w.handle.send(Command::Shutdown);
}

/// The container has the files and not the history, so the coder never runs
/// git: Dibber starts the merge on the host and leaves the conflict open, the
/// coder edits the files, and Dibber finishes the merge when it submits.
#[test]
fn a_conflict_is_left_open_and_the_coder_resolves_it_by_editing_files() {
    let mut second = writes("same.txt", "two\n");
    second.extend([
        S::call("write_file", json!({"path": "same.txt", "content": "one\ntwo\n"})),
        S::call(
            "submit_for_review",
            json!({"work_log": "w", "responses": [{"item": "M1", "status": "fixed", "evidence": "both lines kept"}]}),
        ),
        S::call("approve", json!({"notes": "ok", "summary": "s"})),
    ]);
    let (mut w, _) = parallel_world("parconf", [writes("same.txt", "one\n"), second], |_| {});
    w.handle.send(Command::Reload);
    w.wait("T-001", Status::MergeReview);
    w.wait("T-002", Status::MergeReview);
    w.human("T-001", HumanAction::ApproveMerge);
    w.wait("T-001", Status::Done);
    // You hear about it before you approve.
    let t = w.wait_until("T-002", "a known conflict", |t| !t.meta.conflicts.is_empty());
    assert_eq!((t.meta.status, t.meta.conflicts), (Status::MergeReview, vec!["same.txt".to_string()]));

    w.human("T-002", HumanAction::ApproveMerge);
    let t = w.wait("T-002", Status::ChangesRequested);
    let log = t.section(sections::REVIEW_LOG).unwrap();
    assert!(log.contains("left conflict markers in: same.txt"), "{log}");
    assert!(!log.contains("git merge"), "the coder is not told to run git: {log}");
    assert_eq!(t.meta.open_items, vec!["M1".to_string()]);

    // The coder's fix round runs and resolves it; Dibber finishes the merge.
    // You approved this before, and nothing new needs you.
    let t = w.wait("T-002", Status::Done);
    assert!(t.section(sections::REVIEW_LOG).unwrap().contains("**Your approval stands.**"), "{}", t.to_markdown());
    assert_eq!(std::fs::read_to_string(w.repo.join("same.txt")).unwrap(), "one\ntwo\n", "both changes landed");
    let merges = git::git(&w.repo, &["log", "--merges", "--format=%s"]).unwrap();
    assert!(merges.contains("Merge branch 'main'"), "Dibber's own merge of the base is in the history: {merges}");
    w.handle.send(Command::Shutdown);
}

#[test]
fn a_conflict_fix_with_something_new_comes_back_to_you() {
    let mut second = writes("same.txt", "two\n");
    second.extend([
        S::call("write_file", json!({"path": "same.txt", "content": "one\ntwo\n"})),
        S::call(
            "submit_for_review",
            json!({"work_log": "w", "assumptions": ["One comes before two"],
                   "responses": [{"item": "M1", "status": "fixed", "evidence": "both lines kept"}]}),
        ),
        S::call("approve", json!({"notes": "ok", "summary": "s"})),
    ]);
    let (mut w, _) = parallel_world("parnew", [writes("same.txt", "one\n"), second], |_| {});
    w.handle.send(Command::Reload);
    w.wait("T-001", Status::MergeReview);
    w.wait("T-002", Status::MergeReview);
    w.human("T-001", HumanAction::ApproveMerge);
    w.wait("T-001", Status::Done);
    w.human("T-002", HumanAction::ApproveMerge);
    w.wait("T-002", Status::ChangesRequested);
    let t = w.wait_until("T-002", "back in merge review", |t| t.meta.status == Status::MergeReview);
    assert!(t.meta.conflicts.is_empty(), "resolved: {:?}", t.meta.conflicts);
    let log = t.section(sections::REVIEW_LOG).unwrap();
    assert!(log.contains("new since you approved it: the coder made a new assumption"), "{log}");
    w.human("T-002", HumanAction::ApproveMerge);
    w.wait("T-002", Status::Done);
    w.handle.send(Command::Shutdown);
}

/// A ticket you sent back used to be fixed on an old copy of the app, and
/// conflicted once you had approved it.
#[test]
fn a_fix_round_starts_from_the_latest_base() {
    let mut second = writes("b.txt", "b\n");
    second.extend([
        S::call("write_file", json!({"path": "c.txt", "content": "loud\n"})),
        S::call("submit_for_review", json!({"work_log": "w"})),
        S::call("approve", json!({"notes": "ok", "summary": "s"})),
    ]);
    let (mut w, _) = parallel_world("parfresh", [writes("a.txt", "a\n"), second], |_| {});
    w.handle.send(Command::Reload);
    w.wait("T-001", Status::MergeReview);
    w.wait("T-002", Status::MergeReview);
    w.human("T-001", HumanAction::ApproveMerge);
    w.wait("T-001", Status::Done);
    w.human("T-002", HumanAction::RequestChanges { comment: "Say it louder".into() });
    w.wait("T-002", Status::ChangesRequested);
    w.wait_until("T-002", "back in merge review", |t| t.meta.status == Status::MergeReview);
    let wt = std::env::temp_dir().join(format!("dibber-wt-parfresh-{}", std::process::id())).join("T-002");
    assert!(wt.join("a.txt").exists() && wt.join("c.txt").exists(), "the round had the newer work in it");
    w.human("T-002", HumanAction::ApproveMerge);
    w.wait("T-002", Status::Done);
    w.handle.send(Command::Shutdown);
}

/// Both tickets change one file without a conflict. Two right changes can
/// still be wrong together, so the reviewer sees them as one before the merge.
#[test]
fn work_that_shares_a_file_is_reviewed_together_once() {
    let lines = |top: &str, end: &str| format!("{top}\n{}{end}\n", "-\n".repeat(12));
    let mut second = writes("same.txt", &lines("top", "two"));
    second.push(S::call("approve", json!({"notes": "fine together", "summary": "s"})));
    let (mut w, _) = parallel_world("partogether", [writes("same.txt", &lines("one", "end")), second], |_| {});
    std::fs::write(w.repo.join("same.txt"), lines("top", "end")).unwrap();
    git::git(&w.repo, &["add", "same.txt"]).unwrap();
    git::git(&w.repo, &["commit", "-q", "-m", "same.txt"]).unwrap();
    w.handle.send(Command::Reload);
    w.wait("T-001", Status::MergeReview);
    w.wait("T-002", Status::MergeReview);
    w.human("T-001", HumanAction::ApproveMerge);
    w.wait("T-001", Status::Done);
    w.human("T-002", HumanAction::ApproveMerge);
    let t = w.wait("T-002", Status::Done);
    let log = t.section(sections::REVIEW_LOG).unwrap();
    assert!(log.contains("**Reviewed again before merging.**"), "{log}");
    assert!(log.contains("- T-001: First. Also changed `same.txt`"), "{log}");
    assert!(log.contains("fine together") && log.contains("**Your approval stands.**"), "{log}");
    assert_eq!(std::fs::read_to_string(w.repo.join("same.txt")).unwrap(), lines("one", "two"));
    w.handle.send(Command::Shutdown);
}

#[test]
fn changes_that_merge_but_break_together_go_back() {
    let (mut w, _) = parallel_world(
        "parbreak",
        [writes("a.txt", "a\n"), {
            let mut s = writes("b.txt", "b\n");
            s.push(give_up());
            s
        }],
        |p| {
            // Stands for "the two features conflict at runtime".
            let both = if p.shell_prefix()[0] == "cmd" {
                "if exist a.txt if exist b.txt exit 1"
            } else {
                "! { test -f a.txt && test -f b.txt; }"
            };
            p.checks = vec![both.into()];
        },
    );
    w.handle.send(Command::Reload);
    w.wait("T-001", Status::MergeReview);
    w.wait("T-002", Status::MergeReview);
    w.human("T-001", HumanAction::ApproveMerge);
    w.wait("T-001", Status::Done);

    w.human("T-002", HumanAction::ApproveMerge);
    let t = w.wait("T-002", Status::ChangesRequested);
    let log = t.section(sections::REVIEW_LOG).unwrap();
    assert!(log.contains("the checks fail now"), "{log}");
    assert!(!w.repo.join("b.txt").exists(), "nothing broken reached main");
    // The merge commit stays on the branch for the coder to fix from.
    let wt = std::env::temp_dir().join(format!("dibber-wt-parbreak-{}", std::process::id())).join("T-002");
    assert!(wt.join("a.txt").exists());
    w.handle.send(Command::Shutdown);
}

/// A ticket in merge review whose branch (made by hand, so the coder's own
/// check gate never sees it) adds `file`.
pub(super) fn branch_in_merge_review(repo: &Path, id: &str, file: &str) {
    let branch = format!("dibber/{id}");
    git::git(repo, &["checkout", "-q", "-b", &branch]).unwrap();
    std::fs::write(repo.join(file), "x\n").unwrap();
    git::git(repo, &["add", file]).unwrap();
    git::git(repo, &["commit", "-q", "-m", &format!("{id}: add {file}")]).unwrap();
    git::git(repo, &["checkout", "-q", "main"]).unwrap();
    let mut t = Ticket::new(id, format!("Add {file}"), Kind::Task, Status::MergeReview);
    t.meta.branch = Some(branch);
    Board::load(repo).unwrap().save(t).unwrap();
}

/// A ticket that was `merging` when Dibber stopped, optionally still owing its checks.
pub(super) fn merging_at_restart(repo: &Path, id: &str, file: &str, owes_checks: bool) {
    branch_in_merge_review(repo, id, file);
    let mut board = Board::load(repo).unwrap();
    let mut t = board.get(id).cloned().unwrap();
    t.meta.status = Status::Merging;
    if owes_checks {
        t.meta.checks_owed = git::branch_head(repo, &format!("dibber/{id}"));
    }
    board.save(t).unwrap();
}
