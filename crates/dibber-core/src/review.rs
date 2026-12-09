//! The review screen's data: a ticket's diff as files, hunks and numbered
//! lines, with what the reviewer said placed on its lines. Pure, so the app
//! can render it and the tests can check it; reading git happens in `load`.
//!
//! Your own review goes back through `HumanAction::FinishReview`
//! (`workflow.rs`), so the orchestrator stays the only writer.

use std::path::Path;

use anyhow::Result;

use crate::autonomy::{Autonomy, Risk, Signals};
use crate::ticket::{Ticket, sections};

/// What a line of a diff is: added, removed or context.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LineKind {
    Context,
    Added,
    Removed,
}

/// One line of a diff hunk.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Line {
    pub kind: LineKind,
    /// In the base's file; None for an added line.
    pub old: Option<u32>,
    /// In the branch's file; None for a removed line.
    pub new: Option<u32>,
    pub text: String,
}

/// One hunk of a file's diff.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Hunk {
    /// The `@@ ... @@` line, context included.
    pub header: String,
    pub lines: Vec<Line>,
}

/// One file's changes in a ticket's diff.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct FileDiff {
    /// The branch's path (the base's for a deleted file).
    pub path: String,
    /// Set when the file was renamed: its old path.
    pub from: Option<String>,
    pub added: usize,
    pub removed: usize,
    pub binary: bool,
    pub hunks: Vec<Hunk>,
}

/// Parse `git diff` output (unified, default context).
pub fn parse(diff: &str) -> Vec<FileDiff> {
    let mut files: Vec<FileDiff> = vec![];
    let (mut old_no, mut new_no) = (0u32, 0u32);
    for l in diff.lines() {
        if let Some(rest) = l.strip_prefix("diff --git ") {
            // "a/x b/x": the b side, refined by the +++ / rename lines below.
            let path = rest.split_once(" b/").map_or(rest, |(_, b)| b).to_string();
            files.push(FileDiff { path, ..FileDiff::default() });
            continue;
        }
        let Some(f) = files.last_mut() else { continue };
        if let Some(h) = l.strip_prefix("@@ ") {
            let num = |sign: char| -> u32 {
                h.split_whitespace()
                    .find_map(|p| p.strip_prefix(sign))
                    .and_then(|p| p.split(',').next()?.parse().ok())
                    .unwrap_or(1)
            };
            (old_no, new_no) = (num('-'), num('+'));
            f.hunks.push(Hunk { header: l.to_string(), lines: vec![] });
            continue;
        }
        let Some(hunk) = f.hunks.last_mut() else {
            // Headers between `diff --git` and the first hunk.
            if let Some(p) = l.strip_prefix("rename from ") {
                f.from = Some(p.to_string());
            } else if let Some(p) = l.strip_prefix("rename to ") {
                f.path = p.to_string();
            } else if let Some(p) = l.strip_prefix("+++ b/") {
                f.path = p.to_string();
            } else if let Some(p) = l.strip_prefix("--- a/")
                && l != "--- /dev/null"
                && f.path.is_empty()
            {
                f.path = p.to_string();
            } else if l.starts_with("Binary files ") {
                f.binary = true;
            }
            continue;
        };
        let (kind, text) = match l.chars().next() {
            Some('+') => (LineKind::Added, &l[1..]),
            Some('-') => (LineKind::Removed, &l[1..]),
            Some(' ') => (LineKind::Context, &l[1..]),
            Some('\\') => continue, // "\ No newline at end of file"
            _ => (LineKind::Context, l),
        };
        let line = match kind {
            LineKind::Added => {
                new_no += 1;
                f.added += 1;
                Line { kind, old: None, new: Some(new_no - 1), text: text.to_string() }
            }
            LineKind::Removed => {
                old_no += 1;
                f.removed += 1;
                Line { kind, old: Some(old_no - 1), new: None, text: text.to_string() }
            }
            LineKind::Context => {
                (old_no, new_no) = (old_no + 1, new_no + 1);
                Line { kind, old: Some(old_no - 1), new: Some(new_no - 1), text: text.to_string() }
            }
        };
        hunk.lines.push(line);
    }
    files
}

/// Something said about a place in the diff: a reviewer's blocker (`B1`),
/// a follow-up (`F2`), or yours (`P1`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Note {
    pub id: String,
    pub file: String,
    /// New-file line; 0 = the whole file.
    pub line: u32,
    pub text: String,
    /// Still to be answered by the coder (an open item).
    pub open: bool,
}

/// The ticket's notes that name a file: its follow-ups, and every blocking
/// item in the Review log (`- **B1** [BLOCKING] \`path:line\` text`).
pub fn notes(t: &Ticket) -> Vec<Note> {
    let mut out = vec![];
    for line in t.section(sections::REVIEW_LOG).unwrap_or_default().lines() {
        let Some(rest) = line.trim_start().strip_prefix("- **") else { continue };
        let Some((id, rest)) = rest.split_once("**") else { continue };
        let rest = rest.trim_start().strip_prefix("[BLOCKING]").unwrap_or(rest).trim_start();
        let Some(rest) = rest.strip_prefix('`') else { continue };
        let Some((place, text)) = rest.split_once('`') else { continue };
        let (file, line) = split_place(place);
        // A later round reuses ids: the newest note under an id wins.
        out.retain(|n: &Note| !(n.id == id && n.file == file));
        out.push(Note {
            id: id.to_string(),
            file,
            line,
            text: text.trim().to_string(),
            open: t.meta.open_items.iter().any(|o| o == id),
        });
    }
    for f in &t.meta.follow_ups {
        if let Some(file) = &f.file {
            let text =
                if f.note.trim().is_empty() { f.title.clone() } else { format!("{}: {}", f.title, f.note.trim()) };
            out.push(Note { id: f.id.clone(), file: file.clone(), line: f.line.unwrap_or(0), text, open: false });
        }
    }
    out
}

/// "src/a.rs:12-14" -> ("src/a.rs", 12); "src/a.rs" -> ("src/a.rs", 0).
fn split_place(place: &str) -> (String, u32) {
    if let Some((file, nums)) = place.rsplit_once(':')
        && let Some(n) = nums.split('-').next().and_then(|n| n.parse().ok())
    {
        return (file.to_string(), n);
    }
    (place.to_string(), 0)
}

/// Everything the review screen shows for one ticket.
#[derive(Clone, Debug, Default)]
pub struct Review {
    /// The ticket's branch.
    pub branch: String,
    /// `git diff base...branch`, as git printed it.
    pub diff: String,
    pub files: Vec<FileDiff>,
    pub notes: Vec<Note>,
}

/// Read the ticket's changes since it branched from `base` (read-only git;
/// `<remote>/<base>` when only the remote has the base branch).
pub fn load(repo: &Path, base: &str, t: &Ticket) -> Result<Review> {
    let branch = t.meta.branch.clone().unwrap_or_else(|| format!("dibber/{}", t.id()));
    anyhow::ensure!(has_commit(repo, &branch), "{} has no branch to review yet", t.id());
    let base = resolve_base(repo, base);
    let diff = crate::git::diff(repo, &base, &branch)?;
    Ok(Review { branch, files: parse(&diff), notes: notes(t), diff })
}

fn has_commit(repo: &Path, r: &str) -> bool {
    crate::git::git(repo, &["rev-parse", "--verify", "--quiet", &format!("{r}^{{commit}}")]).is_ok()
}

/// `base`, or `origin/<base>` when only the remote has it.
pub fn resolve_base(repo: &Path, base: &str) -> String {
    if has_commit(repo, base) { base.to_string() } else { format!("origin/{base}") }
}

/// What the merge gate knows about a ticket besides its branch: open
/// assumptions and whether its request's forecast is low-confidence.
pub fn ticket_signals(repo: &Path, t: &Ticket) -> Signals {
    let one_way_open = crate::assumptions::open_count(&crate::assumptions::load(repo), t.id());
    let request = t.meta.parent.as_deref().unwrap_or(t.id());
    let low_forecast = crate::forecast::load_records(repo).iter().any(|r| r.ticket == request && r.low_confidence);
    Signals { one_way_open, low_forecast, ..Default::default() }
}

/// Why merging `branch` into `base` waits for you, read from git: the same
/// list the merge gate weighs (`autonomy::merge_risk_list`), so the review
/// screen and the gate never disagree. Also returns the changed files.
pub fn merge_risks(
    repo: &Path,
    base: &str,
    branch: &str,
    t: &Ticket,
    mut x: Signals,
    has_checks: bool,
    a: &Autonomy,
) -> Result<(Vec<Risk>, Vec<String>)> {
    let changed = crate::git::changed_files(repo, base, branch)?;
    x.lines_changed = crate::git::lines_changed(repo, base, branch)?;
    x.deleted = crate::git::deleted_files(repo, base, branch)?;
    x.weakened = crate::autonomy::weakened_tests(&crate::git::diff(repo, base, branch)?);
    Ok((crate::autonomy::merge_risk_list(t, &changed, has_checks, &x, a), changed))
}

/// A file as the branch has it, for reading around a hunk. Text only.
pub fn file_at(repo: &Path, branch: &str, path: &str) -> Result<String> {
    anyhow::ensure!(!path.starts_with(['/', '-']) && !path.contains(".."), "not a path in the repo: {path}");
    let text = crate::git::git(repo, &["show", &format!("{branch}:{path}")])?;
    anyhow::ensure!(!text.contains('\0'), "{path} isn't text");
    Ok(text)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ticket::{Kind, Status};

    const DIFF: &str = "diff --git a/src/cart.rs b/src/cart.rs
index 1..2 100644
--- a/src/cart.rs
+++ b/src/cart.rs
@@ -10,4 +10,5 @@ fn total
 let a = 1;
-let b = 2;
+let b = 3;
+let c = 4;
 let d = 5;
\\ No newline at end of file
diff --git a/old.md b/new.md
similarity index 90%
rename from old.md
rename to new.md
diff --git a/logo.png b/logo.png
Binary files a/logo.png and b/logo.png differ
";

    #[test]
    fn a_diff_becomes_files_hunks_and_numbered_lines() {
        let files = parse(DIFF);
        assert_eq!(files.len(), 3);
        let cart = &files[0];
        assert_eq!((cart.path.as_str(), cart.added, cart.removed), ("src/cart.rs", 2, 1));
        let lines = &cart.hunks[0].lines;
        assert_eq!(lines.len(), 5, "the no-newline marker is not a line");
        assert_eq!((lines[0].old, lines[0].new), (Some(10), Some(10)));
        assert_eq!((lines[1].kind, lines[1].old, lines[1].new), (LineKind::Removed, Some(11), None));
        assert_eq!((lines[2].kind, lines[2].new, lines[2].text.as_str()), (LineKind::Added, Some(11), "let b = 3;"));
        assert_eq!((lines[4].old, lines[4].new), (Some(12), Some(13)));
        assert_eq!((files[1].path.as_str(), files[1].from.as_deref()), ("new.md", Some("old.md")));
        assert!(files[2].binary);
    }

    #[test]
    fn blockers_and_follow_ups_land_on_their_lines() {
        let mut t = Ticket::new("T-001", "Cart", Kind::Task, Status::MergeReview);
        t.append_section(
            sections::REVIEW_LOG,
            "**Round 1: changes requested**\n- **B1** [BLOCKING] `src/cart.rs:11` Off by one\n- [suggestion] `x.rs:2` meh",
        );
        t.append_section(
            sections::REVIEW_LOG,
            "**Product manager: changes requested**\n- **P1** [BLOCKING] `README.md` Say it",
        );
        t.meta.open_items = vec!["P1".into()];
        t.meta.follow_ups.push(crate::ticket::Lead {
            id: "F1".into(),
            kind: crate::ticket::LeadKind::Bug,
            title: "Empty cart".into(),
            file: Some("src/cart.rs".into()),
            line: Some(13),
            note: String::new(),
            risk: false,
            from: "reviewer".into(),
            status: Default::default(),
            resolution: String::new(),
        });
        let n = notes(&t);
        let found: Vec<_> = n.iter().map(|n| (n.id.as_str(), n.file.as_str(), n.line, n.open)).collect();
        assert_eq!(
            found,
            [("B1", "src/cart.rs", 11, false), ("P1", "README.md", 0, true), ("F1", "src/cart.rs", 13, false)]
        );
    }

    #[test]
    fn a_branch_is_loaded_for_review_and_its_files_read() {
        let repo = std::env::temp_dir().join(format!("dibber-review-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&repo);
        std::fs::create_dir_all(&repo).unwrap();
        let g = |args: &[&str]| crate::git::git(&repo, args).unwrap();
        g(&["init", "-q", "-b", "main"]);
        g(&["config", "user.email", "t@example.com"]);
        g(&["config", "user.name", "t"]);
        std::fs::write(repo.join("a.txt"), "one\ntwo\n").unwrap();
        g(&["add", "."]);
        g(&["commit", "-q", "-m", "base"]);
        g(&["checkout", "-q", "-b", "dibber/T-001"]);
        std::fs::write(repo.join("a.txt"), "one\n2\n").unwrap();
        g(&["commit", "-q", "-am", "change"]);
        g(&["checkout", "-q", "main"]);

        let t = Ticket::new("T-001", "Two", Kind::Task, Status::MergeReview);
        let r = load(&repo, "main", &t).unwrap();
        assert_eq!((r.files.len(), r.files[0].added, r.files[0].removed), (1, 1, 1));
        assert_eq!(file_at(&repo, &r.branch, "a.txt").unwrap(), "one\n2\n");
        assert!(file_at(&repo, &r.branch, "../x").is_err());
        assert!(load(&repo, "main", &Ticket::new("T-002", "None", Kind::Task, Status::Todo)).is_err());
        let _ = std::fs::remove_dir_all(&repo);
    }
}
