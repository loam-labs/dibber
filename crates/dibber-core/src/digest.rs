//! "Since you were away": what happened in a project while you weren't
//! looking, read from its metrics and tickets. No model, so it's free and
//! instant, and it only reports facts.
//!
//! - **Shipped**: requests and stand-alone tickets that reached done.
//! - **Decided for you**: specs and merges the autonomy dial approved.
//! - **Escalated**: tickets that landed in Needs human (they're in the Inbox).
//! - **New ideas**: proposals ceremonies put in the backlog.
//! - **Assumptions**: what coders decided that the spec didn't settle, so
//!   you can object after the fact instead of being asked up front.
//! - **Forecast slips**: requests that passed their 85% date and aren't done.
//!
//! The orchestrator also keeps a copy of each day's digest in
//! `.dibber/digests/<date>.md` (local, not committed).
//!
//! When you last looked is one timestamp in `~/.dibber/last_seen`, shared by
//! all projects; "Mark as seen" in the Inbox moves it to now.

use std::path::PathBuf;

use chrono::{DateTime, Utc};

use crate::config::{DIBBER_DIR, dibber_home};
use crate::forecast::{Record, human_duration};
use crate::metrics::Transition;
use crate::ticket::{Kind, Status, Ticket, sections};

/// One item in a digest: a ticket and what happened to it.
#[derive(Clone, Debug, PartialEq)]
pub struct Line {
    pub id: String,
    pub title: String,
    /// The summary, or what was decided.
    pub note: String,
}

/// What happened since you last looked, grouped by kind.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Digest {
    pub shipped: Vec<Line>,
    pub decided_for_you: Vec<Line>,
    pub escalated: Vec<Line>,
    pub ideas: Vec<Line>,
    pub assumptions: Vec<Line>,
    pub slips: Vec<Line>,
}

impl Digest {
    /// Nothing to report?
    pub fn is_empty(&self) -> bool {
        self.groups().iter().all(|(_, lines)| lines.is_empty())
    }

    /// Each kind of news with its heading, in the order shown.
    pub fn groups(&self) -> [(&'static str, &Vec<Line>); 6] {
        [
            ("Shipped", &self.shipped),
            ("Decided for you", &self.decided_for_you),
            ("Escalated", &self.escalated),
            ("Forecast slipped", &self.slips),
            ("Assumed by agents", &self.assumptions),
            ("New ideas", &self.ideas),
        ]
    }

    /// The digest as Markdown, for `.dibber/digests/<date>.md`.
    pub fn markdown(&self, project: &str, from: DateTime<Utc>, to: DateTime<Utc>) -> String {
        let mut out = format!(
            "# {project}: {} to {}\n\n{}\n",
            from.format("%Y-%m-%d %H:%M UTC"),
            to.format("%Y-%m-%d %H:%M UTC"),
            if self.is_empty() { "Nothing happened.".to_string() } else { self.headline() }
        );
        for (label, lines) in self.groups() {
            if lines.is_empty() {
                continue;
            }
            out.push_str(&format!("\n## {label}\n\n"));
            for l in lines {
                let note = if l.note.is_empty() { String::new() } else { format!(": {}", l.note) };
                out.push_str(&format!("- {} {}{note}\n", l.id, l.title));
            }
        }
        out
    }

    /// "2 shipped · 3 decided for you · 1 escalated · 4 new ideas"
    pub fn headline(&self) -> String {
        let parts: Vec<String> = [
            (self.shipped.len(), "shipped"),
            (self.decided_for_you.len(), "decided for you"),
            (self.escalated.len(), "escalated"),
            (self.slips.len(), "slipped"),
            (self.assumptions.len(), "assumptions"),
            (self.ideas.len(), "new ideas"),
        ]
        .iter()
        .filter(|(n, _)| *n > 0)
        .map(|(n, what)| format!("{n} {what}"))
        .collect();
        parts.join(" · ")
    }
}

/// What happened after `since` until now, from a project's transitions,
/// board and recorded forecasts.
pub fn since<'a>(
    board: impl IntoIterator<Item = &'a Ticket>,
    transitions: &[Transition],
    records: &[Record],
    since: DateTime<Utc>,
) -> Digest {
    between(board, transitions, records, since, Utc::now())
}

/// What happened in `(from, to]`.
pub fn between<'a>(
    board: impl IntoIterator<Item = &'a Ticket>,
    transitions: &[Transition],
    records: &[Record],
    from: DateTime<Utc>,
    to: DateTime<Utc>,
) -> Digest {
    let board: Vec<&Ticket> = board.into_iter().collect();
    let ticket = |id: &str| board.iter().find(|t| t.id() == id).copied();
    let line = |id: &str, note: String| Line {
        id: id.to_string(),
        title: ticket(id).map(|t| t.meta.title.clone()).unwrap_or_default(),
        note,
    };
    let mut d = Digest::default();
    let mut seen = std::collections::HashSet::new();
    for tr in transitions.iter().filter(|t| t.at > from && t.at <= to) {
        // One line per ticket and kind of news (re-escalations, re-merges).
        if !seen.insert((tr.ticket.clone(), tr.to)) {
            continue;
        }
        let t = ticket(&tr.ticket);
        match tr.to {
            Status::Done => {
                let top_level = t.is_some_and(|t| t.meta.parent.is_none());
                if top_level {
                    let summary = t.and_then(|t| t.section(sections::SUMMARY)).unwrap_or("");
                    let first = summary.lines().find(|l| !l.trim().is_empty()).unwrap_or("").trim();
                    d.shipped.push(line(&tr.ticket, first.to_string()));
                }
            }
            // The dial approved it: the agent's outcome went straight past the gate.
            Status::FannedOut if tr.actor != "human" => {
                d.decided_for_you.push(line(&tr.ticket, "spec approved".into()));
            }
            Status::Merging if tr.actor != "human" && tr.kind != Kind::Chore && tr.from == Some(Status::InReview) => {
                d.decided_for_you.push(line(&tr.ticket, "merge approved".into()));
            }
            Status::NeedsHuman => {
                let why = t.and_then(|t| t.meta.escalation.as_ref()).map(|e| e.decision.clone()).unwrap_or_default();
                d.escalated.push(line(&tr.ticket, why));
            }
            Status::Backlog if tr.from.is_none() && matches!(tr.kind, Kind::Proposal | Kind::Chore) => {
                d.ideas.push(line(&tr.ticket, String::new()));
            }
            Status::Review if tr.from == Some(Status::InProgress) => {
                for a in t.map(latest_assumptions).unwrap_or_default() {
                    d.assumptions.push(line(&tr.ticket, a));
                }
            }
            _ => {}
        }
    }
    // A request whose 85% date passed in this window and still isn't done.
    for r in records {
        let p85 = r.at + chrono::Duration::seconds(r.p85_secs as i64);
        let open = ticket(&r.ticket).is_some_and(|t| !matches!(t.meta.status, Status::Done | Status::Dismissed));
        if open && p85 > from && p85 <= to {
            let note = format!(
                "was due by {} at the latest (forecast {} ago)",
                p85.format("%a %H:%M UTC"),
                human_duration((to - r.at).num_seconds() as f64)
            );
            d.slips.push(line(&r.ticket, note));
        }
    }
    d
}

/// The assumptions in the coder's latest work log round.
fn latest_assumptions(t: &Ticket) -> Vec<String> {
    let log = t.section(sections::WORK_LOG).unwrap_or("");
    let last = log.rsplit("**Round ").next().unwrap_or("");
    let Some((_, list)) = last.split_once("Assumptions:\n") else { return vec![] };
    list.lines().map_while(|l| l.strip_prefix("- ")).map(|a| a.trim().to_string()).filter(|a| !a.is_empty()).collect()
}

/// Where saved digests live in a repo.
pub fn digests_dir(repo: &std::path::Path) -> PathBuf {
    repo.join(DIBBER_DIR).join("digests")
}

fn last_seen_path() -> PathBuf {
    dibber_home().join("last_seen")
}

/// When you last marked things as seen; a day ago the first time.
pub fn last_seen() -> DateTime<Utc> {
    std::fs::read_to_string(last_seen_path())
        .ok()
        .and_then(|s| DateTime::parse_from_rfc3339(s.trim()).ok())
        .map(|d| d.with_timezone(&Utc))
        .unwrap_or_else(|| Utc::now() - chrono::Duration::days(1))
}

/// Record that you have seen everything up to `at`.
pub fn mark_seen(at: DateTime<Utc>) -> anyhow::Result<()> {
    let p = last_seen_path();
    if let Some(dir) = p.parent() {
        std::fs::create_dir_all(dir)?;
    }
    std::fs::write(p, at.to_rfc3339())?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::escalation::Escalation;

    fn tr(ticket: &str, kind: Kind, from: Option<Status>, to: Status, actor: &str, at: DateTime<Utc>) -> Transition {
        Transition {
            ticket: ticket.into(),
            kind,
            size: None,
            from,
            to,
            at,
            actor: actor.into(),
            model: None,
            tokens_in: 0,
            tokens_out: 0,
            tokens_cached: 0,
        }
    }

    #[test]
    fn reports_what_happened_after_you_looked() {
        let now = Utc::now();
        let before = now - chrono::Duration::hours(2);
        let after = now - chrono::Duration::minutes(5);
        let mut req = Ticket::new("R-001", "Greet visitors", Kind::Request, Status::Done);
        req.set_section(sections::SUMMARY, "Visitors are greeted.\nMore.");
        let mut child = Ticket::new("T-001", "Add hello", Kind::Task, Status::Done);
        child.meta.parent = Some("R-001".into());
        let mut stuck = Ticket::new("T-002", "Save", Kind::Task, Status::NeedsHuman);
        stuck.meta.escalation = Some(Escalation::system("x", "Keep the old format?", vec![]));
        let idea = Ticket::new("T-003", "Dark mode", Kind::Proposal, Status::Backlog);
        let old = Ticket::new("T-004", "Old", Kind::Task, Status::Done);
        let board = [&req, &child, &stuck, &idea, &old];
        let log = vec![
            tr("T-004", Kind::Task, Some(Status::Merging), Status::Done, "dibber", before),
            tr("R-001", Kind::Request, Some(Status::Refining), Status::FannedOut, "agent:refiner", after),
            tr("T-001", Kind::Task, Some(Status::InReview), Status::Merging, "agent:reviewer", after),
            tr("T-001", Kind::Task, Some(Status::Merging), Status::Done, "dibber", after),
            tr("R-001", Kind::Request, Some(Status::FannedOut), Status::Done, "dibber", after),
            tr("T-002", Kind::Task, Some(Status::InProgress), Status::NeedsHuman, "agent:coder", after),
            tr("T-002", Kind::Task, Some(Status::InProgress), Status::NeedsHuman, "agent:coder", after),
            tr("T-003", Kind::Proposal, None, Status::Backlog, "agent:dreamer", after),
            tr("T-005", Kind::Task, Some(Status::MergeReview), Status::Merging, "human", after),
        ];
        let d = between(board, &log, &[], now - chrono::Duration::hours(1), now);
        let ids = |v: &[Line]| v.iter().map(|l| l.id.clone()).collect::<Vec<_>>();
        assert_eq!(ids(&d.shipped), vec!["R-001"], "children and old news aren't repeated");
        assert_eq!(d.shipped[0].note, "Visitors are greeted.");
        assert_eq!(ids(&d.decided_for_you), vec!["R-001", "T-001"], "your own clicks aren't 'for you'");
        assert_eq!(
            (ids(&d.escalated), d.escalated[0].note.as_str()),
            (vec!["T-002".to_string()], "Keep the old format?")
        );
        assert_eq!(ids(&d.ideas), vec!["T-003"]);
        assert_eq!(d.headline(), "1 shipped · 2 decided for you · 1 escalated · 1 new ideas");
        assert!(between(board, &log, &[], now, now).is_empty());
    }

    #[test]
    fn reports_assumptions_and_slipped_forecasts() {
        let now = Utc::now();
        let mut t = Ticket::new("T-001", "Save", Kind::Task, Status::Review);
        t.set_section(
            sections::WORK_LOG,
            "**Round 0**\n\nold\n\nAssumptions:\n- old one\n\n**Round 1**\n\nfixed\n\nAssumptions:\n- Drafts expire after 30 days\n",
        );
        let req = Ticket::new("R-002", "Export", Kind::Request, Status::FannedOut);
        let log = vec![tr(
            "T-001",
            Kind::Task,
            Some(Status::InProgress),
            Status::Review,
            "agent:coder",
            now - chrono::Duration::minutes(5),
        )];
        let slipped = Record {
            ticket: "R-002".into(),
            at: now - chrono::Duration::hours(5),
            p50_secs: 3600.0,
            p85_secs: 4.0 * 3600.0,
            low_confidence: false,
        };
        let d = between([&t, &req], &log, std::slice::from_ref(&slipped), now - chrono::Duration::hours(2), now);
        assert_eq!(
            d.assumptions.iter().map(|l| l.note.as_str()).collect::<Vec<_>>(),
            vec!["Drafts expire after 30 days"]
        );
        assert_eq!(d.slips.len(), 1);
        assert!(d.slips[0].note.starts_with("was due by"), "{}", d.slips[0].note);
        let md = d.markdown("shop", now - chrono::Duration::hours(2), now);
        assert!(md.contains("## Forecast slipped\n\n- R-002 Export: was due by"), "{md}");
        assert!(md.contains("## Assumed by agents\n\n- T-001 Save: Drafts expire after 30 days"), "{md}");
        // Before its 85% date it isn't news.
        assert!(
            between([&t, &req], &[], &[slipped], now - chrono::Duration::hours(5), now - chrono::Duration::hours(3))
                .slips
                .is_empty()
        );
    }
}
