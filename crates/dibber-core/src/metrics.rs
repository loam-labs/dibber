//! Append-only history of every status change: `.dibber/metrics.jsonl`.
//!
//! This is the raw material for forecasting ("how long until X ships?") and
//! for retros. `histories` turns it into where each ticket's time went:
//! agents working, waiting in the queue, or waiting on you.

use std::collections::BTreeMap;
use std::io::Write;
use std::path::{Path, PathBuf};

use anyhow::Result;
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

use crate::config::DIBBER_DIR;
use crate::ticket::{Kind, Size, Status};

/// One status change of a ticket, with when and by whom.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct Transition {
    pub ticket: String,
    pub kind: Kind,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub size: Option<Size>,
    /// None = the ticket was just created.
    pub from: Option<Status>,
    pub to: Status,
    pub at: DateTime<Utc>,
    /// `human`, `dibber`, or `agent:<role>`.
    pub actor: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    #[serde(default, skip_serializing_if = "is_zero")]
    pub tokens_in: u64,
    #[serde(default, skip_serializing_if = "is_zero")]
    pub tokens_out: u64,
    /// Of `tokens_in`, the ones the server took from its prompt cache.
    #[serde(default, skip_serializing_if = "is_zero")]
    pub tokens_cached: u64,
}

fn is_zero(n: &u64) -> bool {
    *n == 0
}

/// Where the transition log lives in a repo.
pub fn path(repo: &Path) -> PathBuf {
    repo.join(DIBBER_DIR).join("metrics.jsonl")
}

/// Add a transition to the log.
pub fn append(repo: &Path, t: &Transition) -> Result<()> {
    let mut f = std::fs::OpenOptions::new().create(true).append(true).open(path(repo))?;
    writeln!(f, "{}", serde_json::to_string(t)?)?;
    Ok(())
}

/// Read the whole transition log.
pub fn load(repo: &Path) -> Result<Vec<Transition>> {
    let Ok(text) = std::fs::read_to_string(path(repo)) else {
        return Ok(vec![]);
    };
    // Skip lines that don't parse (e.g. a hand edit) rather than failing everything.
    Ok(text.lines().filter_map(|l| serde_json::from_str(l).ok()).collect())
}

// ---------------------------------------------------------------------------
// Where the time went
// ---------------------------------------------------------------------------

/// Who a ticket is waiting on while it sits in a status.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Bucket {
    /// An agent is working on it.
    Agent,
    /// Waiting for an agent (a free worker, its dependencies, the next role).
    Queue,
    /// Waiting on you: questions, spec/merge review, escalations, an open PR.
    Human,
}

/// None = time that doesn't count (backlog, finished, an epic's children at work).
pub fn bucket(s: Status) -> Option<Bucket> {
    use Status::*;
    match s {
        Refining | InProgress | InReview => Some(Bucket::Agent),
        Intake | Todo | Review | ChangesRequested => Some(Bucket::Queue),
        AwaitingUser | SpecReview | MergeReview | Merging | NeedsHuman | Acceptance => Some(Bucket::Human),
        Backlog | FannedOut | Done | Dismissed => None,
    }
}

/// Seconds spent in each bucket.
#[derive(Clone, Copy, Debug, Default, PartialEq, Serialize)]
pub struct TimeSplit {
    pub agent_secs: f64,
    pub queue_secs: f64,
    pub human_secs: f64,
}

impl TimeSplit {
    fn add(&mut self, b: Bucket, secs: f64) {
        match b {
            Bucket::Agent => self.agent_secs += secs,
            Bucket::Queue => self.queue_secs += secs,
            Bucket::Human => self.human_secs += secs,
        }
    }
}

/// One ticket's life so far, rebuilt from its transitions.
#[derive(Clone, Debug, PartialEq)]
pub struct TicketHistory {
    pub kind: Kind,
    /// The latest size it was given.
    pub size: Option<Size>,
    pub status: Status,
    pub split: TimeSplit,
    pub created: DateTime<Utc>,
    /// When it (last) reached done.
    pub done: Option<DateTime<Utc>>,
    /// Coder runs it took: each one ends by moving it out of in progress.
    pub coder_runs: u32,
}

/// Replay the log; time in the current status counts up to `now`.
pub fn histories(log: &[Transition], now: DateTime<Utc>) -> BTreeMap<String, TicketHistory> {
    let mut out: BTreeMap<String, (TicketHistory, DateTime<Utc>)> = BTreeMap::new();
    for t in log {
        let (h, since) = out.entry(t.ticket.clone()).or_insert_with(|| {
            let h = TicketHistory {
                kind: t.kind,
                size: None,
                status: t.to,
                split: TimeSplit::default(),
                created: t.at,
                done: None,
                coder_runs: 0,
            };
            (h, t.at)
        });
        if let Some(b) = bucket(h.status) {
            h.split.add(b, secs_between(*since, t.at));
        }
        if t.actor == "agent:coder" && t.from == Some(Status::InProgress) {
            h.coder_runs += 1;
        }
        h.status = t.to;
        h.size = t.size.or(h.size);
        if t.to == Status::Done {
            h.done = Some(t.at);
        }
        *since = t.at;
    }
    out.into_iter()
        .map(|(id, (mut h, since))| {
            if let Some(b) = bucket(h.status) {
                h.split.add(b, secs_between(since, now));
            }
            (id, h)
        })
        .collect()
}

/// The most recently finished tasks with their size and real agent time, so
/// the refiner sizes new work by comparison ("like T-012, an S that took 25
/// min") instead of guessing from scratch. `title` looks a ticket up on the board.
pub fn sizing_reference<'a>(
    hist: &BTreeMap<String, TicketHistory>,
    title: impl Fn(&str) -> Option<&'a str>,
    limit: usize,
) -> Option<String> {
    let mut done: Vec<(&String, &TicketHistory, Size, DateTime<Utc>)> = hist
        .iter()
        .filter(|(_, h)| matches!(h.kind, Kind::Task | Kind::Chore))
        .filter_map(|(id, h)| Some((id, h, h.size?, h.done?)))
        .collect();
    if done.is_empty() {
        return None;
    }
    done.sort_by_key(|(_, _, _, at)| std::cmp::Reverse(*at));
    let lines: Vec<String> = done
        .into_iter()
        .take(limit)
        .map(|(id, h, size, _)| {
            let mins = (h.split.agent_secs / 60.0).round();
            let runs = if h.coder_runs > 1 { format!(", {} coder runs", h.coder_runs) } else { String::new() };
            format!("- {id} [{size:?}] {}: {mins} min of agent time{runs}", title(id).unwrap_or("(gone)"))
        })
        .collect();
    Some(lines.join("\n"))
}

fn secs_between(a: DateTime<Utc>, b: DateTime<Utc>) -> f64 {
    ((b - a).num_milliseconds() as f64 / 1000.0).max(0.0)
}

#[cfg(test)]
mod tests {
    use chrono::TimeZone;

    use super::*;

    fn tr(ticket: &str, from: Option<Status>, to: Status, minute: i64) -> Transition {
        Transition {
            ticket: ticket.into(),
            kind: Kind::Task,
            size: Some(Size::S),
            from,
            to,
            at: Utc.timestamp_opt(minute * 60, 0).unwrap(),
            actor: "dibber".into(),
            model: None,
            tokens_in: 0,
            tokens_out: 0,
            tokens_cached: 0,
        }
    }

    #[test]
    fn splits_time_into_agent_queue_and_human() {
        use Status::*;
        let log = vec![
            tr("T-001", None, Todo, 0),
            tr("T-001", Some(Todo), InProgress, 10),      // 10m queue
            tr("T-001", Some(InProgress), Review, 40),    // 30m agent
            tr("T-001", Some(Review), InReview, 45),      // 5m queue
            tr("T-001", Some(InReview), MergeReview, 55), // 10m agent
            tr("T-001", Some(MergeReview), Merging, 115), // 60m human
            tr("T-001", Some(Merging), Done, 116),        // 1m human
            tr("T-002", None, Todo, 100),
        ];
        let h = histories(&log, Utc.timestamp_opt(130 * 60, 0).unwrap());
        let t1 = &h["T-001"];
        assert_eq!(t1.split, TimeSplit { agent_secs: 40.0 * 60.0, queue_secs: 15.0 * 60.0, human_secs: 61.0 * 60.0 });
        assert_eq!(t1.done, Some(Utc.timestamp_opt(116 * 60, 0).unwrap()));
        // Still open: its current status counts up to now.
        assert_eq!(h["T-002"].split.queue_secs, 30.0 * 60.0);
        assert_eq!(h["T-002"].done, None);

        let r = sizing_reference(&h, |id| (id == "T-001").then_some("Login form"), 15).unwrap();
        assert_eq!(r, "- T-001 [S] Login form: 40 min of agent time", "open tickets are left out");
        assert!(sizing_reference(&BTreeMap::new(), |_| None, 15).is_none());
    }

    #[test]
    fn a_ticket_that_took_two_coder_runs_says_so() {
        use Status::*;
        let coder =
            |from, to, minute| Transition { actor: "agent:coder".into(), ..tr("T-064", Some(from), to, minute) };
        let log = vec![
            tr("T-064", None, Todo, 0),
            tr("T-064", Some(Todo), InProgress, 1),
            coder(InProgress, NeedsHuman, 12), // out of turns
            tr("T-064", Some(NeedsHuman), Todo, 13),
            tr("T-064", Some(Todo), InProgress, 14),
            coder(InProgress, Review, 20),
            tr("T-064", Some(Review), Done, 30),
        ];
        let h = histories(&log, Utc.timestamp_opt(40 * 60, 0).unwrap());
        assert_eq!(h["T-064"].coder_runs, 2);
        let r = sizing_reference(&h, |_| Some("WordLoop"), 15).unwrap();
        assert!(r.ends_with(", 2 coder runs"), "{r}");
    }
}
