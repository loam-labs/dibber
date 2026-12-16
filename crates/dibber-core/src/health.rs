//! One light per project for the Home view: can you look away, or does it
//! need you? Worst first:
//!
//! 0. **Needs a model** (nothing can run until you pick one) and **Model
//!    server down** (runs wait; Dibber rechecks every minute).
//! 1. **Unbacked**: finished work isn't committed or backed up (setup issues).
//! 2. **Stuck**: an agent gave up and escalated (Needs human).
//! 3. **Waiting on you**: a gate needs you (questions, spec or merge review).
//! 4. **Flowing**: agents are working, or work is queued for them.
//! 5. **Paused**, **Closed** (not open, so its agents aren't running), **Idle**.
//!
//! "Over budget" joins the list once spend caps exist.

use chrono::{DateTime, Utc};

use crate::inbox;
use crate::metrics::Transition;
use crate::ticket::{Kind, Status, Ticket};

/// One light of a project's health: green, amber or red.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Light {
    NoModel,
    ModelDown,
    Unbacked,
    Stuck,
    WaitingOnYou,
    NotIsolated,
    Flowing,
    Paused,
    Closed,
    Idle,
}

impl Light {
    /// A word for the light.
    pub fn label(self) -> &'static str {
        match self {
            Light::NoModel => "needs a model",
            Light::ModelDown => "model server down",
            Light::Unbacked => "not backed up",
            Light::Stuck => "stuck",
            Light::WaitingOnYou => "waiting on you",
            Light::NotIsolated => "not isolated",
            Light::Flowing => "flowing",
            Light::Paused => "paused",
            Light::Closed => "not open",
            Light::Idle => "idle",
        }
    }
}

/// What the light is worked out from.
#[derive(Clone, Copy, Debug, Default)]
pub struct State {
    /// Is the project open (its orchestrator running)?
    pub open: bool,
    pub paused: bool,
    /// Agent runs going right now.
    pub running: usize,
    /// Setup problems that keep work from being committed or backed up.
    pub unbacked: bool,
    /// No model is configured: nothing can run.
    pub no_model: bool,
    /// The model server is unreachable or refuses: runs wait for it.
    pub model_down: bool,
    /// The repo has a dev container, but agent commands run on this machine.
    pub not_isolated: bool,
    /// Local merges wait for edits in your checkout: it waits on you, though
    /// there's nothing to click.
    pub merges_wait: bool,
    /// Items you snoozed until office hours (`snooze.rs`): they still wait,
    /// but don't light the project up until they wake.
    pub snoozed: usize,
}

/// A project's health: its light and why.
#[derive(Clone, Debug, PartialEq)]
pub struct Health {
    pub light: Light,
    /// "2 working · 3 queued · 1 waits on you"
    pub summary: String,
}

/// Tickets an agent will pick up when a worker is free.
fn queued(s: Status) -> bool {
    matches!(
        s,
        Status::Intake
            | Status::Todo
            | Status::Review
            | Status::ChangesRequested
            | Status::InProgress
            | Status::InReview
            | Status::Refining
            | Status::Merging
    )
}

/// Work out a project's light from its board and run state.
pub fn health<'a>(board: impl IntoIterator<Item = &'a Ticket>, state: State) -> Health {
    let board: Vec<&Ticket> =
        board.into_iter().filter(|t| t.meta.kind != Kind::Request || t.meta.status != Status::FannedOut).collect();
    let stuck = board.iter().filter(|t| t.meta.status == Status::NeedsHuman).count();
    let gates =
        board.iter().filter(|t| inbox::waits_on_you(t.meta.status) && t.meta.status != Status::NeedsHuman).count();
    // Snoozed items come off the gates first, then the escalations.
    let snoozed = state.snoozed.min(stuck + gates);
    let (gates, stuck) = (gates.saturating_sub(snoozed), stuck - snoozed.saturating_sub(gates).min(stuck));
    let queue = board.iter().filter(|t| queued(t.meta.status)).count().saturating_sub(state.running);
    let light = if state.no_model {
        Light::NoModel
    } else if state.model_down {
        Light::ModelDown
    } else if state.unbacked {
        Light::Unbacked
    } else if stuck > 0 {
        Light::Stuck
    } else if gates > 0 || state.merges_wait {
        Light::WaitingOnYou
    } else if state.not_isolated && state.open {
        Light::NotIsolated
    } else if !state.open && queue > 0 {
        Light::Closed
    } else if state.paused && queue > 0 {
        Light::Paused
    } else if state.running > 0 || queue > 0 {
        Light::Flowing
    } else {
        Light::Idle
    };
    let mut parts = vec![];
    if state.running > 0 {
        parts.push(format!("{} working", state.running));
    }
    if queue > 0 {
        parts.push(format!("{queue} queued"));
    }
    if stuck + gates > 0 {
        parts.push(format!("{} wait{} on you", stuck + gates, if stuck + gates == 1 { "s" } else { "" }));
    }
    if snoozed > 0 {
        parts.push(format!("{snoozed} snoozed"));
    }
    if state.merges_wait {
        parts.push("merges wait for your checkout".into());
    }
    if parts.is_empty() {
        parts.push("nothing to do".into());
    }
    Health { light, summary: parts.join(" · ") }
}

/// Tokens agents used since `since` (e.g. today): the "spend" until
/// prices per model exist.
pub fn tokens_since(log: &[Transition], since: DateTime<Utc>) -> u64 {
    log.iter().filter(|t| t.at >= since).map(|t| t.tokens_in + t.tokens_out).sum()
}

/// Decisions asked of you since `since` (e.g. today): an agent or Dibber
/// moved a ticket to a status that waits on you. Gates the autonomy dial
/// passed for you don't count, since they never waited.
pub fn asked_since(log: &[Transition], since: DateTime<Utc>) -> usize {
    log.iter().filter(|t| t.at >= since && t.actor != "human" && crate::inbox::waits_on_you(t.to)).count()
}

/// "12.3k", "1.2M"
pub fn short_count(n: u64) -> String {
    match n {
        0..1_000 => n.to_string(),
        1_000..1_000_000 => format!("{:.1}k", n as f64 / 1e3),
        _ => format!("{:.1}M", n as f64 / 1e6),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn t(id: &str, status: Status) -> Ticket {
        Ticket::new(id, id, Kind::Task, status)
    }

    #[test]
    fn the_worst_thing_sets_the_light() {
        let open = State { open: true, ..State::default() };
        let todo = t("T-001", Status::Todo);
        let merge = t("T-002", Status::MergeReview);
        let stuck = t("T-003", Status::NeedsHuman);

        let h = health([&todo], State { running: 0, ..open });
        assert_eq!((h.light, h.summary.as_str()), (Light::Flowing, "1 queued"));
        assert_eq!(health([&todo, &merge], open).light, Light::WaitingOnYou);
        let h = health([&todo, &merge, &stuck], open);
        assert_eq!((h.light, h.summary.as_str()), (Light::Stuck, "1 queued · 2 wait on you"));
        assert_eq!(health([&stuck], State { unbacked: true, ..open }).light, Light::Unbacked);
        let unbacked = State { unbacked: true, ..open };
        assert_eq!(health([&stuck], State { model_down: true, ..unbacked }).light, Light::ModelDown);
        assert_eq!(health([&stuck], State { no_model: true, model_down: true, ..unbacked }).light, Light::NoModel);
        assert_eq!(health([&todo], State::default()).light, Light::Closed, "closed: nothing runs");
        assert_eq!(health([&todo], State { paused: true, ..open }).light, Light::Paused);
        assert_eq!(health([&t("T-009", Status::Done)], open).summary, "nothing to do");
        let here = State { not_isolated: true, ..open };
        assert_eq!(health([&todo], here).light, Light::NotIsolated);
        assert_eq!(health([&merge], here).light, Light::WaitingOnYou, "what needs you comes first");
        let todo_only = State { open: true, running: 1, merges_wait: true, ..Default::default() };
        let h = health([&todo], todo_only);
        assert_eq!(h.light, Light::WaitingOnYou, "a merge waiting for your checkout waits on you");
        assert!(h.summary.ends_with("merges wait for your checkout"), "{}", h.summary);
    }

    #[test]
    fn snoozed_items_still_count_but_stop_lighting_the_project() {
        let open = State { open: true, ..State::default() };
        let merge = t("T-002", Status::MergeReview);
        let stuck = t("T-003", Status::NeedsHuman);
        let h = health([&merge, &stuck], State { snoozed: 1, ..open });
        assert_eq!((h.light, h.summary.as_str()), (Light::Stuck, "1 waits on you · 1 snoozed"));
        let h = health([&merge, &stuck], State { snoozed: 2, ..open });
        assert_eq!((h.light, h.summary.as_str()), (Light::Idle, "2 snoozed"));
        // A stale count never goes below zero.
        assert_eq!(health([&merge], State { snoozed: 5, ..open }).summary, "1 snoozed");
    }

    #[test]
    fn counts_decisions_asked_today() {
        let now = chrono::Utc::now();
        let tr = |to: Status, actor: &str, hours_ago: i64| Transition {
            ticket: "T-001".into(),
            kind: Kind::Task,
            size: None,
            from: Some(Status::InProgress),
            to,
            at: now - chrono::Duration::hours(hours_ago),
            actor: actor.into(),
            model: None,
            tokens_in: 0,
            tokens_out: 0,
            tokens_cached: 0,
        };
        let log = [
            tr(Status::MergeReview, "agent:reviewer", 1),
            tr(Status::NeedsHuman, "dibber", 2),
            tr(Status::Todo, "human", 1),
            tr(Status::Done, "dibber", 1),
            tr(Status::SpecReview, "agent:planner", 30),
        ];
        assert_eq!(asked_since(&log, now - chrono::Duration::hours(24)), 2);
    }

    #[test]
    fn counts_are_short() {
        assert_eq!(
            (short_count(950), short_count(12_345), short_count(1_200_000)),
            ("950".into(), "12.3k".into(), "1.2M".into())
        );
    }
}
