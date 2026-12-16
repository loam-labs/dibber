//! The project chat: you ask about the project, a read-only run answers
//! from what it reads (tickets, decisions, metrics, run logs, code) and
//! cites it. When the answer means work should change it suggests a
//! request; you file it or not. Nothing here writes.
//!
//! This module builds the run's input (a brief of what Dibber knows right
//! now, plus the conversation) and turns its outcome into a reply.

use std::collections::BTreeMap;
use std::path::Path;

use crate::config::DIBBER_DIR;
use crate::forecast::{Eta, human_duration};
use crate::ticket::{Status, Ticket};
use crate::workflow::{Outcome, SuggestedRequest};

/// One question and its answer, earlier in the chat.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Turn {
    pub question: String,
    pub answer: String,
}

/// The chat's answer to your latest question.
#[derive(Clone, Debug, PartialEq, Eq, Default)]
pub struct Reply {
    pub message: String,
    pub sources: Vec<String>,
    pub request: Option<SuggestedRequest>,
    /// The run didn't answer: why.
    pub error: Option<String>,
    /// What the run cost (turns and tokens), for the benchmarks.
    pub turns: u32,
    pub tokens_in: u64,
    pub tokens_out: u64,
    pub tokens_cached: u64,
}

/// An agent run going right now: (ticket, role, what it's doing, seconds so far).
pub type Live = (String, String, String, u64);

/// Done and dismissed tickets beyond this many (newest first) are left out.
const RECENT_CLOSED: usize = 20;
/// Earlier turns beyond this many are left out of the input.
const MAX_TURNS: usize = 8;

/// What Dibber knows this minute, for the run's input.
pub fn brief(repo: &Path, board: &[Ticket], live: &[Live], etas: &BTreeMap<String, Eta>) -> String {
    let files = ticket_files(repo);
    let mut open: Vec<&Ticket> =
        board.iter().filter(|t| !matches!(t.meta.status, Status::Done | Status::Dismissed)).collect();
    open.sort_by(|a, b| a.id().cmp(b.id()));
    let mut closed: Vec<&Ticket> =
        board.iter().filter(|t| matches!(t.meta.status, Status::Done | Status::Dismissed)).collect();
    closed.sort_by_key(|t| std::cmp::Reverse(t.meta.updated));
    closed.truncate(RECENT_CLOSED);

    let line = |t: &Ticket| {
        let mut l = format!("- {} [{}] {}", t.id(), t.meta.status, t.meta.title);
        if let Some(f) = files.get(t.id()) {
            l.push_str(&format!(" (`{f}`)"));
        }
        if let Some((_, role, doing, secs)) = live.iter().find(|r| r.0 == t.id()) {
            l.push_str(&format!(" · the {role} is working on it ({} so far", human_duration(*secs as f64)));
            if !doing.trim().is_empty() {
                l.push_str(&format!(", last: {}", doing.trim()));
            }
            l.push(')');
        }
        if let Some(e) = etas.get(t.id()) {
            l.push_str(&format!(" · ETA ~{} (85%: {})", human_duration(e.p50_secs), human_duration(e.p85_secs)));
        }
        if let Some(run) = latest_run(repo, t.id()) {
            l.push_str(&format!(" · latest run log `{run}`"));
        }
        l
    };
    let mut out = format!("# The project right now ({})\n\n", chrono::Utc::now().format("%Y-%m-%d %H:%M UTC"));
    out.push_str(&format!("## Open work ({})\n", open.len()));
    if open.is_empty() {
        out.push_str("(none)\n");
    }
    for t in open {
        out.push_str(&line(t));
        out.push('\n');
    }
    if !closed.is_empty() {
        out.push_str("\n## Recently finished or dismissed\n");
        for t in closed {
            out.push_str(&line(t));
            out.push('\n');
        }
    }
    out.push_str(&format!(
        "\nAlso readable: `{DIBBER_DIR}/decisions.jsonl` (your past decisions), `{DIBBER_DIR}/metrics.jsonl` \
         (every status change), `{DIBBER_DIR}/archive/index.md` (one line per older finished ticket), \
         `{DIBBER_DIR}/product.md` (goals), and the code.\n"
    ));
    out
}

/// The run's input: the brief, the chat so far, and the question.
pub fn input(brief: &str, history: &[Turn], question: &str) -> String {
    let mut out = brief.to_string();
    let earlier = &history[history.len().saturating_sub(MAX_TURNS)..];
    if !earlier.is_empty() {
        out.push_str("\n# The chat so far\n");
        for t in earlier {
            out.push_str(&format!("\n**You:** {}\n\n**Assistant:** {}\n", t.question.trim(), t.answer.trim()));
        }
    }
    out.push_str(&format!("\n# The question\n\n{}\n", question.trim()));
    out
}

/// What the run said, as a reply for the chat.
pub fn reply(outcome: Outcome) -> Reply {
    match outcome {
        Outcome::Answer { message, sources, request } => Reply { message, sources, request, ..Reply::default() },
        Outcome::Failed { error } => Reply { error: Some(error), ..Reply::default() },
        Outcome::ModelProblem { error, .. } => Reply { error: Some(error), ..Reply::default() },
        Outcome::Cancelled => Reply { error: Some("stopped".into()), ..Reply::default() },
        other => Reply { error: Some(format!("the run ended without an answer ({other:?})")), ..Reply::default() },
    }
}

/// What a tool call reads, in a few words, for the chat's "reading…" line.
pub fn doing(tool: &str, arguments: &str) -> String {
    let args: serde_json::Value = serde_json::from_str(arguments).unwrap_or_default();
    let arg = |k: &str| args.get(k).and_then(|v| v.as_str()).unwrap_or("").to_string();
    match tool {
        "read_file" => format!("reading {}", arg("path")),
        "list_dir" => format!("looking in {}", arg("path")),
        "grep" => format!("searching for {}", arg("pattern")),
        "web_search" => format!("searching the web for {}", arg("query")),
        "fetch_url" => format!("reading {}", arg("url")),
        "answer" => "writing the answer".into(),
        other => other.replace('_', " "),
    }
}

/// Ticket id -> its file, relative to the repo.
fn ticket_files(repo: &Path) -> BTreeMap<String, String> {
    let mut out = BTreeMap::new();
    for folder in ["tickets", "archive"] {
        for e in std::fs::read_dir(repo.join(DIBBER_DIR).join(folder)).into_iter().flatten().flatten() {
            let name = e.file_name().to_string_lossy().into_owned();
            let Some(stem) = name.strip_suffix(".md") else { continue };
            // "T-003-some-title" -> "T-003": the id is the first two dash parts.
            let id: Vec<&str> = stem.splitn(3, '-').collect();
            if id.len() >= 2 {
                out.insert(format!("{}-{}", id[0], id[1]), format!("{DIBBER_DIR}/{folder}/{name}"));
            }
        }
    }
    out
}

/// The newest run log of a ticket, relative to the repo.
fn latest_run(repo: &Path, id: &str) -> Option<String> {
    let dir = repo.join(DIBBER_DIR).join("runs").join(id);
    let newest = std::fs::read_dir(dir)
        .ok()?
        .flatten()
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .filter(|n| n.ends_with(".jsonl"))
        .max()?; // names start with a timestamp
    Some(format!("{DIBBER_DIR}/runs/{id}/{newest}"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ticket::Kind;

    #[test]
    fn the_brief_lists_work_with_its_file_run_and_eta() {
        let repo = std::env::temp_dir().join(format!("dibber-ask-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&repo);
        std::fs::create_dir_all(repo.join(".dibber/tickets")).unwrap();
        std::fs::create_dir_all(repo.join(".dibber/runs/T-003")).unwrap();
        std::fs::write(repo.join(".dibber/tickets/T-003-cart-total.md"), "").unwrap();
        std::fs::write(repo.join(".dibber/runs/T-003/20261201-100000-coder.jsonl"), "").unwrap();
        std::fs::write(repo.join(".dibber/runs/T-003/20261207-090000-coder.jsonl"), "").unwrap();
        let board = vec![
            Ticket::new("T-003", "Cart total", Kind::Task, Status::InProgress),
            Ticket::new("T-001", "Old", Kind::Task, Status::Done),
        ];
        let live = vec![("T-003".to_string(), "coder".to_string(), "running npm test".to_string(), 240)];
        let etas = BTreeMap::from([("T-003".to_string(), Eta { p50_secs: 3600.0, p85_secs: 7200.0, human_secs: 0.0 })]);
        let b = brief(&repo, &board, &live, &etas);
        assert!(b.contains("- T-003 [in_progress] Cart total (`.dibber/tickets/T-003-cart-total.md`)"), "{b}");
        assert!(b.contains("the coder is working on it"), "{b}");
        assert!(b.contains("last: running npm test"), "{b}");
        assert!(b.contains("ETA ~"), "{b}");
        assert!(b.contains("`.dibber/runs/T-003/20261207-090000-coder.jsonl`"), "the newest log: {b}");
        assert!(b.contains("## Recently finished or dismissed\n- T-001 [done] Old"), "{b}");
        let _ = std::fs::remove_dir_all(&repo);
    }

    #[test]
    fn the_input_keeps_the_latest_turns_and_ends_with_the_question() {
        let turns: Vec<Turn> = (0..10).map(|i| Turn { question: format!("q{i}"), answer: format!("a{i}") }).collect();
        let text = input("BRIEF", &turns, "why?");
        assert!(text.starts_with("BRIEF") && text.ends_with("# The question\n\nwhy?\n"));
        assert!(!text.contains("q1\n") && text.contains("**You:** q2") && text.contains("**Assistant:** a9"));
    }

    #[test]
    fn an_answer_becomes_a_reply_and_anything_else_an_error() {
        let r = reply(Outcome::Answer {
            message: "Because of ADR 3".into(),
            sources: vec!["docs/adr/0003.md".into()],
            request: None,
        });
        assert_eq!((r.message.as_str(), r.error), ("Because of ADR 3", None));
        assert!(reply(Outcome::Failed { error: "out of turns".into() }).error.is_some());
    }
}
