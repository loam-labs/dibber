//! Finished tickets leave the board by themselves, and come back on request.

use super::*;
use crate::archive;

#[test]
fn old_finished_work_is_archived_at_startup_and_can_be_restored() {
    let mut w = World::restarted(
        "archive",
        S::new(vec![]),
        |p| p.auto_commit = true,
        |repo| {
            let mut b = Board::load(repo).unwrap();
            let old = Utc::now() - chrono::Duration::days(10);
            let mut r = b.create(Kind::Request, "Login", Status::Done).unwrap();
            r.meta.updated = old;
            b.save(r).unwrap();
            let mut t = b.create(Kind::Task, "Login form", Status::Done).unwrap();
            t.meta.parent = Some("R-001".into());
            t.meta.updated = old;
            b.save(t).unwrap();
            // Finished yesterday: stays on the board.
            b.create(Kind::Task, "Fresh", Status::Done).unwrap();
            git::commit_path(repo, DIBBER_DIR, "board").unwrap();
        },
    );
    w.handle.send(Command::SetPaused(true));
    let t = w.wait_until("T-001", "archived", |t| t.meta.archived);
    assert_eq!(t.meta.status, Status::Done);
    assert!(!w.wait_until("T-002", "on the board", |_| true).meta.archived);

    let index = std::fs::read_to_string(archive::index_path(&w.repo)).unwrap();
    assert!(index.contains("- R-001 "), "{index}");
    assert!(index.contains("  - T-001 "), "{index}");
    let log = git::git(&w.repo, &["log", "-1", "--format=%s"]).unwrap();
    assert!(log.contains("archived 2"), "{log}");

    w.handle.send(Command::Restore { ticket: "T-001".into() });
    let t = w.wait_until("T-001", "restored", |t| !t.meta.archived);
    assert!(
        Board::tickets_dir(&w.repo)
            .read_dir()
            .unwrap()
            .flatten()
            .any(|e| e.file_name().to_string_lossy().starts_with(t.id()))
    );
    w.handle.send(Command::Shutdown);
}
