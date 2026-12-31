//! Trust from history: the autonomy dial moves on evidence, never silently.
//!
//! Every time you approve a spec or a merge as it was, the gate has earned a
//! little trust. After `trust_after` approvals in a row (no rejection, no red
//! trunk from an item Dibber approved for you), Dibber *proposes* loosening
//! that gate one step as a card you decide on. A rejection of a sampled item,
//! or a red trunk after an auto-approved merge, tightens it again and says why.
//!
//! While a gate approves for you, one item in `audit_one_in` still comes to
//! you as a spot check, chosen by a hash of its id (the same ticket is always
//! or never sampled, so it is testable). Your verdict on a sample is an
//! ordinary approval or rejection, so it feeds this same history.
//!
//! Human approvals come from `metrics.jsonl` (already recorded); the few
//! things metrics can't show (red trunk, your answer to a proposal) go in
//! `.dibber/trust.jsonl`. All of this file is pure; the orchestrator, the
//! single writer, reads, decides with these functions and writes.

use std::io::Write;
use std::path::{Path, PathBuf};

use anyhow::Result;
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

use crate::autonomy::{Autonomy, Gate};
use crate::config::DIBBER_DIR;
use crate::metrics::Transition;
use crate::ticket::{Size, Status};

/// The two gates that learn from history (acceptance always shows you a walkthrough).
#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum GateKind {
    Spec,
    Merge,
}

impl GateKind {
    /// The key in `[autonomy]`.
    pub fn key(self) -> &'static str {
        match self {
            GateKind::Spec => "spec_review",
            GateKind::Merge => "merge_review",
        }
    }

    /// The gate's name, for showing.
    pub fn label(self) -> &'static str {
        match self {
            GateKind::Spec => "spec approval",
            GateKind::Merge => "merge approval",
        }
    }

    /// How the gate is set now.
    pub fn current(self, a: &Autonomy) -> Gate {
        match self {
            GateKind::Spec => a.spec_review,
            GateKind::Merge => a.merge_review,
        }
    }

    /// Set the gate in `a`.
    pub fn set(self, a: &mut Autonomy, g: Gate) {
        match self {
            GateKind::Spec => a.spec_review = g,
            GateKind::Merge => a.merge_review = g,
        }
    }

    /// The gate a ticket leaves when you decide on it.
    pub fn of_status(s: Status) -> Option<Self> {
        match s {
            Status::SpecReview => Some(GateKind::Spec),
            Status::MergeReview => Some(GateKind::Merge),
            _ => None,
        }
    }
}

/// How a gated decision went.
#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum Outcome {
    /// You approved it.
    Approved,
    /// You sent it back.
    Rejected,
    /// The base branch went red after Dibber approved the merge for you.
    Red,
    /// You accepted a proposal to loosen the gate.
    Raised,
    /// You turned a proposal down.
    Declined,
}

/// One recorded decision at a gate, used to propose loosening or tightening.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct Entry {
    pub gate: GateKind,
    pub ticket: String,
    pub outcome: Outcome,
    pub at: DateTime<Utc>,
    /// The ticket's size. `None` (your answer to a proposal, or an old
    /// entry) counts against every size.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub size: Option<Size>,
}

/// What a trust card asks: loosen `gate` to `to`, and why.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct Proposal {
    pub gate: GateKind,
    pub to: Gate,
    pub evidence: String,
}

// ---------------------------------------------------------------------------
// The history
// ---------------------------------------------------------------------------

/// Where the trust history lives in a repo.
pub fn path(repo: &Path) -> PathBuf {
    repo.join(DIBBER_DIR).join("trust.jsonl")
}

/// Add an entry to the trust history.
pub fn append(repo: &Path, e: &Entry) -> Result<()> {
    let mut f = std::fs::OpenOptions::new().create(true).append(true).open(path(repo))?;
    writeln!(f, "{}", serde_json::to_string(e)?)?;
    Ok(())
}

/// Read the trust history.
pub fn load(repo: &Path) -> Vec<Entry> {
    let Ok(text) = std::fs::read_to_string(path(repo)) else { return vec![] };
    text.lines().filter_map(|l| serde_json::from_str(l).ok()).collect()
}

/// Your verdicts on spec and merge reviews, from the status changes you made.
pub fn verdicts(log: &[Transition]) -> Vec<Entry> {
    log.iter()
        .filter(|t| t.actor == "human")
        .filter_map(|t| {
            let (gate, outcome) = match (t.from?, t.to) {
                (Status::SpecReview, Status::FannedOut) => (GateKind::Spec, Outcome::Approved),
                (Status::SpecReview, Status::Intake) => (GateKind::Spec, Outcome::Rejected),
                (Status::MergeReview, Status::Merging) => (GateKind::Merge, Outcome::Approved),
                (Status::MergeReview, Status::ChangesRequested) => (GateKind::Merge, Outcome::Rejected),
                _ => return None,
            };
            Some(Entry { gate, ticket: t.ticket.clone(), outcome, at: t.at, size: t.size })
        })
        .collect()
}

/// Both sources in time order.
pub fn history(log: &[Transition], stored: Vec<Entry>) -> Vec<Entry> {
    let mut all = verdicts(log);
    all.extend(stored);
    all.sort_by_key(|e| e.at); // stable: equal times keep their source order
    all
}

// ---------------------------------------------------------------------------
// The decisions
// ---------------------------------------------------------------------------

/// Approvals in a row for `gate` at one ticket `size` since anything else
/// last happened to it. Trust earned on small tickets never counts for big ones.
pub fn streak(history: &[Entry], gate: GateKind, size: Size) -> usize {
    history
        .iter()
        .rev()
        .filter(|e| e.gate == gate && e.size.is_none_or(|s| s == size))
        .take_while(|e| e.outcome == Outcome::Approved)
        .count()
}

/// One step looser, if there is one.
pub fn loosen(g: Gate) -> Option<Gate> {
    match g {
        Gate::Always => Some(Gate::Risky),
        Gate::Risky => Some(Gate::Never),
        Gate::Never => None,
    }
}

/// One step tighter, if there is one.
pub fn tighten(g: Gate) -> Option<Gate> {
    match g {
        Gate::Never => Some(Gate::Risky),
        Gate::Risky => Some(Gate::Always),
        Gate::Always => None,
    }
}

/// The loosening to propose, once the gate has earned it at `max_size`, the
/// biggest ticket it may pass without you.
pub fn propose(history: &[Entry], gate: GateKind, a: &Autonomy) -> Option<Proposal> {
    let n = streak(history, gate, a.max_size);
    if a.trust_after == 0 || n < a.trust_after as usize {
        return None;
    }
    let to = loosen(gate.current(a))?;
    let evidence = format!("You approved {n} {}s of size {:?} in a row as they were.", gate.label(), a.max_size);
    Some(Proposal { gate, to, evidence })
}

/// Is this item one of the spot checks? A stable hash of the id, so the same
/// ticket always gives the same answer. 0 = never, 1 = every item.
pub fn sampled(ticket: &str, one_in: u32) -> bool {
    match one_in {
        0 => false,
        n => fnv1a(ticket).is_multiple_of(u64::from(n)),
    }
}

fn fnv1a(s: &str) -> u64 {
    s.bytes().fold(0xcbf2_9ce4_8422_2325, |h, b| (h ^ u64::from(b)).wrapping_mul(0x0100_0000_01b3))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ticket::Kind;

    fn entry(gate: GateKind, outcome: Outcome, secs: i64) -> Entry {
        Entry { gate, ticket: "T-001".into(), outcome, at: DateTime::from_timestamp(secs, 0).unwrap(), size: None }
    }

    fn approvals(n: usize, gate: GateKind) -> Vec<Entry> {
        (0..n as i64).map(|i| entry(gate, Outcome::Approved, i)).collect()
    }

    fn auto(after: u32) -> Autonomy {
        Autonomy { trust_after: after, ..Autonomy::default() }
    }

    #[test]
    fn proposes_only_after_enough_approvals_in_a_row() {
        let a = auto(3);
        assert_eq!(propose(&approvals(2, GateKind::Merge), GateKind::Merge, &a), None);
        let p = propose(&approvals(3, GateKind::Merge), GateKind::Merge, &a).unwrap();
        assert_eq!((p.gate, p.to), (GateKind::Merge, Gate::Risky));
        assert!(p.evidence.contains("3 merge approvals"), "{}", p.evidence);
        // Approvals of the other gate don't count.
        assert_eq!(propose(&approvals(3, GateKind::Spec), GateKind::Merge, &a), None);
    }

    #[test]
    fn a_rejection_or_red_trunk_resets_the_streak() {
        let mut h = approvals(5, GateKind::Merge);
        h.push(entry(GateKind::Merge, Outcome::Rejected, 10));
        assert_eq!(streak(&h, GateKind::Merge, Size::S), 0);
        h.extend((11..13).map(|i| entry(GateKind::Merge, Outcome::Approved, i)));
        assert_eq!(streak(&h, GateKind::Merge, Size::S), 2);
        assert_eq!(propose(&h, GateKind::Merge, &auto(3)), None);
        h.push(entry(GateKind::Merge, Outcome::Red, 20));
        assert_eq!(streak(&h, GateKind::Merge, Size::S), 0);
        // A rejection on the spec gate leaves the merge gate's streak alone.
        let mut m = approvals(4, GateKind::Merge);
        m.push(entry(GateKind::Spec, Outcome::Rejected, 10));
        assert_eq!(streak(&m, GateKind::Merge, Size::S), 4);
    }

    #[test]
    fn streaks_are_per_size() {
        let sized = |size, outcome, secs| Entry { size: Some(size), ..entry(GateKind::Merge, outcome, secs) };
        let mut h: Vec<Entry> = (0..3).map(|i| sized(Size::XS, Outcome::Approved, i)).collect();
        h.extend((3..5).map(|i| sized(Size::M, Outcome::Approved, i)));
        assert_eq!(streak(&h, GateKind::Merge, Size::XS), 3);
        assert_eq!(streak(&h, GateKind::Merge, Size::M), 2);
        // Trust on small tickets doesn't loosen review of the size the cap allows.
        let a = Autonomy { trust_after: 3, max_size: Size::M, ..Autonomy::default() };
        assert_eq!(propose(&h, GateKind::Merge, &a), None);
        h.push(sized(Size::M, Outcome::Approved, 6));
        assert!(propose(&h, GateKind::Merge, &a).unwrap().evidence.contains("size M"));
        // A rejection of an M ticket leaves the XS streak alone.
        h.push(sized(Size::M, Outcome::Rejected, 7));
        assert_eq!((streak(&h, GateKind::Merge, Size::M), streak(&h, GateKind::Merge, Size::XS)), (0, 3));
    }

    #[test]
    fn answering_a_proposal_starts_the_count_again() {
        let a = auto(3);
        let mut h = approvals(3, GateKind::Merge);
        h.push(entry(GateKind::Merge, Outcome::Declined, 10));
        assert_eq!(propose(&h, GateKind::Merge, &a), None, "declined: don't ask again straight away");
        h.extend((11..14).map(|i| entry(GateKind::Merge, Outcome::Approved, i)));
        assert!(propose(&h, GateKind::Merge, &a).is_some(), "asks again after another run of approvals");
    }

    #[test]
    fn steps_and_limits() {
        assert_eq!(
            (loosen(Gate::Always), loosen(Gate::Risky), loosen(Gate::Never)),
            (Some(Gate::Risky), Some(Gate::Never), None)
        );
        assert_eq!(
            (tighten(Gate::Never), tighten(Gate::Risky), tighten(Gate::Always)),
            (Some(Gate::Risky), Some(Gate::Always), None)
        );
        let mut a = auto(1);
        GateKind::Spec.set(&mut a, Gate::Never);
        assert_eq!(propose(&approvals(9, GateKind::Spec), GateKind::Spec, &a), None, "already as loose as it goes");
        assert_eq!(propose(&approvals(9, GateKind::Merge), GateKind::Merge, &auto(0)), None, "0 turns it off");
    }

    #[test]
    fn sampling_is_deterministic_and_close_to_the_rate() {
        assert_eq!(sampled("T-042", 5), sampled("T-042", 5));
        assert!(!sampled("T-001", 0), "0 = never");
        assert!(sampled("T-001", 1), "1 = always");
        let n = (1..=1000).filter(|i| sampled(&format!("T-{i:03}"), 5)).count();
        assert!((150..=250).contains(&n), "{n} of 1000 sampled, want about 200");
        let n = (1..=1000).filter(|i| sampled(&format!("T-{i:03}"), 10)).count();
        assert!((60..=140).contains(&n), "{n} of 1000 sampled, want about 100");
    }

    #[test]
    fn verdicts_come_from_what_you_did_not_what_agents_did() {
        let tr = |ticket: &str, from, to, actor: &str, secs| Transition {
            ticket: ticket.into(),
            kind: Kind::Task,
            size: None,
            from: Some(from),
            to,
            at: DateTime::from_timestamp(secs, 0).unwrap(),
            actor: actor.into(),
            model: None,
            tokens_in: 0,
            tokens_out: 0,
            tokens_cached: 0,
        };
        let log = vec![
            tr("T-001", Status::MergeReview, Status::Merging, "human", 1),
            tr("T-002", Status::MergeReview, Status::Merging, "agent:coder", 2), // auto-approved
            tr("T-003", Status::MergeReview, Status::ChangesRequested, "human", 3),
            tr("R-001", Status::SpecReview, Status::FannedOut, "human", 4),
            tr("T-004", Status::MergeReview, Status::Dismissed, "human", 5), // not a verdict
        ];
        let h = history(&log, vec![entry(GateKind::Merge, Outcome::Red, 6)]);
        let seen: Vec<_> = h.iter().map(|e| (e.gate, e.outcome)).collect();
        assert_eq!(
            seen,
            vec![
                (GateKind::Merge, Outcome::Approved),
                (GateKind::Merge, Outcome::Rejected),
                (GateKind::Spec, Outcome::Approved),
                (GateKind::Merge, Outcome::Red),
            ]
        );
    }
}
