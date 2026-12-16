//! The archive: finished tickets leave the board, but nothing is lost.
//!
//! A board grows with the project. Once a ticket is finished and settled it
//! is filed under `.dibber/archive/` and gets one line in
//! `.dibber/archive/index.md`, which agents can grep for history. Months
//! later the archived file itself is compacted away: its index line stays,
//! and git still has the full ticket. Restoring puts an archived ticket back
//! on the board.
//!
//! Everything here is pure; the orchestrator decides when to run it.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

use chrono::{DateTime, Duration, Utc};

use crate::board::Board;
use crate::config::DIBBER_DIR;
use crate::ticket::{Kind, LeadStatus, Status, Ticket, sections};

/// Days a finished ticket stays on the board before it is archived.
pub const ARCHIVE_AFTER_DAYS: i64 = 7;
/// Days an archived ticket's file is kept before only its index line and git
/// history remain. Its run logs and screenshots go then too.
pub const COMPACT_AFTER_DAYS: i64 = 90;
/// Days after which a finished ticket's open leads no longer hold it on the
/// board: nobody has picked them up, so they won't block the archive forever.
pub const STALE_LEAD_DAYS: i64 = 30;

/// Characters of summary an index line carries.
const MAX_SUMMARY: usize = 140;

const INDEX_HEADER: &str = "# Archive\n\n\
Finished tickets that left the board, one line each, oldest first. Tasks are \
listed under their request. The full ticket is in this folder, or once \
compacted, in git history: `git log --all -- .dibber/archive/<id>-*.md`.\n\n";

/// The folder archived tickets live in.
pub fn dir(repo: &Path) -> PathBuf {
    repo.join(DIBBER_DIR).join("archive")
}

/// The index of everything ever archived.
pub fn index_path(repo: &Path) -> PathBuf {
    dir(repo).join("index.md")
}

fn closed(t: &Ticket) -> bool {
    matches!(t.meta.status, Status::Done | Status::Dismissed)
}

/// Should this ticket leave the board now? It must be finished and untouched
/// for a week, seen by the last retro if one ever ran, settled with its
/// request, and not holding leads the dreamer hasn't looked at yet.
pub fn due(t: &Ticket, board: &Board, now: DateTime<Utc>, last_retro: Option<DateTime<Utc>>) -> bool {
    if t.meta.archived || !closed(t) {
        return false;
    }
    let age = now - t.meta.updated;
    if age < Duration::days(ARCHIVE_AFTER_DAYS) {
        return false;
    }
    if last_retro.is_some_and(|r| t.meta.updated > r) {
        return false;
    }
    let open_leads = t.meta.follow_ups.iter().any(|l| l.status == LeadStatus::Open);
    if open_leads && age < Duration::days(STALE_LEAD_DAYS) {
        return false;
    }
    match t.meta.kind {
        // A request goes once every task it fanned out to is finished.
        Kind::Request => board.all().filter(|c| c.meta.parent.as_deref() == Some(t.id())).all(closed),
        // A task waits for its request, so a request's tickets leave together.
        _ => t.meta.parent.as_deref().and_then(|p| board.get(p)).is_none_or(closed),
    }
}

/// The ids of every ticket due for the archive, in id order.
pub fn plan(board: &Board, now: DateTime<Utc>, last_retro: Option<DateTime<Utc>>) -> Vec<String> {
    board.all().filter(|t| due(t, board, now, last_retro)).map(|t| t.id().to_string()).collect()
}

/// Archived tickets whose files are old enough to compact, in id order.
pub fn compactable(board: &Board, now: DateTime<Utc>) -> Vec<String> {
    board
        .all()
        .filter(|t| t.meta.archived && now - t.meta.updated >= Duration::days(COMPACT_AFTER_DAYS))
        .map(|t| t.id().to_string())
        .collect()
}

/// One index line: `T-031 2026-12-06 <title>. <first summary sentence>. Merged <sha>`.
pub fn index_line(t: &Ticket) -> String {
    let mut line = format!("{} {} {}", t.id(), t.meta.updated.format("%Y-%m-%d"), t.meta.title.trim());
    if t.meta.status == Status::Dismissed {
        line.push_str(". Dismissed");
    }
    let summary = t.section(sections::SUMMARY).unwrap_or_default();
    let mut merged = None;
    let mut prose = String::new();
    for l in summary.lines().map(str::trim).filter(|l| !l.is_empty()) {
        if let Some(m) = l.strip_prefix("Merged:") {
            merged = m.split_whitespace().next().map(str::to_string);
        } else if prose.is_empty() {
            prose = first_sentence(l);
        }
    }
    if !prose.is_empty() {
        line.push_str(". ");
        line.push_str(prose.trim_end_matches('.'));
    }
    if let Some(sha) = merged {
        line.push_str(". Merged ");
        line.push_str(&sha);
    }
    line.push('.');
    line
}

/// The summary's first sentence, cut at a word to keep the line short.
fn first_sentence(text: &str) -> String {
    let mut end = text.len();
    for (i, _) in text.match_indices(". ") {
        let before = &text[..i];
        if !(before.ends_with("e.g") || before.ends_with("i.e") || before.ends_with("etc")) {
            end = i + 1;
            break;
        }
    }
    let sentence = text[..end].trim();
    if sentence.chars().count() <= MAX_SUMMARY {
        return sentence.to_string();
    }
    let cut: String = sentence.chars().take(MAX_SUMMARY).collect();
    let cut = cut.rsplit_once(' ').map_or(cut.as_str(), |(head, _)| head);
    format!("{}…", cut.trim_end_matches([',', ';', ':']))
}

/// The index text for a batch of newly archived tickets: requests with their
/// tasks indented under them, tasks of requests archived earlier and tasks
/// without a request on their own lines.
pub fn index_entries(batch: &[&Ticket]) -> String {
    let ids: BTreeSet<&str> = batch.iter().map(|t| t.id()).collect();
    let mut out = String::new();
    for t in batch {
        if t.meta.parent.as_deref().is_some_and(|p| ids.contains(p)) {
            continue; // listed under its request
        }
        out.push_str(&format!("- {}\n", index_line(t)));
        for c in batch.iter().filter(|c| c.meta.parent.as_deref() == Some(t.id())) {
            out.push_str(&format!("  - {}\n", index_line(c)));
        }
    }
    out
}

/// The index after appending `entries`, starting it if it is new.
pub fn append_to_index(existing: &str, entries: &str) -> String {
    let mut text = if existing.trim().is_empty() { INDEX_HEADER.to_string() } else { existing.to_string() };
    if !text.ends_with('\n') {
        text.push('\n');
    }
    text.push_str(entries);
    text
}

/// Every ticket id the index names: `- T-031 ...` and `  - T-031 ...`.
pub fn indexed_ids(index: &str) -> BTreeSet<String> {
    index
        .lines()
        .filter_map(|l| l.trim_start().strip_prefix("- "))
        .filter_map(|rest| rest.split_whitespace().next())
        .filter(|id| id.split_once('-').is_some_and(|(p, n)| !p.is_empty() && n.parse::<u32>().is_ok()))
        .map(str::to_string)
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ticket::{Lead, LeadKind};

    fn temp_repo(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("dibber-test-archive-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn days_ago(n: i64) -> DateTime<Utc> {
        Utc::now() - Duration::days(n)
    }

    /// A board with request R-001 (done 10 days ago) and its tasks.
    fn board_with(repo: &Path, tasks: &[(Status, i64)]) -> Board {
        let mut b = Board::load(repo).unwrap();
        let mut r = b.create(Kind::Request, "Login page", Status::Done).unwrap();
        r.meta.updated = days_ago(10);
        b.save(r).unwrap();
        for (i, (status, age)) in tasks.iter().enumerate() {
            let mut t = b.create(Kind::Task, &format!("Task {i}"), *status).unwrap();
            t.meta.parent = Some("R-001".into());
            t.meta.updated = days_ago(*age);
            b.save(t).unwrap();
        }
        b
    }

    #[test]
    fn a_settled_request_and_its_tasks_are_due_together() {
        let repo = temp_repo("due");
        let b = board_with(&repo, &[(Status::Done, 9), (Status::Dismissed, 8)]);
        assert_eq!(plan(&b, Utc::now(), None), ["R-001", "T-001", "T-002"]);
        let _ = std::fs::remove_dir_all(&repo);
    }

    #[test]
    fn recent_or_open_work_keeps_the_family_on_the_board() {
        let repo = temp_repo("recent");
        // T-002 finished yesterday: it stays, the rest is old enough.
        let b = board_with(&repo, &[(Status::Done, 9), (Status::Done, 1)]);
        assert_eq!(plan(&b, Utc::now(), None), ["R-001", "T-001"]);

        // An open task holds its request; finished siblings may still go.
        let repo2 = temp_repo("open");
        let mut b = board_with(&repo2, &[(Status::Done, 9), (Status::Todo, 9)]);
        assert_eq!(plan(&b, Utc::now(), None), ["T-001"]);

        // ...and a request not yet done holds its tasks.
        let mut r = b.get("R-001").unwrap().clone();
        r.meta.status = Status::Acceptance;
        b.save(r).unwrap();
        assert!(plan(&b, Utc::now(), None).is_empty());
        let _ = std::fs::remove_dir_all(&repo);
        let _ = std::fs::remove_dir_all(&repo2);
    }

    #[test]
    fn the_retro_sees_a_ticket_before_it_goes() {
        let repo = temp_repo("retro");
        let b = board_with(&repo, &[(Status::Done, 9)]);
        // The last retro ran 12 days ago, before both finished: wait for the next.
        assert!(plan(&b, Utc::now(), Some(days_ago(12))).is_empty());
        assert_eq!(plan(&b, Utc::now(), Some(days_ago(2))), ["R-001", "T-001"]);
        let _ = std::fs::remove_dir_all(&repo);
    }

    #[test]
    fn open_leads_hold_a_ticket_until_they_go_stale() {
        let repo = temp_repo("leads");
        let mut b = board_with(&repo, &[(Status::Done, 9)]);
        let mut t = b.get("T-001").unwrap().clone();
        t.meta.follow_ups.push(Lead {
            id: "F1".into(),
            kind: LeadKind::Bug,
            title: "Edge case".into(),
            file: None,
            line: None,
            note: String::new(),
            risk: false,
            from: "coder".into(),
            status: LeadStatus::Open,
            resolution: String::new(),
        });
        b.save(t.clone()).unwrap();
        assert_eq!(plan(&b, Utc::now(), None), ["R-001"]);
        t.meta.updated = days_ago(STALE_LEAD_DAYS);
        b.save(t).unwrap();
        assert_eq!(plan(&b, Utc::now(), None), ["R-001", "T-001"]);
        let _ = std::fs::remove_dir_all(&repo);
    }

    #[test]
    fn index_lines_carry_title_summary_and_merge() {
        let mut t = Ticket::new("T-031", "Per-hole scorecard", Kind::Task, Status::Done);
        t.meta.updated = "2026-12-06T18:14:57Z".parse().unwrap();
        t.append_section(
            sections::SUMMARY,
            "The course-complete screen now shows a scorecard. Retrying counts once.\n\nMerged: dc687b2 into main",
        );
        assert_eq!(
            index_line(&t),
            "T-031 2026-12-06 Per-hole scorecard. The course-complete screen now shows a scorecard. Merged dc687b2."
        );
        assert_eq!(
            first_sentence("Players can press two keys (e.g. up then left) now. More."),
            "Players can press two keys (e.g. up then left) now."
        );
        let long = first_sentence(&"word ".repeat(60));
        assert!(long.ends_with("word…") && long.chars().count() <= MAX_SUMMARY + 1, "{long}");
        let mut d = Ticket::new("T-006", "Root gitignore", Kind::Task, Status::Dismissed);
        d.meta.updated = t.meta.updated;
        assert_eq!(index_line(&d), "T-006 2026-12-06 Root gitignore. Dismissed.");
    }

    #[test]
    fn the_index_nests_tasks_and_its_ids_read_back() {
        let r = Ticket::new("R-001", "Login", Kind::Request, Status::Done);
        let mut a = Ticket::new("T-001", "Form", Kind::Task, Status::Done);
        a.meta.parent = Some("R-001".into());
        let lone = Ticket::new("T-009", "Typo", Kind::Task, Status::Done);
        let entries = index_entries(&[&r, &a, &lone]);
        let lines: Vec<&str> = entries.lines().collect();
        assert!(lines[0].starts_with("- R-001 "));
        assert!(lines[1].starts_with("  - T-001 "));
        assert!(lines[2].starts_with("- T-009 "));

        let text = append_to_index("", &entries);
        assert!(text.starts_with("# Archive"));
        let ids: Vec<String> = indexed_ids(&text).into_iter().collect();
        assert_eq!(ids, ["R-001", "T-001", "T-009"]);
        // The header's example path is not an id.
        assert!(!indexed_ids(INDEX_HEADER).iter().any(|i| i.contains('<')));
    }
}
