//! Every decision the product manager makes, kept as data so it outlives
//! the ticket it was made on.
//!
//! The orchestrator appends one line to `.dibber/decisions.jsonl` whenever
//! you settle an escalation, approve or reject a spec, or answer the
//! refiner's questions. The docs gardener turns the ones since its last run
//! into Architecture Decision Records (`docs/adr/`, MADR), so the same
//! question never has to be asked twice.

use std::io::Write;
use std::path::{Path, PathBuf};

use anyhow::Result;
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

use crate::config::DIBBER_DIR;
use crate::ticket::{Status, Ticket};
use crate::workflow::HumanAction;

/// What a decision was about: an escalation, a spec, or refiner questions.
#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum DecisionKind {
    Escalation,
    Spec,
    Questions,
}

/// One decision you made (or one made for you), kept for the docs gardener.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct Decision {
    pub ticket: String,
    pub title: String,
    pub kind: DecisionKind,
    pub at: DateTime<Utc>,
    /// What was asked.
    pub question: String,
    /// What you chose, plus any note you wrote.
    pub answer: String,
    /// The other options on the table (for an ADR's "considered options").
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub options: Vec<String>,
}

/// Where the decisions log lives in a repo.
pub fn path(repo: &Path) -> PathBuf {
    repo.join(DIBBER_DIR).join("decisions.jsonl")
}

/// The decision a human action on `t` makes, if it is one. Call it before
/// the action is applied (the escalation and questions are still on `t`).
pub fn from_action(t: &Ticket, action: &HumanAction, at: DateTime<Utc>) -> Option<Decision> {
    let make = |kind, question: String, answer: String, options: Vec<String>| Decision {
        ticket: t.id().to_string(),
        title: t.meta.title.clone(),
        kind,
        at,
        question,
        answer,
        options,
    };
    let with_note = |what: &str, note: &str| {
        if note.trim().is_empty() { what.to_string() } else { format!("{what}. {}", note.trim()) }
    };
    match (t.meta.status, action) {
        (Status::NeedsHuman, HumanAction::ResolveEscalation { choice, note }) => {
            let e = t.meta.escalation.as_ref()?;
            let picked = choice.and_then(|i| e.options.get(i)).map_or("Use your judgement", |c| c.label.as_str());
            let options = e.options.iter().map(|c| c.label.clone()).collect();
            Some(make(DecisionKind::Escalation, e.decision.trim().to_string(), with_note(picked, note), options))
        }
        (Status::SpecReview, HumanAction::ApproveSpec { note }) => Some(make(
            DecisionKind::Spec,
            "Is this spec what you want built?".into(),
            with_note("Approved as written", note),
            vec![],
        )),
        (Status::SpecReview, HumanAction::RejectSpec { comment }) => Some(make(
            DecisionKind::Spec,
            "Is this spec what you want built?".into(),
            with_note("Sent back", comment),
            vec![],
        )),
        (Status::AwaitingUser, HumanAction::AnswerQuestions { answers, note }) => {
            let mut qa = vec![];
            for (q, a) in t.meta.questions.iter().zip(answers) {
                let pick = a.choice.and_then(|i| q.options.get(i)).cloned().unwrap_or_default();
                let answer = match (pick.is_empty(), a.note.trim().is_empty()) {
                    (true, true) => continue, // skipped: left to the refiner
                    (false, true) => pick,
                    (true, false) => a.note.trim().to_string(),
                    (false, false) => format!("{pick}. {}", a.note.trim()),
                };
                qa.push(format!("{} → {answer}", q.question.trim()));
            }
            if !note.trim().is_empty() {
                qa.push(format!("Note → {}", note.trim()));
            }
            (!qa.is_empty())
                .then(|| make(DecisionKind::Questions, "The refiner's questions".into(), qa.join("\n"), vec![]))
        }
        (Status::AwaitingUser, HumanAction::Answer { text }) if !text.trim().is_empty() => {
            let asked = t.meta.questions.iter().map(|q| q.question.trim().to_string()).collect::<Vec<_>>().join(" / ");
            Some(make(DecisionKind::Questions, asked, text.trim().to_string(), vec![]))
        }
        _ => None,
    }
}

/// Add a decision to the log.
pub fn append(repo: &Path, d: &Decision) -> Result<()> {
    let mut f = std::fs::OpenOptions::new().create(true).append(true).open(path(repo))?;
    writeln!(f, "{}", serde_json::to_string(d)?)?;
    Ok(())
}

/// Decisions made after `since` (all of them when None), oldest first.
pub fn load(repo: &Path, since: Option<DateTime<Utc>>) -> Vec<Decision> {
    std::fs::read_to_string(path(repo))
        .unwrap_or_default()
        .lines()
        .filter_map(|l| serde_json::from_str::<Decision>(l).ok())
        .filter(|d| since.is_none_or(|s| d.at > s))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::escalation::{Answer, Choice, Escalation, Question};
    use crate::ticket::Kind;

    #[test]
    fn records_what_you_decided_and_what_else_was_on_the_table() {
        let now = Utc::now();
        let mut t = Ticket::new("T-001", "Save drafts", Kind::Task, Status::NeedsHuman);
        t.meta.escalation = Some(Escalation::system(
            "x",
            "Keep the old file format?",
            vec![Choice::new("Keep it", "", None), Choice::new("Migrate", "", None)],
        ));
        let d = from_action(&t, &HumanAction::ResolveEscalation { choice: Some(1), note: "users asked".into() }, now)
            .unwrap();
        assert_eq!(
            (d.kind, d.question.as_str(), d.answer.as_str()),
            (DecisionKind::Escalation, "Keep the old file format?", "Migrate. users asked")
        );
        assert_eq!(d.options, vec!["Keep it", "Migrate"]);

        let mut q = Ticket::new("R-001", "Greet", Kind::Request, Status::AwaitingUser);
        q.meta.questions = vec![
            Question {
                question: "Which greeting?".into(),
                why: String::new(),
                options: vec!["Hello".into(), "Hi".into()],
            },
            Question { question: "Where?".into(), why: String::new(), options: vec![] },
        ];
        let answers =
            vec![Answer { choice: Some(1), note: String::new() }, Answer { choice: None, note: String::new() }];
        let d = from_action(&q, &HumanAction::AnswerQuestions { answers, note: String::new() }, now).unwrap();
        assert_eq!(d.answer, "Which greeting? → Hi", "skipped questions aren't decisions");

        let busy = Ticket::new("T-002", "x", Kind::Task, Status::Todo);
        assert!(from_action(&busy, &HumanAction::Promote, now).is_none());

        let dir = std::env::temp_dir().join(format!("dibber-decisions-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join(DIBBER_DIR)).unwrap();
        append(&dir, &d).unwrap();
        assert_eq!(load(&dir, None).len(), 1);
        assert!(load(&dir, Some(now)).is_empty(), "only decisions after the last run");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
