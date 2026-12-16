//! Merge-time checks and red-trunk handling.

use super::*;

pub(super) fn failing_check() -> String {
    if ProjectConfig::default().shell_prefix()[0] == "cmd" { "exit 1".into() } else { "false".into() }
}

#[test]
fn a_restart_reruns_the_checks_a_merge_was_waiting_on() {
    let check = failing_check();
    let mut w = World::restarted(
        "owed",
        S::new(vec![give_up()]),
        |p| p.checks = vec![check],
        |repo| merging_at_restart(repo, "T-001", "a.txt", true),
    );
    // The checks fail, so the branch goes back instead of merging unchecked.
    let t = w.wait("T-001", Status::ChangesRequested);
    assert_eq!(t.meta.checks_owed, None, "answered, so nothing is owed");
    assert!(!w.repo.join("a.txt").exists());
    w.handle.send(Command::Shutdown);
}

#[test]
fn a_merge_that_owes_no_checks_goes_straight_through() {
    // Same setup without the marker: the branch already had its checks (or the base never moved).
    let check = failing_check();
    let mut w = World::restarted(
        "notowed",
        S::new(vec![]),
        |p| p.checks = vec![check],
        |repo| merging_at_restart(repo, "T-001", "a.txt", false),
    );
    w.wait("T-001", Status::Done);
    assert!(w.repo.join("a.txt").exists());
    w.handle.send(Command::Shutdown);
}

#[test]
fn a_restart_rechecks_trunk_for_a_fix_that_merged_unverified() {
    let check = failing_check();
    let mut w = World::restarted(
        "owedtrunk",
        S::new(vec![]),
        |p| p.checks = vec![check],
        |repo| {
            let mut board = Board::load(repo).unwrap();
            let mut fix = Ticket::new("T-001", "Checks fail on the base branch after T-000", Kind::Task, Status::Done);
            fix.meta.trunk_fix = true;
            fix.meta.checks_owed = Some(TRUNK.into());
            board.save(fix).unwrap();
        },
    );
    // The base still fails its checks: the answer files a fresh fix.
    w.wait_until("T-002", "a new trunk fix", |t| t.meta.trunk_fix);
    w.wait_until("T-001", "marker cleared", |t| t.meta.checks_owed.is_none());
    w.handle.send(Command::Shutdown);
}

#[test]
fn red_trunk_files_a_fix_and_holds_other_merges_until_it_lands() {
    let cmd_shell = ProjectConfig::default().shell_prefix()[0] == "cmd";
    let cmd = |win: &str, unix: &str| if cmd_shell { win.to_string() } else { unix.to_string() };
    // The fix: the coder removes bad.txt, the reviewer approves.
    let fix = vec![
        S::call("run_command", json!({"command": cmd("del bad.txt", "rm bad.txt")})),
        S::call("submit_for_review", json!({"work_log": "removed bad.txt"})),
        S::call("approve", json!({"notes": "ok", "summary": "Trunk is green."})),
    ];
    let check = cmd("if exist bad.txt exit 1", "test ! -f bad.txt");
    let mut w = World::tweaked("trunk", S::new(fix), |p| p.checks = vec![check]);
    // T-001 breaks the checks on main, and passes them nowhere else.
    branch_in_merge_review(&w.repo, "T-001", "bad.txt");
    branch_in_merge_review(&w.repo, "T-002", "a.txt");
    w.handle.send(Command::Reload);
    w.wait("T-001", Status::MergeReview);

    w.human("T-001", HumanAction::ApproveMerge);
    w.wait("T-001", Status::Done);
    let fix = w.wait_until("T-003", "filed", |t| t.meta.trunk_fix);
    assert_eq!(fix.meta.title, "Checks fail on the base branch after T-001");
    assert_eq!(fix.meta.kind, Kind::Task);
    let p = fix.meta.priority.clone().unwrap();
    assert_eq!((p.rank_override, p.class), (Some(0), Some(PriorityClass::Bug)), "first in To do, a bug");
    assert!(fix.section(sections::CONTEXT).unwrap().contains("bad.txt"), "the failing report is in the body");

    // The fix is coded and reviewed; T-002 is approved while trunk is still red.
    w.wait("T-003", Status::MergeReview);
    w.human("T-002", HumanAction::ApproveMerge);
    w.wait("T-002", Status::Merging);
    std::thread::sleep(Duration::from_millis(500));
    while let Ok(e) = w.events.try_recv() {
        if let Event::TicketChanged(t) = e {
            w.board.insert(t.id().to_string(), *t);
        }
    }
    assert_eq!(w.board["T-002"].meta.status, Status::Merging, "waits for the fix");
    assert!(!w.repo.join("a.txt").exists());
    assert_eq!(w.board.values().filter(|t| t.meta.trunk_fix).count(), 1, "one fix ticket");

    // The fix merges, the base checks pass, the hold lifts and T-002 goes through.
    w.human("T-003", HumanAction::ApproveMerge);
    w.wait("T-003", Status::Done);
    w.wait("T-002", Status::Done);
    assert!(w.repo.join("a.txt").exists() && !w.repo.join("bad.txt").exists());
    w.handle.send(Command::Shutdown);
}

#[test]
fn a_base_that_changes_committed_files_on_install_is_a_red_trunk() {
    let pass = if ProjectConfig::default().shell_prefix()[0] == "cmd" { "exit 0" } else { "true" };
    let mut w = World::tweaked("drift", S::new(vec![]), |p| {
        p.checks = vec![pass.into()];
        // Like `npm install` rewriting a lockfile that doesn't match its manifest.
        p.preview.setup = "echo drift>> README.md".into();
    });
    branch_in_merge_review(&w.repo, "T-001", "a.txt");
    w.handle.send(Command::Reload);
    w.wait("T-001", Status::MergeReview);
    w.human("T-001", HumanAction::ApproveMerge);
    w.wait("T-001", Status::Done);
    let fix = w.wait_until("T-002", "a trunk fix", |t| t.meta.trunk_fix);
    let context = fix.section(sections::CONTEXT).unwrap();
    assert!(context.contains("README.md") && context.contains("fresh checkout"), "{context}");
    assert!(git::dirty_files(&w.repo, ".dibber/").unwrap().is_empty(), "your checkout is untouched");
    w.handle.send(Command::Shutdown);
}
