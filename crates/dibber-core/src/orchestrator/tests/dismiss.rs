//! Closing a ticket without doing it, and asking a request again.

use super::*;

#[test]
fn ask_again_dismisses_the_request_and_its_open_tickets_and_keeps_their_work() {
    let wt = std::env::temp_dir().join(format!("dibber-wt-dismiss-{}", std::process::id())).join("T-001");
    let wt2 = wt.clone();
    let mut w = World::restarted(
        "dismiss",
        S::new(vec![]),
        |_| {},
        move |repo| {
            let mut b = Board::load(repo).unwrap();
            let mut r = b.create(Kind::Request, "A word game", Status::FannedOut).unwrap();
            r.append_section(sections::CONVERSATION, "**You:** Make a daily word game.\n\n**Refiner:** For whom?");
            b.save(r).unwrap();
            for (title, status) in
                [("Whole game", Status::MergeReview), ("Its tests", Status::Backlog), ("Shipped", Status::Done)]
            {
                let mut t = b.create(Kind::Task, title, status).unwrap();
                t.meta.parent = Some("R-001".into());
                b.save(t).unwrap();
            }
            let mut t = b.get("T-001").unwrap().clone();
            t.meta.branch = Some("dibber/T-001".into());
            b.save(t).unwrap();
            let base = git::current_branch(repo).unwrap();
            git::ensure_worktree(repo, &wt2, "dibber/T-001", &base).unwrap();
            std::fs::write(wt2.join("game.js"), "unfinished\n").unwrap();
        },
    );

    w.handle.send(Command::AskAgain { ticket: "R-001".into() });
    let again = w.wait_until("R-002", "filed", |_| true);
    assert!(again.section(sections::CONVERSATION).unwrap().contains("**You:** Make a daily word game."));
    assert!(!again.section(sections::CONVERSATION).unwrap().contains("For whom?"), "only your words");
    for id in ["R-001", "T-001", "T-002"] {
        assert_eq!(w.board[id].meta.status, Status::Dismissed, "{id}");
    }
    assert_eq!(w.board["T-003"].meta.status, Status::Done, "finished work stays finished");

    // The worktree is gone; the unfinished work is on the kept branch.
    assert!(!wt.exists());
    let shown = git::git(&w.repo, &["show", "dibber/T-001:game.js"]).unwrap();
    assert_eq!(shown, "unfinished\n");
    w.handle.send(Command::Shutdown);
}
