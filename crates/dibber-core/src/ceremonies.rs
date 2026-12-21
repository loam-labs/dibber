//! Ceremonies: background agents that only produce tickets.
//!
//! A ceremony is a named, schedulable agent run: the dreamer (backlog
//! grooming) is built in, and the product manager can add their own ("every
//! Friday, look for flaky tests"). Each one is:
//!
//! - a definition in `.dibber/ceremonies.toml`: on/off, trigger, limits;
//! - instructions in `.dibber/roles/<name>.md` (same layering as every role
//!   prompt, so the built-in dreamer can be overridden per project);
//! - read-only repo tools plus one terminal tool, `propose_tickets`. The
//!   proposals land in the Backlog for the human to promote or dismiss, so a
//!   ceremony can never change code or the process by itself.
//!
//! Ceremonies always come after ticket work: the orchestrator only starts one
//! in a worker slot that no ticket wanted. "Run now" starts one immediately.
//! When each last ran lives in `.dibber/ceremonies-state.json` (local, not
//! committed).

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use chrono::{DateTime, Datelike, Duration, Local, NaiveTime, Utc, Weekday};
use serde::{Deserialize, Serialize};

use crate::board::Board;
use crate::config::DIBBER_DIR;
use crate::ticket::{Kind, LeadStatus, Priority, Status, Ticket, sections};
use crate::workflow::ProposalDraft;

/// Built-in ceremonies: always listed, can be turned off but not deleted.
pub const BUILTINS: &[&str] = &["dreamer", "retro", "skillsmith", "docs_gardener"];

/// Names a custom ceremony can't take (they're role prompts already).
const RESERVED: &[&str] = &["refiner", "coder", "reviewer", "retro", "docs_gardener", "ceremony", "skillsmith"];

/// When a ceremony runs by itself.
#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq, Default)]
#[serde(rename_all = "snake_case")]
pub enum Trigger {
    /// Only when the human clicks "Run now".
    #[default]
    Manual,
    /// When there's no ticket work to do (again after new work got done, or a day later).
    Idle,
    /// After `n` tickets reached done since the last run.
    EveryNDone,
    /// Every `hours`.
    Interval,
    /// Every day at `at` (local time).
    Daily,
    /// Every week on `day` at `at` (local time).
    Weekly,
}

impl Trigger {
    pub const ALL: [Trigger; 6] =
        [Trigger::Manual, Trigger::Idle, Trigger::EveryNDone, Trigger::Interval, Trigger::Daily, Trigger::Weekly];

    /// A short label for showing the trigger.
    pub fn label(self) -> &'static str {
        match self {
            Trigger::Manual => "Manual",
            Trigger::Idle => "When idle",
            Trigger::EveryNDone => "After N done",
            Trigger::Interval => "Every N hours",
            Trigger::Daily => "Daily",
            Trigger::Weekly => "Weekly",
        }
    }

    /// What the schedule text box means for this trigger (empty = not used).
    pub fn schedule_hint(self) -> &'static str {
        match self {
            Trigger::Manual | Trigger::Idle => "",
            Trigger::EveryNDone => "tickets, e.g. 5",
            Trigger::Interval => "hours, e.g. 24",
            Trigger::Daily => "time, e.g. 09:00",
            Trigger::Weekly => "day and time, e.g. fri 16:00",
        }
    }
}

/// A ceremony's definition: its trigger, schedule and limits.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
#[serde(default)]
pub struct Ceremony {
    pub enabled: bool,
    /// One line for the UI: what this ceremony looks for.
    pub description: String,
    pub trigger: Trigger,
    /// `every_n_done`: tickets done since the last run.
    pub n: u32,
    /// `interval`: hours between runs.
    pub hours: f64,
    /// `daily` / `weekly`: local time, "HH:MM".
    pub at: String,
    /// `weekly`: "mon" ... "sun".
    pub day: String,
    /// Scheduled runs skip while this many proposals wait in the backlog.
    pub max_open_backlog: usize,
    /// At most this many proposals per run.
    pub max_per_run: usize,
    /// Model tier; empty = the dreamer role's tier from project.toml.
    pub tier: String,
    /// Also give it `run_command` (e.g. to run tests or a dependency audit).
    /// Off by default: commands run in your main checkout.
    pub allow_commands: bool,
}

impl Default for Ceremony {
    fn default() -> Self {
        Self {
            enabled: false,
            description: String::new(),
            trigger: Trigger::Manual,
            n: 5,
            hours: 24.0,
            at: "09:00".into(),
            day: "mon".into(),
            max_open_backlog: 10,
            max_per_run: 3,
            tier: String::new(),
            allow_commands: false,
        }
    }
}

fn builtin(name: &str) -> Option<Ceremony> {
    match name {
        "dreamer" => Some(Ceremony {
            description:
                "Grooms the backlog: gaps, likely bugs, easy wins, missing tests, UX rough edges, and code that can go."
                    .into(),
            trigger: Trigger::Idle,
            ..Ceremony::default()
        }),
        "retro" => Some(Ceremony {
            description: "Looks back at how the work went and proposes process changes. It reads review \
                          bounces, escalations, slow or mis-sized tickets, code churn and harness components \
                          that don't pay off."
                .into(),
            trigger: Trigger::EveryNDone,
            n: 10,
            ..Ceremony::default()
        }),
        "skillsmith" => Some(Ceremony {
            description: "Keeps this project's skills earning their place: retires unused or unhelpful ones, and \
                          proposes a new one only when several runs needed the same know-how."
                .into(),
            trigger: Trigger::EveryNDone,
            n: 10,
            max_per_run: 5,
            ..Ceremony::default()
        }),
        "docs_gardener" => Some(Ceremony {
            description: "Keeps the docs true to the code: README and docs updates after merges, and an ADR for \
                          every decision you made, so nobody has to ask it again."
                .into(),
            trigger: Trigger::EveryNDone,
            n: 5,
            ..Ceremony::default()
        }),
        _ => None,
    }
}

/// Is `name` one of the built-in ceremonies?
pub fn is_builtin(name: &str) -> bool {
    BUILTINS.contains(&name)
}

/// A custom ceremony name: lowercase letters, digits, `-` and `_`.
pub fn check_name(name: &str) -> Result<()> {
    let ok_chars = name.chars().all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-' || c == '_');
    if name.is_empty() || name.len() > 40 || !ok_chars || name.starts_with(['-', '_']) {
        bail!("use 1-40 lowercase letters, digits, '-' or '_' for the name, e.g. flaky-tests");
    }
    if RESERVED.contains(&name) {
        bail!("'{name}' is already a role name; pick another");
    }
    Ok(())
}

impl Ceremony {
    /// The trigger's settings as one line, for the edit form.
    pub fn schedule_text(&self) -> String {
        match self.trigger {
            Trigger::Manual | Trigger::Idle => String::new(),
            Trigger::EveryNDone => self.n.to_string(),
            Trigger::Interval => self.hours.to_string(),
            Trigger::Daily => self.at.clone(),
            Trigger::Weekly => format!("{} {}", self.day, self.at),
        }
    }

    /// Set the trigger from the edit form's text (see `Trigger::schedule_hint`).
    pub fn set_schedule(&mut self, trigger: Trigger, text: &str) -> Result<()> {
        let text = text.trim();
        match trigger {
            Trigger::Manual | Trigger::Idle => {}
            Trigger::EveryNDone => {
                self.n = text.parse().ok().filter(|n| *n > 0).context("enter how many tickets, e.g. 5")?;
            }
            Trigger::Interval => {
                self.hours = text.parse().ok().filter(|h: &f64| *h >= 0.25).context("enter hours, e.g. 24")?;
            }
            Trigger::Daily => self.at = parse_time(text)?,
            Trigger::Weekly => {
                let (day, at) = text.split_once(' ').context("enter a day and a time, e.g. fri 16:00")?;
                self.day = parse_day(day)?.to_string().to_lowercase(); // "fri"
                self.at = parse_time(at)?;
            }
        }
        self.trigger = trigger;
        Ok(())
    }

    /// "Weekly on fri at 16:00", for the UI.
    pub fn trigger_text(&self) -> String {
        match self.trigger {
            Trigger::Manual => "Only when you click Run now".into(),
            Trigger::Idle => "When there's no ticket work".into(),
            Trigger::EveryNDone => format!("After every {} tickets done", self.n),
            Trigger::Interval => format!("Every {}h", self.hours),
            Trigger::Daily => format!("Daily at {}", self.at),
            Trigger::Weekly => format!("Weekly on {} at {}", self.day, self.at),
        }
    }
}

fn parse_time(s: &str) -> Result<String> {
    let t = NaiveTime::parse_from_str(s.trim(), "%H:%M").context("enter a 24h time like 09:00")?;
    Ok(t.format("%H:%M").to_string())
}

fn parse_day(s: &str) -> Result<Weekday> {
    let s = s.trim().to_lowercase();
    let short = s.get(..3).unwrap_or(&s);
    short.parse::<Weekday>().ok().context("use a day like mon, tue ... sun")
}

// ---------------------------------------------------------------------------
// Files
// ---------------------------------------------------------------------------

/// Where the project's ceremony definitions are stored.
pub fn defs_path(repo: &Path) -> PathBuf {
    repo.join(DIBBER_DIR).join("ceremonies.toml")
}

fn state_path(repo: &Path) -> PathBuf {
    repo.join(DIBBER_DIR).join("ceremonies-state.json")
}

/// Every ceremony of a project: the file's, plus built-ins it doesn't mention.
pub fn load(repo: &Path) -> Result<BTreeMap<String, Ceremony>> {
    let mut defs: BTreeMap<String, Ceremony> = match std::fs::read_to_string(defs_path(repo)) {
        Ok(text) => toml::from_str(&text).context("reading .dibber/ceremonies.toml")?,
        Err(_) => BTreeMap::new(),
    };
    for name in BUILTINS {
        if !defs.contains_key(*name)
            && let Some(c) = builtin(name)
        {
            defs.insert(name.to_string(), c);
        }
    }
    Ok(defs)
}

/// Write the ceremony definitions to disk.
pub fn save(repo: &Path, defs: &BTreeMap<String, Ceremony>) -> Result<()> {
    std::fs::write(defs_path(repo), toml::to_string_pretty(defs)?)?;
    Ok(())
}

/// What happened the last time a ceremony ran.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct LastRun {
    pub at: DateTime<Utc>,
    /// Tickets done at that moment (for `every_n_done` and `idle`).
    pub done_count: usize,
    /// "Proposed T-012, T-013", "Nothing new: ...", "Failed: ...".
    pub result: String,
}

/// Read when each ceremony last ran.
pub fn load_state(repo: &Path) -> BTreeMap<String, LastRun> {
    std::fs::read_to_string(state_path(repo)).ok().and_then(|t| serde_json::from_str(&t).ok()).unwrap_or_default()
}

/// Remember when each ceremony last ran.
pub fn save_state(repo: &Path, state: &BTreeMap<String, LastRun>) -> Result<()> {
    std::fs::write(state_path(repo), serde_json::to_string_pretty(state)?)?;
    Ok(())
}

/// Everything the UI shows about one ceremony.
#[derive(Clone, Debug, PartialEq)]
pub struct CeremonyInfo {
    pub name: String,
    pub def: Ceremony,
    pub builtin: bool,
    /// Its instructions (the prompt file), for editing.
    pub instructions: String,
    pub last: Option<LastRun>,
    pub running: bool,
}

// ---------------------------------------------------------------------------
// When to run
// ---------------------------------------------------------------------------

/// Does a scheduled run of `c` start now? `idle` = no ticket work to do.
pub fn is_due(c: &Ceremony, last: Option<&LastRun>, done_count: usize, idle: bool, now: DateTime<Local>) -> bool {
    if !c.enabled {
        return false;
    }
    let last_at = last.map(|l| l.at.with_timezone(&Local));
    let ran_before = |t: DateTime<Local>| last_at.is_none_or(|l| l < t);
    match c.trigger {
        Trigger::Manual => false,
        // Once per idle stretch: again only after more work got done, or a day later.
        Trigger::Idle => {
            idle && last.is_none_or(|l| done_count > l.done_count || ran_before(now - Duration::hours(24)))
        }
        Trigger::EveryNDone => done_count >= last.map_or(0, |l| l.done_count) + c.n as usize,
        Trigger::Interval => ran_before(now - Duration::seconds((c.hours * 3600.0) as i64)),
        Trigger::Daily | Trigger::Weekly => latest_slot(c, now).is_some_and(ran_before),
    }
}

/// The most recent scheduled moment at or before `now` (daily / weekly).
fn latest_slot(c: &Ceremony, now: DateTime<Local>) -> Option<DateTime<Local>> {
    let at = NaiveTime::parse_from_str(&c.at, "%H:%M").ok()?;
    let days_back = match c.trigger {
        Trigger::Weekly => {
            let want = parse_day(&c.day).ok()?.num_days_from_monday() as i64;
            (now.weekday().num_days_from_monday() as i64 - want).rem_euclid(7)
        }
        _ => 0,
    };
    let slot_on = |date: chrono::NaiveDate| date.and_time(at).and_local_timezone(Local).earliest();
    let slot = slot_on(now.date_naive() - Duration::days(days_back))?;
    if slot <= now {
        return Some(slot);
    }
    // Today's (or this weekday's) time hasn't come yet: the previous one.
    let step = if c.trigger == Trigger::Weekly { 7 } else { 1 };
    slot_on(now.date_naive() - Duration::days(days_back + step))
}

/// Clock triggers need the orchestrator to wake up now and then.
pub fn needs_clock(defs: &BTreeMap<String, Ceremony>) -> bool {
    defs.values().any(|c| c.enabled && matches!(c.trigger, Trigger::Interval | Trigger::Daily | Trigger::Weekly))
}

// ---------------------------------------------------------------------------
// What a run sees and produces
// ---------------------------------------------------------------------------

/// Untriaged proposals waiting in the backlog.
pub fn open_proposals(board: &Board) -> usize {
    board.all().filter(|t| t.meta.status == Status::Backlog && is_proposal(t)).count()
}

/// A ceremony's idea waiting in the backlog: a proposal, or a docs chore.
pub fn is_proposal(t: &Ticket) -> bool {
    matches!(t.meta.kind, Kind::Proposal | Kind::Chore)
}

/// The ticket a proposal repeats: any with the same title, ignoring case,
/// spacing, quotes and end punctuation.
pub fn same_title<'a>(tickets: impl Iterator<Item = &'a Ticket>, title: &str) -> Option<String> {
    let norm = |s: &str| {
        s.split_whitespace()
            .collect::<Vec<_>>()
            .join(" ")
            .trim_matches(|c: char| c.is_ascii_punctuation() || c.is_whitespace())
            .to_lowercase()
    };
    let want = norm(title);
    if want.is_empty() {
        return None;
    }
    tickets.filter(|t| norm(&t.meta.title) == want).map(|t| t.id().to_string()).next()
}

/// The ticket kind a ceremony's proposals get: the docs gardener's are
/// chores (built and reviewed, no merge review), everything else proposals.
pub fn proposal_kind(ceremony: &str) -> Kind {
    if ceremony == "docs_gardener" { Kind::Chore } else { Kind::Proposal }
}

/// The run's brief (in place of a ticket): what to do and how much.
pub fn brief(name: &str, c: &Ceremony, cap: usize) -> String {
    let what = if c.description.is_empty() { String::new() } else { format!("\n\n{}", c.description) };
    if name == "skillsmith" {
        return format!(
            "# Ceremony: {name}{what}\n\nPropose at most {cap} change(s) with `propose_skills`, flagged skills \
             first and at most one new skill. None is fine when nothing needs a decision."
        );
    }
    format!(
        "# Ceremony: {name}{what}\n\nPropose at most {cap} ticket(s) with `propose_tickets`. \
         Fewer is fine; none is fine when nothing is worth the product manager's time."
    )
}

/// Leads shown to the dreamer per run, oldest first.
const MAX_LEADS: usize = 20;

/// Open leads across the board, as `(T-002/F1, line)`, oldest first.
pub fn open_leads(board: &Board) -> Vec<(String, String)> {
    let mut tickets: Vec<&Ticket> =
        board.all().filter(|t| t.meta.follow_ups.iter().any(|l| l.status == LeadStatus::Open)).collect();
    tickets.sort_by_key(|t| t.meta.created);
    tickets
        .into_iter()
        .flat_map(|t| {
            t.meta
                .follow_ups
                .iter()
                .filter(|l| l.status == LeadStatus::Open)
                .map(move |l| (format!("{}/{}", t.id(), l.id), l.line()))
        })
        .collect()
}

/// A compact view of the board, so ceremonies don't propose what exists or
/// was already turned down. With `leads`, also the open follow-ups that
/// coders and reviewers left for the dreamer.
pub fn board_digest(board: &Board, leads: bool) -> String {
    let line = |t: &Ticket| format!("- {} [{}] {}", t.id(), t.meta.status, t.meta.title);
    let mut open = vec![];
    let mut backlog = vec![];
    let mut dismissed = vec![];
    let mut done: Vec<&Ticket> = vec![];
    for t in board.all() {
        match t.meta.status {
            Status::Backlog => backlog.push(line(t)),
            Status::Dismissed => {
                let why = t.section(sections::SUMMARY).and_then(|s| s.lines().find(|l| l.starts_with("Dismissed:")));
                dismissed.push(format!("{} ({})", line(t), why.unwrap_or("no reason given")));
            }
            Status::Done => done.push(t),
            _ => open.push(line(t)),
        }
    }
    done.sort_by_key(|t| std::cmp::Reverse(t.meta.updated));
    let done: Vec<String> = done.into_iter().take(30).map(line).collect();
    let part = |title: &str, items: Vec<String>| {
        let body = if items.is_empty() { "(none)".to_string() } else { items.join("\n") };
        format!("## {title}\n\n{body}")
    };
    let mut parts = vec![];
    if leads {
        let all = open_leads(board);
        let mut items: Vec<String> = all.iter().take(MAX_LEADS).map(|(id, l)| format!("- {id} {l}")).collect();
        if all.len() > MAX_LEADS {
            items.push(format!("- ...and {} more, for a later run", all.len() - MAX_LEADS));
        }
        parts.push(part(
            "Leads (out-of-scope bugs and improvements noted by coders and reviewers; handle these first)",
            items,
        ));
    }
    parts.extend([
        part("Open work", open),
        part("Backlog (already proposed, waiting for the product manager)", backlog),
        part("Dismissed by the product manager (do not propose again)", dismissed),
        part("Recently done", done),
    ]);
    if crate::archive::index_path(board.repo()).exists() {
        parts.push(
            "Older finished work is listed one line per ticket in `.dibber/archive/index.md`: grep it before \
             proposing something that may already be built."
                .to_string(),
        );
    }
    parts.join("\n\n")
}

/// A proposal becomes a backlog ticket the human can promote or dismiss.
pub fn proposal_ticket(id: String, d: ProposalDraft, ceremony: &str) -> Ticket {
    let mut t = Ticket::new(id, d.title.trim(), proposal_kind(ceremony), Status::Backlog);
    t.meta.size = Some(d.size);
    t.meta.priority = Some(Priority {
        value: d.value.clamp(1, 5),
        risk: d.risk.min(5),
        confidence: d.confidence.clamp(0.0, 1.0),
        rank_override: None,
        class: d.class,
    });
    t.meta.goal = d.goal_id.map(|g| crate::product::normalize_id(&g)).filter(|g| !g.is_empty());
    t.set_section(sections::USER_STORY, d.user_story);
    t.set_section(sections::GOAL, d.rationale);
    if !d.bdd.trim().is_empty() {
        t.set_section(sections::ACCEPTANCE, d.bdd);
    }
    let mut evidence: Vec<String> = d.evidence.iter().map(|e| format!("- {e}")).collect();
    evidence.extend(d.leads.iter().map(|l| format!("- Follow-up {l}")));
    let mut context = String::new();
    if !evidence.is_empty() {
        context.push_str(&format!("Evidence:\n{}\n\n", evidence.join("\n")));
    }
    context.push_str(&format!("Proposed by the {ceremony} ceremony on {}.", Utc::now().format("%Y-%m-%d")));
    t.set_section(sections::CONTEXT, context);
    t
}

#[cfg(test)]
mod tests {
    /// The coffee store's docs gardener proposed T-035 with T-030's exact
    /// title while T-030 was merging; its own goal said "Already merged".
    #[test]
    fn a_proposal_with_a_finished_tickets_title_is_a_repeat() {
        let done = Ticket::new(
            "T-030",
            "README: document customer accounts (app/accounts/, /account pages) and app/shop.ts",
            Kind::Chore,
            Status::Done,
        );
        let other = Ticket::new("T-034", "README: SESSION_SECRET now fails fast", Kind::Chore, Status::Backlog);
        let board = [done, other];
        let again = "readme:  document customer accounts (app/accounts/, /account pages) and app/shop.ts.";
        assert_eq!(same_title(board.iter(), again), Some("T-030".into()));
        assert_eq!(same_title(board.iter(), "README: document the admin area"), None);
        assert_eq!(same_title(board.iter(), "  "), None);
    }
    use chrono::TimeZone;

    use super::*;

    fn local(y: i32, mo: u32, d: u32, h: u32, mi: u32) -> DateTime<Local> {
        Local.with_ymd_and_hms(y, mo, d, h, mi, 0).unwrap()
    }

    fn ran(at: DateTime<Local>, done_count: usize) -> LastRun {
        LastRun { at: at.with_timezone(&Utc), done_count, result: String::new() }
    }

    fn on(trigger: Trigger) -> Ceremony {
        Ceremony { enabled: true, trigger, ..Ceremony::default() }
    }

    #[test]
    fn triggers_fire_when_they_should() {
        let now = local(2026, 12, 4, 10, 0); // a Friday
        assert!(!is_due(&Ceremony { enabled: false, ..on(Trigger::Idle) }, None, 0, true, now), "disabled");
        assert!(!is_due(&on(Trigger::Manual), None, 0, true, now));

        // Idle: once per idle stretch; again after more work is done or a day later.
        let idle = on(Trigger::Idle);
        assert!(is_due(&idle, None, 3, true, now));
        assert!(!is_due(&idle, None, 3, false, now), "busy board");
        let last = ran(now - Duration::hours(1), 3);
        assert!(!is_due(&idle, Some(&last), 3, true, now));
        assert!(is_due(&idle, Some(&last), 4, true, now));
        assert!(is_due(&idle, Some(&ran(now - Duration::hours(25), 3)), 3, true, now));

        let every = Ceremony { n: 5, ..on(Trigger::EveryNDone) };
        assert!(!is_due(&every, Some(&ran(now, 10)), 14, false, now));
        assert!(is_due(&every, Some(&ran(now, 10)), 15, false, now));

        let interval = Ceremony { hours: 6.0, ..on(Trigger::Interval) };
        assert!(!is_due(&interval, Some(&ran(now - Duration::hours(5), 0)), 0, false, now));
        assert!(is_due(&interval, Some(&ran(now - Duration::hours(7), 0)), 0, false, now));

        // Daily at 09:00: due once after 09:00, not again until tomorrow's.
        let daily = Ceremony { at: "09:00".into(), ..on(Trigger::Daily) };
        assert!(is_due(&daily, Some(&ran(local(2026, 12, 3, 9, 5), 0)), 0, false, now));
        assert!(!is_due(&daily, Some(&ran(local(2026, 12, 4, 9, 1), 0)), 0, false, now));
        assert!(!is_due(&daily, Some(&ran(local(2026, 12, 3, 9, 5), 0)), 0, false, local(2026, 12, 4, 8, 0)));

        // Weekly on Friday 16:00: last week's slot was run, this week's hasn't come.
        let weekly = Ceremony { day: "fri".into(), at: "16:00".into(), ..on(Trigger::Weekly) };
        assert!(!is_due(&weekly, Some(&ran(local(2026, 11, 27, 16, 1), 0)), 0, false, now));
        assert!(is_due(&weekly, Some(&ran(local(2026, 11, 27, 16, 1), 0)), 0, false, local(2026, 12, 4, 16, 0)));
        assert!(is_due(&weekly, Some(&ran(local(2026, 11, 20, 16, 1), 0)), 0, false, now), "missed a week");
    }

    #[test]
    fn schedules_parse_from_the_form() {
        let mut c = Ceremony::default();
        c.set_schedule(Trigger::Weekly, "Friday 4:30").unwrap();
        assert_eq!((c.trigger, c.day.as_str(), c.at.as_str()), (Trigger::Weekly, "fri", "04:30"));
        assert_eq!(c.schedule_text(), "fri 04:30");
        assert!(c.set_schedule(Trigger::Daily, "25:00").is_err());
        assert!(c.set_schedule(Trigger::EveryNDone, "0").is_err());
        assert_eq!(c.trigger, Trigger::Weekly, "a bad edit changes nothing");
        c.set_schedule(Trigger::Interval, "12").unwrap();
        assert_eq!(c.trigger_text(), "Every 12h");
    }

    #[test]
    fn names_and_files() {
        assert!(check_name("flaky-tests").is_ok());
        assert!(check_name("Flaky Tests").is_err());
        assert!(check_name("coder").is_err());
        assert!(check_name("../x").is_err());

        let repo = std::env::temp_dir().join(format!("dibber-ceremonies-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&repo);
        std::fs::create_dir_all(repo.join(DIBBER_DIR)).unwrap();
        let mut defs = load(&repo).unwrap();
        assert!(!defs["dreamer"].enabled, "nothing spends tokens until you turn it on");
        assert_eq!(defs["dreamer"].trigger, Trigger::Idle);
        defs.insert("flaky-tests".into(), on(Trigger::Weekly));
        save(&repo, &defs).unwrap();
        assert_eq!(load(&repo).unwrap(), defs);
        let _ = std::fs::remove_dir_all(&repo);
    }
}
