//! Self-healing: local merges merge around your edits, wait (not escalate)
//! when an edit is in the way, and go ahead by themselves; a restart puts
//! tickets older versions left stuck back on their way.

use super::*;

/// The board history so far, for asserting what never happened.
fn history(w: &World) -> String {
    w.log.lock().unwrap().join(", ")
}

#[test]
fn an_edit_in_the_way_makes_the_merge_wait_and_it_goes_ahead_by_itself() {
    let mut w = World::new("hold", vec![]);
    branch_in_merge_review(&w.repo, "T-001", "a.txt");
    // Your own work in progress, where the branch adds a.txt with other content.
    std::fs::write(w.repo.join("a.txt"), "mine\n").unwrap();
    w.handle.send(Command::Reload);
    w.wait("T-001", Status::MergeReview);
    w.human("T-001", HumanAction::ApproveMerge);
    w.pump("the merges-wait banner", |w| w.merges_wait.is_some());
    let banner = w.merges_wait.clone().unwrap();
    assert!(banner.contains("T-001") && banner.contains("a.txt"), "{banner}");
    assert_eq!(w.board["T-001"].meta.status, Status::Merging, "it waits in merging");
    assert_eq!(std::fs::read_to_string(w.repo.join("a.txt")).unwrap(), "mine\n", "your edit is untouched");

    // You move your file away: the merge goes ahead with no click.
    std::fs::remove_file(w.repo.join("a.txt")).unwrap();
    w.wait("T-001", Status::Done);
    w.pump("the banner clears", |w| w.merges_wait.is_none());
    assert!(!history(&w).contains("needs_human"), "never escalated: {}", history(&w));
    w.handle.send(Command::Shutdown);
}

#[test]
fn an_edit_identical_to_the_branch_is_reset_and_merged() {
    let mut w = World::new("hold-same", vec![]);
    branch_in_merge_review(&w.repo, "T-001", "a.txt");
    // What a stray install leaves: exactly the change the branch commits.
    std::fs::write(w.repo.join("a.txt"), "x\n").unwrap();
    w.handle.send(Command::Reload);
    w.wait("T-001", Status::MergeReview);
    w.human("T-001", HumanAction::ApproveMerge);
    w.wait("T-001", Status::Done);
    assert_eq!(std::fs::read_to_string(w.repo.join("a.txt")).unwrap(), "x\n");
    assert!(git::dirty_files(&w.repo, ".dibber/").unwrap().is_empty());
    w.handle.send(Command::Shutdown);
}

#[test]
fn edits_elsewhere_stay_and_the_merge_goes_through() {
    let mut w = World::new("hold-elsewhere", vec![]);
    branch_in_merge_review(&w.repo, "T-001", "a.txt");
    std::fs::write(w.repo.join("README.md"), "my notes\n").unwrap();
    w.handle.send(Command::Reload);
    w.wait("T-001", Status::MergeReview);
    w.human("T-001", HumanAction::ApproveMerge);
    w.wait("T-001", Status::Done);
    assert_eq!(std::fs::read_to_string(w.repo.join("README.md")).unwrap(), "my notes\n", "your edit stays");
    w.handle.send(Command::Shutdown);
}

#[test]
fn a_restart_puts_old_checkout_escalations_back_in_line() {
    let mut w = World::restarted(
        "hold-heal",
        S::new(vec![]),
        |_| {},
        |repo| {
            branch_in_merge_review(repo, "T-001", "a.txt");
            let mut board = Board::load(repo).unwrap();
            let mut t = board.get("T-001").cloned().unwrap();
            t.meta.status = Status::Merging;
            // How older versions left it: escalated, with one option that only retried.
            let e = Escalation::system(
                "Merging didn't happen: your main checkout has uncommitted changes: package-lock.json",
                "Fix the problem, then approve the merge again?",
                vec![Choice::new("Back to merge review", "Approve again once fixed", None)],
            );
            workflow::escalate(&mut t, Status::MergeReview, e).unwrap();
            board.save(t).unwrap();
            git::commit_path(repo, DIBBER_DIR, "escalated").unwrap();
        },
    );
    let t = w.wait("T-001", Status::Done);
    assert!(t.section(sections::ESCALATIONS).unwrap().contains("Resolved by Dibber"));
    w.handle.send(Command::Shutdown);
}

#[test]
fn a_restart_closes_a_request_whose_spec_had_no_tickets() {
    let mut w = World::restarted(
        "empty-spec",
        S::new(vec![]),
        |_| {},
        |repo| {
            // How older versions left it: approved with no tickets, waiting forever for none.
            let mut board = Board::load(repo).unwrap();
            let mut r = Ticket::new("T-009", "Already shipped", Kind::Request, Status::FannedOut);
            r.set_section(sections::ACCEPTANCE, "Scenario: it already works\n  GIVEN x\n  WHEN y\n  THEN z");
            board.save(r).unwrap();
            git::commit_path(repo, DIBBER_DIR, "stuck request").unwrap();
        },
    );
    w.wait("T-009", Status::Done);
    w.handle.send(Command::Shutdown);
}
