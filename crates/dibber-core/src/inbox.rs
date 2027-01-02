//! Everything waiting on you, most urgent first: one list across projects.
//!
//! Urgency is cost of delay, worked out without a model:
//! 1. how much work it holds up, in expected agent hours
//!    (`forecast::Estimates`): the ticket's own work (or, for a spec, the
//!    tickets it would create) plus every open ticket that depends on it,
//!    directly or not
//! 2. then how many tickets that is
//! 3. then its priority score (`priority.rs`)
//! 4. then how long it has waited (oldest first)

use std::cmp::Ordering;
use std::time::{Duration, Instant};

use chrono::{DateTime, Utc};

use crate::config::PriorityConfig;
use crate::escalation::{Answer, Question};
use crate::forecast::Estimates;
use crate::priority;
use crate::ticket::{Lead, LeadKind, LeadStatus, Status, Ticket, sections};
use crate::workflow::{self, HumanAction, ReviewVerdict};

/// Statuses where the ball is in your court.
pub fn waits_on_you(s: Status) -> bool {
    matches!(s, Status::AwaitingUser | Status::SpecReview | Status::MergeReview | Status::NeedsHuman)
}

/// Does `t` wait on you? Also a project's setup proposal (`onboarding.rs`):
/// it sits in the backlog like other proposals, but until you decide, agents
/// work without checks or a way to run the app. And a finished request once
/// its walkthrough card is ready (before that, the tester has it).
pub fn needs_you(t: &Ticket) -> bool {
    waits_on_you(t.meta.status)
        || (t.meta.status == Status::Backlog && (t.meta.setup.is_some() || t.meta.trust.is_some()))
        || (t.meta.status == Status::Acceptance && t.meta.walkthrough.is_some())
}

/// One thing waiting on you, with what you can decide right there.
#[derive(Clone, Debug, PartialEq)]
pub struct Item {
    pub id: String,
    pub title: String,
    pub status: Status,
    /// The one thing you're asked, e.g. "Approve the merge".
    pub ask: String,
    /// One line of context: the question, the recommendation, why it waits.
    pub detail: String,
    /// For a merge: what to know before you approve it, most important first.
    pub brief: Vec<BriefLine>,
    /// Other tickets that can't go on until you act.
    pub blocks: usize,
    /// Expected agent time of the work waiting on this decision: its own
    /// (or its spec's tickets) plus everything that depends on it.
    pub held_secs: f64,
    pub score: f32,
    /// The refiner's questions, so none is answered without being seen.
    pub questions: Vec<Question>,
    /// It asks you to pick a look, which nobody can do from the names alone.
    pub pictures: bool,
    /// When it started waiting (its last change).
    pub since: DateTime<Utc>,
    /// Decisions you can make right in the Inbox, one key each.
    pub actions: Vec<QuickAction>,
    /// Decisions that need words: `RejectSpec` / `RequestChanges` with
    /// your note as the comment.
    pub send_back: Option<SendBack>,
}

/// One thing to know before you approve a merge.
#[derive(Clone, Debug, PartialEq)]
pub struct BriefLine {
    pub label: &'static str,
    pub text: String,
}

/// At most this many concerns, faults or assumptions each: the ticket has them all.
const BRIEF_MAX: usize = 4;

/// What a merge gives you, and what the agents know about it that you would
/// want to: the reviewer's concerns, faults left for later, and the product
/// decisions nobody asked you about.
pub fn brief(t: &Ticket) -> Vec<BriefLine> {
    if t.meta.status != Status::MergeReview {
        return vec![];
    }
    let mut out = vec![];
    let mut add = |label, texts: Vec<String>| {
        let more = texts.len().saturating_sub(BRIEF_MAX);
        out.extend(texts.into_iter().take(BRIEF_MAX).map(|text| BriefLine { label, text }));
        if more > 0 {
            out.push(BriefLine { label, text: format!("{more} more on the ticket.") });
        }
    };
    let summary = t.section(sections::SUMMARY).unwrap_or("").split("\n\n").next().unwrap_or("").trim();
    if !summary.is_empty() {
        add("What you get", vec![short(summary)]);
    }
    let open = || t.meta.follow_ups.iter().filter(|l| l.status == LeadStatus::Open);
    let told = |l: &Lead| short(&format!("{}. {}", l.title.trim().trim_end_matches('.'), l.note.trim()));
    add("Look at this", open().filter(|l| l.risk).map(told).collect());
    add("Known fault", open().filter(|l| !l.risk && l.kind == LeadKind::Bug).map(told).collect());
    // The ones that are costly to undo come first. You have seen the ones you decided on.
    let section = t.section(sections::ASSUMPTIONS).unwrap_or("");
    let ending = |end: &str| -> Vec<String> {
        let texts = section.lines().filter_map(|l| l.strip_prefix("- **")?.split_once("** ")?.1.strip_suffix(end));
        texts.map(short).collect()
    };
    add("Assumed", [ending(" One-way, waiting for your review."), ending(" Noted.")].concat());
    out
}

/// One paragraph, cut at a word when it is too long for a card.
fn short(text: &str) -> String {
    const MAX: usize = 320;
    let text = text.split_whitespace().collect::<Vec<_>>().join(" ");
    if text.chars().count() <= MAX {
        return text;
    }
    let cut: String = text.chars().take(MAX).collect();
    format!("{}…", cut.rsplit_once(' ').map_or(cut.as_str(), |(head, _)| head).trim_end_matches([',', '.', ';', ':']))
}

/// One decision made from the Inbox with a key press.
#[derive(Clone, Debug, PartialEq)]
pub struct QuickAction {
    /// '1'-'4' for escalation options, 'a' to approve / accept.
    pub key: char,
    pub label: String,
    /// The tradeoff or other detail, if any.
    pub hint: String,
    pub action: HumanAction,
    /// Does your note go with it?
    pub takes_note: bool,
}

/// How long a decision has to reach the ticket before the Inbox asks again.
pub const DECISION_LANDS: Duration = Duration::from_secs(5);

/// A decision on its way to its ticket. The Inbox hides what was decided, not
/// the ticket: when it waits on you again for something else, it shows.
#[derive(Clone, Copy, Debug)]
pub struct Sent {
    at: Instant,
    since: DateTime<Utc>,
}

impl Sent {
    /// You just decided the item that waits since `since`.
    pub fn now(since: DateTime<Utc>) -> Self {
        Self { at: Instant::now(), since }
    }

    /// Has it had its time to land?
    pub fn expired(&self) -> bool {
        self.at.elapsed() >= DECISION_LANDS
    }

    /// Is `item` still the one you decided?
    pub fn hides(&self, item: &Item) -> bool {
        !self.expired() && item.since == self.since
    }
}

/// Where a "send back" goes, by the kind of item.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SendBack {
    Spec,
    Merge,
    /// Acceptance: your note becomes a follow-up request.
    Walkthrough,
}

impl SendBack {
    /// The button text for sending back.
    pub fn label(self) -> &'static str {
        match self {
            SendBack::Spec => "Send the spec back",
            SendBack::Merge => "Request changes",
            SendBack::Walkthrough => "Reply with what didn't work",
        }
    }

    /// The `HumanAction` that sending back with `comment` means.
    pub fn action(self, comment: String) -> HumanAction {
        match self {
            SendBack::Spec => HumanAction::RejectSpec { comment },
            SendBack::Merge => HumanAction::RequestChanges { comment },
            SendBack::Walkthrough => HumanAction::Reply { text: comment },
        }
    }
}

/// What you can decide about `t` without opening it.
pub fn quick_actions(t: &Ticket) -> (Vec<QuickAction>, Option<SendBack>) {
    let qa = |key, label: &str, hint: &str, action, takes_note| QuickAction {
        key,
        label: label.to_string(),
        hint: hint.to_string(),
        action,
        takes_note,
    };
    match t.meta.status {
        Status::NeedsHuman => {
            let opts = t.meta.escalation.as_ref().map(|e| e.options.as_slice()).unwrap_or_default();
            let actions = opts
                .iter()
                .take(4)
                .enumerate()
                .map(|(i, c)| {
                    let key = char::from(b'1' + i as u8);
                    let label = if i == 0 { format!("Recommended: {}", c.label) } else { c.label.clone() };
                    let action = HumanAction::ResolveEscalation { choice: Some(i), note: String::new() };
                    qa(key, &label, &c.tradeoff, action, true)
                })
                .collect();
            (actions, None)
        }
        Status::Backlog if t.meta.trust.is_some() => (
            vec![qa(
                'a',
                "Loosen this gate",
                "Saves the new setting to project.toml. Dismiss the card to keep it as it is",
                HumanAction::Promote,
                false,
            )],
            None,
        ),
        Status::Backlog if t.meta.setup.is_some() => (
            vec![qa('a', "Apply this setup", "Saves these settings to project.toml", HumanAction::Promote, false)],
            None,
        ),
        Status::SpecReview => (
            vec![qa('a', "Approve the spec", "", HumanAction::ApproveSpec { note: String::new() }, true)],
            Some(SendBack::Spec),
        ),
        Status::MergeReview => {
            (vec![qa('a', "Approve the merge", "", HumanAction::ApproveMerge, true)], Some(SendBack::Merge))
        }
        Status::Acceptance if t.meta.walkthrough.is_some() => (
            vec![qa('a', "Accept the request", "Marks the request done", HumanAction::Accept, false)],
            Some(SendBack::Walkthrough),
        ),
        // Only when every question has a recommended option to take.
        Status::AwaitingUser
            if !t.meta.questions.is_empty() && t.meta.questions.iter().all(|q| !q.options.is_empty()) =>
        {
            let answers = t.meta.questions.iter().map(|_| Answer { choice: Some(0), note: String::new() }).collect();
            let picks = t.meta.questions.iter().map(|q| q.options[0].clone()).collect::<Vec<_>>().join("; ");
            let action = HumanAction::AnswerQuestions { answers, note: String::new() };
            (vec![qa('a', "Take the recommended answers", &picks, action, false)], None)
        }
        _ => (vec![], None),
    }
}

impl QuickAction {
    /// The action with your note added, where it takes one.
    pub fn with_note(&self, note: &str) -> HumanAction {
        match (&self.action, self.takes_note) {
            (HumanAction::ResolveEscalation { choice, .. }, true) => {
                HumanAction::ResolveEscalation { choice: *choice, note: note.trim().to_string() }
            }
            (HumanAction::ApproveSpec { .. }, true) => HumanAction::ApproveSpec { note: note.trim().to_string() },
            (HumanAction::ApproveMerge, true) => approve_merge(note),
            (a, _) => a.clone(),
        }
    }
}

/// Approve a merge. A note goes on the ticket's review log.
pub fn approve_merge(note: &str) -> HumanAction {
    match note.trim() {
        "" => HumanAction::ApproveMerge,
        note => HumanAction::FinishReview { verdict: ReviewVerdict::Approve, comments: vec![], note: note.to_string() },
    }
}

/// The board's items that wait on you, most urgent first.
pub fn items<'a>(board: impl IntoIterator<Item = &'a Ticket>, cfg: &PriorityConfig, est: &Estimates) -> Vec<Item> {
    let board: Vec<&Ticket> = board.into_iter().collect();
    let mut out: Vec<Item> = board
        .iter()
        .filter(|t| needs_you(t))
        .map(|t| {
            let dependents = dependents(&board, t.id());
            let (ask, detail, held) = ask(t);
            let (actions, send_back) = quick_actions(t);
            let own = match t.meta.status {
                Status::SpecReview => {
                    workflow::parse_proposal(t).map_or(0.0, |d| d.iter().map(|d| est.agent_secs(Some(d.size))).sum())
                }
                _ => est.agent_secs(t.meta.size),
            };
            Item {
                id: t.id().to_string(),
                title: t.meta.title.clone(),
                status: t.meta.status,
                ask,
                detail,
                brief: brief(t),
                blocks: dependents.len() + held,
                held_secs: own + dependents.iter().map(|d| est.agent_secs(d.meta.size)).sum::<f64>(),
                score: priority::score(t, cfg).score,
                questions: t.meta.questions.clone(),
                pictures: t.meta.assets.as_ref().is_some_and(|s| s.choosing().is_some()),
                since: t.meta.updated,
                actions,
                send_back,
            }
        })
        .collect();
    out.sort_by(order);
    out
}

/// Open tickets that wait for `id`, directly or through another ticket.
fn dependents<'a>(board: &[&'a Ticket], id: &str) -> Vec<&'a Ticket> {
    let open: Vec<&Ticket> =
        board.iter().copied().filter(|o| !matches!(o.meta.status, Status::Done | Status::Dismissed)).collect();
    let mut found: Vec<&Ticket> = vec![];
    let mut frontier = vec![id.to_string()];
    while let Some(cur) = frontier.pop() {
        for o in &open {
            if o.meta.depends_on.contains(&cur) && o.id() != id && !found.iter().any(|f| f.id() == o.id()) {
                found.push(o);
                frontier.push(o.id().to_string());
            }
        }
    }
    found
}

/// Most urgent first (works across projects too). Held work is compared in
/// whole quarter hours, so tiny differences don't override the rest.
pub fn order(a: &Item, b: &Item) -> Ordering {
    let quarters = |i: &Item| (i.held_secs / 900.0).round() as i64;
    quarters(b)
        .cmp(&quarters(a))
        .then(b.blocks.cmp(&a.blocks))
        .then(b.score.partial_cmp(&a.score).unwrap_or(Ordering::Equal))
        .then(a.since.cmp(&b.since))
        .then(a.id.cmp(&b.id))
}

/// (what you're asked, one line of context, tickets it would release).
fn ask(t: &Ticket) -> (String, String, usize) {
    match t.meta.status {
        Status::Backlog if t.meta.trust.is_some() => {
            let p = t.meta.trust.as_ref().expect("checked");
            (format!("Loosen {} to \"{}\"?", p.gate.key(), p.to.as_str()), p.evidence.clone(), 0)
        }
        Status::Backlog if t.meta.setup.is_some() => {
            let s = t.meta.setup.as_ref().expect("checked");
            let mut parts = vec![format!("{} check{}", s.checks.len(), if s.checks.len() == 1 { "" } else { "s" })];
            if s.preview.is_some() {
                parts.push("how to run the app".into());
            }
            if !s.services.is_empty() {
                parts.push("services".into());
            }
            if !s.agents_md.is_empty() {
                parts.push("an AGENTS.md".into());
            }
            if !s.devcontainer.is_empty() {
                parts.push("a dev container".into());
            }
            ("Approve this project's setup".into(), format!("Proposes {}", parts.join(", ")), 0)
        }
        Status::AwaitingUser => {
            let n = t.meta.questions.len();
            let first = t.meta.questions.first().map(|q| q.question.clone()).unwrap_or_default();
            (format!("Answer {n} question{} from the refiner", if n == 1 { "" } else { "s" }), first, 0)
        }
        Status::SpecReview => {
            let n = workflow::parse_proposal(t).map_or(0, |d| d.len());
            let story = first_line(t.section(sections::USER_STORY).unwrap_or(""));
            (
                format!("Approve the spec for {n} ticket{}", if n == 1 { "" } else { "s" }),
                waiting_reason(t, sections::CONVERSATION).unwrap_or(story),
                n,
            )
        }
        Status::MergeReview => {
            let summary = first_line(t.section(sections::SUMMARY).unwrap_or(""));
            let detail = conflict_line(t).or_else(|| waiting_reason(t, sections::REVIEW_LOG)).unwrap_or(summary);
            ("Approve the merge".into(), detail, 0)
        }
        Status::Acceptance => {
            let detail = match t.meta.walkthrough.as_ref() {
                Some(d) if d.error.is_some() => {
                    format!("The walkthrough couldn't run: {}", first_line(d.error.as_deref().unwrap_or("")))
                }
                Some(d) => format!("Walkthrough: {} of {} scenarios passed", d.passed, d.total),
                None => String::new(),
            };
            ("Did this request work?".into(), waiting_reason(t, sections::WALKTHROUGH).unwrap_or(detail), 0)
        }
        Status::NeedsHuman => match &t.meta.escalation {
            Some(e) => {
                let rec = e.options.first().map(|c| format!("Recommended: {}", c.label)).unwrap_or_default();
                (format!("Decide: {}", e.decision.trim()), rec, 0)
            }
            None => ("Decide how this ticket goes on".into(), String::new(), 0),
        },
        _ => (String::new(), String::new(), 0),
    }
}

/// Approved but no longer mergeable: what approving does then.
pub fn conflict_line(t: &Ticket) -> Option<String> {
    let files = match t.meta.conflicts.as_slice() {
        [] => return None,
        [one] => one.clone(),
        [first, rest @ ..] => {
            format!("{first} and {} other file{}", rest.len(), if rest.len() == 1 { "" } else { "s" })
        }
    };
    Some(format!("Conflicts with newer work in {files}. If you approve, the coder resolves that first."))
}

/// The latest "Waiting for you because ..." note (see `workflow::note_waiting`).
fn waiting_reason(t: &Ticket, section: &str) -> Option<String> {
    let body = t.section(section)?;
    let line = body.lines().rev().find(|l| l.starts_with("**Waiting for you because**"))?;
    Some(line.replace("**Waiting for you because**", "Waits because").trim().to_string())
}

fn first_line(s: &str) -> String {
    s.lines().find(|l| !l.trim().is_empty()).unwrap_or("").trim().to_string()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::escalation::{Choice, Escalation};
    use crate::ticket::Kind;
    use crate::workflow::FollowUp;

    fn t(id: &str, status: Status) -> Ticket {
        Ticket::new(id, id, Kind::Task, status)
    }

    #[test]
    fn blockers_first_then_priority_then_oldest() {
        let cfg = PriorityConfig::default();
        let est = Estimates::guesses(&crate::config::ForecastConfig::default());
        let mut merge = t("T-001", Status::MergeReview);
        merge.set_section(sections::REVIEW_LOG, "**Waiting for you because** it's size M.");
        let mut stuck = t("T-002", Status::NeedsHuman);
        stuck.meta.escalation = Some(Escalation::system(
            "x",
            "Keep the old format?",
            vec![Choice::new("Keep", "", None), Choice::new("Drop", "", None)],
        ));
        let mut waiting_on_stuck = t("T-003", Status::Todo);
        waiting_on_stuck.meta.depends_on = vec!["T-002".into()];
        let mut older = t("T-004", Status::MergeReview);
        older.meta.updated = merge.meta.updated - chrono::Duration::hours(1);
        let busy = t("T-005", Status::InProgress);

        let items = items([&merge, &stuck, &waiting_on_stuck, &older, &busy], &cfg, &est);
        let ids: Vec<&str> = items.iter().map(|i| i.id.as_str()).collect();
        assert_eq!(ids, vec!["T-002", "T-004", "T-001"]);
        assert_eq!(items[0].blocks, 1);
        assert_eq!(items[0].held_secs, 2.0 * 3600.0, "its own M work and its dependent's M work");
        assert_eq!(items[0].ask, "Decide: Keep the old format?");
        assert_eq!(items[0].detail, "Recommended: Keep");
        assert_eq!(items[2].detail, "Waits because it's size M.");
    }

    /// A wrong total was waved through because the card said only that the
    /// forecast was uncertain. The assumption behind it stood on the ticket.
    #[test]
    fn a_merge_card_says_what_the_agents_know() {
        let mut ticket = t("T-003", Status::MergeReview);
        ticket.set_section(sections::SUMMARY, "You see your spending\nby category.\n\nOpened pull request: x");
        ticket.set_section(
            sections::ASSUMPTIONS,
            "- **A1** Refunds are left out of last month. Noted.\n- **A2** Old rows stay. Confirmed.\n\
             - **A3** Money is stored in cents. One-way, waiting for your review.",
        );
        let lead = |kind, title: &str, risk| FollowUp {
            kind,
            title: title.into(),
            file: None,
            line: None,
            note: "Shows $0.".into(),
            risk,
        };
        let leads = vec![
            lead(LeadKind::Improvement, "Share a helper", false),
            lead(LeadKind::Bug, "An empty month.", false),
            lead(LeadKind::Bug, "Totals can be wrong", true),
        ];
        workflow::add_leads(&mut ticket, leads, "reviewer");
        let lines: Vec<String> = brief(&ticket).iter().map(|l| format!("{}: {}", l.label, l.text)).collect();
        assert_eq!(
            lines,
            [
                "What you get: You see your spending by category.",
                "Look at this: Totals can be wrong. Shows $0.",
                "Known fault: An empty month. Shows $0.",
                "Assumed: Money is stored in cents.",
                "Assumed: Refunds are left out of last month.",
            ]
        );
        // Long lists and long texts are cut: the ticket has the rest.
        let many: Vec<String> = (1..=7).map(|i| format!("- **A{i}** {}. Noted.", "word ".repeat(100).trim())).collect();
        ticket.set_section(sections::ASSUMPTIONS, many.join("\n"));
        let assumed: Vec<BriefLine> = brief(&ticket).into_iter().filter(|l| l.label == "Assumed").collect();
        assert_eq!((assumed.len(), assumed[4].text.as_str()), (5, "3 more on the ticket."));
        assert!(assumed[0].text.ends_with("word…") && assumed[0].text.len() < 330, "{}", assumed[0].text);
        ticket.meta.status = Status::Review;
        assert!(brief(&ticket).is_empty());
    }

    #[test]
    fn a_ticket_that_asks_again_shows_before_the_old_decision_expires() {
        let (cfg, est) = (PriorityConfig::default(), Estimates::guesses(&crate::config::ForecastConfig::default()));
        let mut ticket = t("T-001", Status::NeedsHuman);
        let decided = items([&ticket], &cfg, &est).remove(0);
        let sent = Sent::now(decided.since);
        assert!(sent.hides(&decided), "just decided");
        ticket.meta.status = Status::MergeReview;
        ticket.meta.updated += chrono::Duration::seconds(3);
        assert!(!sent.hides(&items([&ticket], &cfg, &est)[0]), "it asks something new");
    }

    #[test]
    fn a_conflict_is_said_before_you_approve() {
        let (cfg, est) = (PriorityConfig::default(), Estimates::guesses(&crate::config::ForecastConfig::default()));
        let mut ticket = t("T-001", Status::MergeReview);
        ticket.set_section(sections::REVIEW_LOG, "**Waiting for you because** it's size M.");
        ticket.meta.conflicts = vec!["a.rs".into(), "b.rs".into()];
        let detail = items([&ticket], &cfg, &est).remove(0).detail;
        assert_eq!(
            detail,
            "Conflicts with newer work in a.rs and 1 other file. If you approve, the coder resolves that first."
        );
    }

    #[test]
    fn a_note_goes_with_an_approval() {
        let (spec, _) = quick_actions(&t("R-001", Status::SpecReview));
        assert_eq!(spec[0].with_note(" one page "), HumanAction::ApproveSpec { note: "one page".into() });
        let (merge, _) = quick_actions(&t("T-001", Status::MergeReview));
        assert_eq!(merge[0].with_note("  "), HumanAction::ApproveMerge);
        assert!(matches!(merge[0].with_note("nice"), HumanAction::FinishReview { note, .. } if note == "nice"));
    }

    #[test]
    fn more_work_held_up_comes_first() {
        let cfg = PriorityConfig::default();
        let est = Estimates::guesses(&crate::config::ForecastConfig::default()); // XS 10m, L 150m
        let mut small = t("T-001", Status::NeedsHuman);
        small.meta.size = Some(crate::ticket::Size::XS);
        let mut chain_a = t("T-002", Status::Todo);
        chain_a.meta.depends_on = vec!["T-001".into()];
        chain_a.meta.size = Some(crate::ticket::Size::XS);
        let mut chain_b = t("T-003", Status::Todo);
        chain_b.meta.depends_on = vec!["T-002".into()];
        chain_b.meta.size = Some(crate::ticket::Size::XS);
        let mut big = t("T-004", Status::MergeReview);
        big.meta.size = Some(crate::ticket::Size::L);

        let items = items([&small, &chain_a, &chain_b, &big], &cfg, &est);
        assert_eq!(items[0].id, "T-004", "150m of finished work waiting beats 3 XS tickets (30m)");
        assert_eq!((items[1].blocks, items[1].held_secs), (2, 30.0 * 60.0), "dependents count through chains");
    }

    #[test]
    fn decisions_you_can_make_without_opening_the_ticket() {
        let mut stuck = t("T-001", Status::NeedsHuman);
        stuck.meta.escalation = Some(Escalation::system(
            "x",
            "Keep the old format?",
            vec![Choice::new("Keep", "less work", None), Choice::new("Drop", "", None)],
        ));
        let (actions, send_back) = quick_actions(&stuck);
        assert_eq!(
            actions.iter().map(|a| (a.key, a.label.as_str())).collect::<Vec<_>>(),
            vec![('1', "Recommended: Keep"), ('2', "Drop")]
        );
        assert_eq!(
            actions[0].with_note(" users asked "),
            HumanAction::ResolveEscalation { choice: Some(0), note: "users asked".into() }
        );
        assert!(send_back.is_none());

        let (actions, send_back) = quick_actions(&t("T-002", Status::MergeReview));
        assert_eq!((actions[0].key, &actions[0].action), ('a', &HumanAction::ApproveMerge));
        assert_eq!(send_back.unwrap().action("no".into()), HumanAction::RequestChanges { comment: "no".into() });

        let mut asks = t("R-001", Status::AwaitingUser);
        asks.meta.questions = vec![crate::escalation::Question {
            question: "Which?".into(),
            why: String::new(),
            options: vec!["A".into(), "B".into()],
        }];
        let (actions, _) = quick_actions(&asks);
        assert_eq!((actions[0].label.as_str(), actions[0].hint.as_str()), ("Take the recommended answers", "A"));
        asks.meta.questions.push(crate::escalation::Question::new("Anything else?"));
        assert!(quick_actions(&asks).0.is_empty(), "an open question needs you to open the ticket");
    }
}
