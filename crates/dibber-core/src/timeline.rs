//! One ticket's history, oldest first, for the ticket panel's Timeline.
//!
//! Built from files that already exist: status changes in `metrics.jsonl`,
//! your decisions in `decisions.jsonl`, and agent transcripts in
//! `.dibber/runs/<id>/<stamp>-<role>.jsonl` (linked from the move the run
//! made, so you can open its log).

use std::path::{Path, PathBuf};

use chrono::{DateTime, NaiveDateTime, Utc};

use crate::config::DIBBER_DIR;
use crate::decisions;
use crate::metrics::{self, Transition};

/// Who did it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Actor {
    You,
    Dibber,
    /// An agent, by role name (`coder`).
    Agent(String),
}

#[derive(Debug, Clone, PartialEq)]
pub struct Entry {
    pub at: DateTime<Utc>,
    pub who: Actor,
    /// One line, e.g. "Moved to review".
    pub text: String,
    /// More, shown when the row is opened (the question you answered).
    pub detail: Option<String>,
    /// Tokens the agent run used (0 for others).
    pub tokens: u64,
    /// The run's transcript, for agent moves.
    pub run: Option<PathBuf>,
}

/// Everything that happened to ticket `id`, oldest first.
pub fn for_ticket(repo: &Path, id: &str) -> Vec<Entry> {
    let runs = runs(repo, id);
    let mut out: Vec<Entry> = metrics::load(repo)
        .unwrap_or_default()
        .into_iter()
        .filter(|t| t.ticket == id)
        .map(|t| from_transition(&t, &runs))
        .collect();
    out.extend(decisions::load(repo, None).into_iter().filter(|d| d.ticket == id).map(|d| Entry {
        at: d.at,
        who: Actor::You,
        text: format!("Decided: {}", first_line(&d.answer)),
        detail: Some(format!("{}\n\n{}", d.question.trim(), d.answer.trim())),
        tokens: 0,
        run: None,
    }));
    out.sort_by_key(|e| e.at);
    out
}

fn from_transition(t: &Transition, runs: &[(DateTime<Utc>, String, PathBuf)]) -> Entry {
    let who = match t.actor.as_str() {
        "human" => Actor::You,
        a => match a.strip_prefix("agent:") {
            Some(role) => Actor::Agent(role.to_string()),
            None => Actor::Dibber,
        },
    };
    let to = words(t.to.as_str());
    let text = match t.from {
        None => "Created".to_string(),
        Some(_) => format!("Moved to {to}"),
    };
    // The run that made this move: the latest one by that role started before it.
    let run = match &who {
        Actor::Agent(role) => runs
            .iter()
            .filter(|(at, r, _)| r == role && *at <= t.at)
            .max_by_key(|(at, ..)| *at)
            .map(|(.., p)| p.clone()),
        _ => None,
    };
    let detail = t.model.as_ref().map(|m| format!("Model: {m}"));
    Entry { at: t.at, who, text, detail, tokens: t.tokens_in + t.tokens_out, run }
}

/// Transcripts of the ticket's runs: (started, role, path).
fn runs(repo: &Path, id: &str) -> Vec<(DateTime<Utc>, String, PathBuf)> {
    let dir = repo.join(DIBBER_DIR).join("runs").join(id);
    let Ok(rd) = std::fs::read_dir(&dir) else { return vec![] };
    rd.filter_map(|e| e.ok())
        .filter_map(|e| {
            let name = e.file_name().to_string_lossy().strip_suffix(".jsonl")?.to_string();
            // 20261208-183450-coder: a local timestamp, then the role.
            let (stamp, role) = name.get(..15).zip(name.get(16..))?;
            let local = NaiveDateTime::parse_from_str(stamp, "%Y%m%d-%H%M%S").ok()?;
            let at = local.and_local_timezone(chrono::Local).earliest()?.with_timezone(&Utc);
            Some((at, role.to_string(), e.path()))
        })
        .collect()
}

/// "merge_review" -> "merge review"
fn words(s: &str) -> String {
    s.replace('_', " ")
}

fn first_line(s: &str) -> String {
    let line = s.lines().find(|l| !l.trim().is_empty()).unwrap_or("").trim();
    if line.chars().count() > 80 {
        format!("{}…", line.chars().take(79).collect::<String>())
    } else {
        line.to_string()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::decisions::{Decision, DecisionKind};
    use crate::ticket::{Kind, Status};

    #[test]
    fn merges_moves_decisions_and_runs_in_order() {
        let repo = std::env::temp_dir().join(format!("dibber-timeline-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&repo);
        let runs = repo.join(DIBBER_DIR).join("runs").join("T-001");
        std::fs::create_dir_all(&runs).unwrap();
        let local = |s: &str| {
            NaiveDateTime::parse_from_str(s, "%Y%m%d-%H%M%S")
                .unwrap()
                .and_local_timezone(chrono::Local)
                .earliest()
                .unwrap()
                .with_timezone(&Utc)
        };
        std::fs::write(runs.join("20261208-100000-coder.jsonl"), "").unwrap();
        let mv = |from: Option<Status>, to, at, actor: &str, tokens| Transition {
            ticket: "T-001".into(),
            kind: Kind::Task,
            size: None,
            from,
            to,
            at,
            actor: actor.into(),
            model: None,
            tokens_in: tokens,
            tokens_out: 0,
            tokens_cached: 0,
        };
        metrics::append(&repo, &mv(None, Status::Todo, local("20261208-095000"), "dibber", 0)).unwrap();
        metrics::append(
            &repo,
            &mv(Some(Status::InProgress), Status::Review, local("20261208-101500"), "agent:coder", 41_000),
        )
        .unwrap();
        let other =
            Transition { ticket: "T-002".into(), ..mv(None, Status::Todo, local("20261208-101500"), "dibber", 0) };
        metrics::append(&repo, &other).unwrap();
        decisions::append(
            &repo,
            &Decision {
                ticket: "T-001".into(),
                title: "x".into(),
                kind: DecisionKind::Questions,
                at: local("20261208-094500"),
                question: "Which stack?".into(),
                answer: "Vite + TypeScript\nbecause it's current".into(),
                options: vec![],
            },
        )
        .unwrap();

        let tl = for_ticket(&repo, "T-001");
        let texts: Vec<_> = tl.iter().map(|e| e.text.as_str()).collect();
        assert_eq!(texts, ["Decided: Vite + TypeScript", "Created", "Moved to review"]);
        assert_eq!(tl[2].who, Actor::Agent("coder".into()));
        assert_eq!(tl[2].tokens, 41_000);
        assert!(tl[2].run.as_ref().is_some_and(|p| p.ends_with("20261208-100000-coder.jsonl")));
        let _ = std::fs::remove_dir_all(&repo);
    }
}
