//! Another board on the same repo: its ticket numbers are never reused.

use super::*;

#[test]
fn a_new_request_skips_ids_on_the_remote_board() {
    let mut w = World::restarted(
        "sharedboard",
        S::new(vec![]),
        |_| {},
        |repo| {
            // Someone else's board reached origin/main with R-001 and R-004.
            let tickets = repo.join(".dibber/tickets");
            std::fs::create_dir_all(&tickets).unwrap();
            std::fs::write(
                tickets.join("R-001-theirs.md"),
                Ticket::new("R-001", "Theirs", Kind::Request, Status::Backlog).to_markdown(),
            )
            .unwrap();
            std::fs::write(
                tickets.join("R-004-also-theirs.md"),
                Ticket::new("R-004", "Also theirs", Kind::Request, Status::Backlog).to_markdown(),
            )
            .unwrap();
            git::git(repo, &["add", "-A"]).unwrap();
            git::git(repo, &["commit", "-q", "-m", "their board"]).unwrap();
            git::git(repo, &["update-ref", "refs/remotes/origin/main", "HEAD"]).unwrap();
            // Our clone never had them.
            git::git(repo, &["reset", "-q", "--hard", "HEAD~1"]).unwrap();
        },
    );
    w.handle.send(Command::NewRequest { title: "Ours".into(), text: "Mine".into() });
    let t = w.wait_until("R-005", "our request", |_| true);
    assert_eq!(t.meta.title, "Ours");
    w.handle.send(Command::Shutdown);
}
