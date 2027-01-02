//! The assumptions ledger: what agents decided instead of asking you.
//!
//! The refiner and the coder are told to make a reasonable call rather than
//! interrupt you, and to say so. Each such call is one line in
//! `.dibber/assumptions.jsonl` (an open, append-friendly format), linked to
//! its ticket and marked reversible or one-way. You review them async, on the
//! ticket or the review screen: confirm one, or reject it, which files a
//! follow-up request so the refiner fixes the consequences. Unreviewed
//! assumptions feed the autonomy dial (`autonomy.rs`): one-way ones, or many,
//! make a gate wait for you.
//!
//! This file is pure data plus reading and writing; the orchestrator, the
//! single writer, calls it.

use std::path::{Path, PathBuf};

use anyhow::Result;
use chrono::{DateTime, Utc};
use serde::{Deserialize, Deserializer, Serialize};

use crate::config::DIBBER_DIR;

/// One assumption as an agent reports it. A bare string means reversible.
#[derive(Serialize, Clone, PartialEq, Debug)]
pub struct Assumed {
    pub text: String,
    /// Costly to undo later (data shape, public API, deleting things).
    #[serde(default)]
    pub one_way: bool,
}

impl<'de> Deserialize<'de> for Assumed {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        #[derive(Deserialize)]
        #[serde(untagged)]
        enum Raw {
            Text(String),
            Full {
                text: String,
                #[serde(default)]
                one_way: bool,
            },
        }
        Ok(match Raw::deserialize(d)? {
            Raw::Text(text) => Assumed { text, one_way: false },
            Raw::Full { text, one_way } => Assumed { text, one_way },
        })
    }
}

/// Whether an assumption waits for you. Only one-way ones do: a reversible
/// one is noted, cheap to change later by asking.
#[derive(Serialize, Deserialize, Clone, Copy, PartialEq, Eq, Debug, Default)]
#[serde(rename_all = "snake_case")]
pub enum Status {
    /// One-way, not reviewed yet.
    #[default]
    Open,
    /// Reversible: recorded, not waiting for you.
    Noted,
    Confirmed,
    Rejected,
}

/// One assumption an agent made while working, kept in the project's ledger.
#[derive(Serialize, Deserialize, Clone, PartialEq, Debug)]
pub struct Entry {
    /// `T-003/A1`: unique across the project.
    pub id: String,
    pub ticket: String,
    pub text: String,
    #[serde(default)]
    pub one_way: bool,
    /// Who assumed it: `coder`, `refiner`.
    pub by: String,
    pub at: DateTime<Utc>,
    #[serde(default)]
    pub status: Status,
    /// On a rejection: the follow-up request filed for it.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub follow_up: String,
}

impl Entry {
    fn line(&self) -> String {
        let state = match self.status {
            Status::Open => "One-way, waiting for your review.".to_string(),
            Status::Noted => "Noted.".to_string(),
            Status::Confirmed => "Confirmed.".to_string(),
            Status::Rejected if self.follow_up.is_empty() => "Rejected.".to_string(),
            Status::Rejected => format!("Rejected, follow-up {}.", self.follow_up),
        };
        let short = self.id.rsplit('/').next().unwrap_or(&self.id);
        let text = self.text.trim().trim_end_matches('.');
        format!("- **{short}** {text}. {state}")
    }
}

/// What an agent's finished run says it assumed (coder and refiner).
pub fn in_outcome(o: &crate::workflow::Outcome) -> Vec<Assumed> {
    use crate::workflow::Outcome;
    match o {
        Outcome::SubmitForReview { assumptions, .. } => assumptions.clone(),
        Outcome::ProposeSpec(p) => p.assumptions.clone(),
        _ => vec![],
    }
}

/// Where the assumptions ledger lives in a repo.
pub fn path(repo: &Path) -> PathBuf {
    repo.join(DIBBER_DIR).join("assumptions.jsonl")
}

/// Read the ledger; a missing or unreadable file is an empty ledger.
/// A reversible entry left open by an older Dibber reads as noted.
pub fn load(repo: &Path) -> Vec<Entry> {
    let Ok(text) = std::fs::read_to_string(path(repo)) else { return vec![] };
    let mut ledger: Vec<Entry> = text.lines().filter_map(|l| serde_json::from_str(l).ok()).collect();
    for e in ledger.iter_mut().filter(|e| !e.one_way && e.status == Status::Open) {
        e.status = Status::Noted;
    }
    ledger
}

fn save(repo: &Path, entries: &[Entry]) -> Result<()> {
    let mut out = String::new();
    for e in entries {
        out.push_str(&serde_json::to_string(e)?);
        out.push('\n');
    }
    std::fs::create_dir_all(repo.join(DIBBER_DIR))?;
    std::fs::write(path(repo), out)?;
    Ok(())
}

/// The ledger with `new` appended for `ticket`: ids continue the ticket's
/// numbering, and a text already recorded for the ticket is not repeated.
/// Returns the entries that were really added.
pub fn add(ledger: &mut Vec<Entry>, ticket: &str, by: &str, new: &[Assumed], at: DateTime<Utc>) -> Vec<Entry> {
    let mut added = vec![];
    for a in new {
        let text = a.text.trim();
        if text.is_empty() || ledger.iter().any(|e| e.ticket == ticket && e.text == text) {
            continue;
        }
        let numbers =
            ledger.iter().filter(|e| e.ticket == ticket).filter_map(|e| e.id.rsplit("/A").next()?.parse().ok());
        let n = numbers.max().unwrap_or(0u32) + 1;
        let e = Entry {
            id: format!("{ticket}/A{n}"),
            ticket: ticket.to_string(),
            text: text.to_string(),
            one_way: a.one_way,
            by: by.to_string(),
            at,
            status: if a.one_way { Status::Open } else { Status::Noted },
            follow_up: String::new(),
        };
        ledger.push(e.clone());
        added.push(e);
    }
    added
}

/// A new spec replaces the last draft, and what that draft assumed goes with
/// it: you may have said the opposite since. What you decided yourself stays.
/// Returns the whole ledger.
pub fn drop_draft(repo: &Path, ticket: &str, by: &str) -> Result<Vec<Entry>> {
    let mut ledger = load(repo);
    let before = ledger.len();
    let undecided = |e: &Entry| matches!(e.status, Status::Open | Status::Noted);
    ledger.retain(|e| !(e.ticket == ticket && e.by == by && undecided(e)));
    if ledger.len() != before {
        save(repo, &ledger)?;
    }
    Ok(ledger)
}

/// Record an agent's assumptions on disk. Returns the whole ledger.
pub fn record(repo: &Path, ticket: &str, by: &str, new: &[Assumed]) -> Result<Vec<Entry>> {
    let mut ledger = load(repo);
    if !add(&mut ledger, ticket, by, new, Utc::now()).is_empty() {
        save(repo, &ledger)?;
    }
    Ok(ledger)
}

/// Confirm or reject one open assumption (`T-003/A1`). Returns it as it now
/// stands, or an error if it doesn't exist or was already decided.
pub fn decide(ledger: &mut [Entry], id: &str, status: Status, follow_up: &str) -> Result<Entry> {
    let e = ledger.iter_mut().find(|e| e.id == id).ok_or_else(|| anyhow::anyhow!("no assumption {id}"))?;
    if e.status != Status::Open {
        anyhow::bail!("{id} was already decided");
    }
    e.status = status;
    e.follow_up = follow_up.to_string();
    Ok(e.clone())
}

/// Replace the ledger on disk with `ledger`.
pub fn write(repo: &Path, ledger: &[Entry]) -> Result<()> {
    save(repo, ledger)
}

/// The ticket's "Assumptions" section, rendered from the ledger.
pub fn render(ledger: &[Entry], ticket: &str) -> String {
    ledger.iter().filter(|e| e.ticket == ticket).map(Entry::line).collect::<Vec<_>>().join("\n")
}

/// The ids of a ticket's assumptions.
pub fn ids(ledger: &[Entry], ticket: &str) -> Vec<String> {
    ledger.iter().filter(|e| e.ticket == ticket).map(|e| e.id.clone()).collect()
}

/// How many of a ticket's assumptions still wait for you.
pub fn open_count(ledger: &[Entry], ticket: &str) -> usize {
    ledger.iter().filter(|e| e.ticket == ticket && e.status == Status::Open).count()
}

/// The request text for a rejected assumption.
pub fn follow_up_text(e: &Entry) -> String {
    format!(
        "I reject an assumption the {} made on {}: \"{}\". It was wrong. Find what was built on it, and fix it.",
        e.by, e.ticket, e.text
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn a(text: &str, one_way: bool) -> Assumed {
        Assumed { text: text.into(), one_way }
    }

    #[test]
    fn strings_and_objects_both_parse() {
        let v: Vec<Assumed> = serde_json::from_str(r#"["plain", {"text":"drop table","one_way":true}]"#).unwrap();
        assert_eq!(v, vec![a("plain", false), a("drop table", true)]);
    }

    #[test]
    fn ids_continue_per_ticket_and_repeats_are_skipped() {
        let mut l = vec![];
        let at = Utc::now();
        let first = add(&mut l, "T-001", "coder", &[a("x", false), a(" ", false), a("y", true)], at);
        assert_eq!(first.iter().map(|e| e.id.as_str()).collect::<Vec<_>>(), ["T-001/A1", "T-001/A2"]);
        let again = add(&mut l, "T-001", "coder", &[a("x", false), a("z", false)], at);
        assert_eq!(again.len(), 1);
        assert_eq!(again[0].id, "T-001/A3");
        assert_eq!(add(&mut l, "T-002", "refiner", &[a("x", false)], at)[0].id, "T-002/A1");
    }

    #[test]
    fn a_new_draft_drops_what_the_last_one_assumed_but_not_your_decisions() {
        let dir = std::env::temp_dir().join(format!("dibber-assume-draft-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let mut l = record(&dir, "R-001", "refiner", &[a("due today", false), a("no accounts", true)]).unwrap();
        decide(&mut l, "R-001/A2", Status::Confirmed, "").unwrap();
        write(&dir, &l).unwrap();
        record(&dir, "T-002", "refiner", &[a("other ticket", false)]).unwrap();

        drop_draft(&dir, "R-001", "refiner").unwrap();
        let l = record(&dir, "R-001", "refiner", &[a("due after the interval", false)]).unwrap();
        let ids: Vec<_> = l.iter().map(|e| (e.id.as_str(), e.text.as_str())).collect();
        assert_eq!(
            ids,
            [("R-001/A2", "no accounts"), ("T-002/A1", "other ticket"), ("R-001/A3", "due after the interval")]
        );
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn deciding_once_and_rendering() {
        let mut l = vec![];
        add(&mut l, "T-001", "coder", &[a("ttl is 30 days", false), a("column is dropped", true)], Utc::now());
        assert_eq!(open_count(&l, "T-001"), 1, "only the one-way one waits");
        decide(&mut l, "T-001/A2", Status::Rejected, "R-009").unwrap();
        assert!(decide(&mut l, "T-001/A2", Status::Confirmed, "").is_err());
        assert!(decide(&mut l, "T-001/A9", Status::Confirmed, "").is_err());
        assert_eq!(open_count(&l, "T-001"), 0);
        let text = render(&l, "T-001");
        assert!(text.contains("**A1** ttl is 30 days. Noted."), "{text}");
        assert!(text.contains("**A2** column is dropped. Rejected, follow-up R-009."), "{text}");
    }

    #[test]
    fn the_ledger_round_trips_through_the_file() {
        let dir = std::env::temp_dir().join(format!("dibber-assume-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        record(&dir, "T-001", "coder", &[a("x", true)]).unwrap();
        let l = record(&dir, "T-001", "coder", &[a("x", true), a("y", false)]).unwrap();
        assert_eq!(l.len(), 2);
        assert_eq!(load(&dir), l);
        std::fs::remove_dir_all(&dir).ok();
    }
}
