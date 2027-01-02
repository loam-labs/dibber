//! One open project: its orchestrator plus the UI's local mirror of the board.
//!
//! The UI never touches ticket files. It sends `Command`s and rebuilds its
//! view from `Event`s, so the orchestrator stays the single writer.

use std::collections::{BTreeMap, HashMap};
use std::path::PathBuf;
use std::sync::mpsc::Receiver;
use std::time::Instant;

use anyhow::Result;
use chrono::Datelike;
use dibber_core::agent::AgentEvent;
use dibber_core::ceremonies::CeremonyInfo;
use dibber_core::config::{ForecastConfig, PriorityConfig};
use dibber_core::events::{AppState, AppStatus, Command, Event, ModelDown, TrunkRed};
use dibber_core::forecast::{Estimates, Forecast, human_duration};
use dibber_core::guide::{self, Example};
use dibber_core::orchestrator::{self, Handle, OrchestratorConfig};
use dibber_core::setup::GitSetup;
use dibber_core::ticket::{Kind, Status, Ticket};
use dibber_core::workflow::Role;
use dibber_core::{health, inbox, metrics, priority};

const MAX_LOG_LINES: usize = 400;
const TAIL_CHARS: usize = 1200;

/// Live state of one agent run, for progress display.
pub struct RunProgress {
    pub role: Role,
    pub model: String,
    pub started: Instant,
    pub last_event: Instant,
    pub turn: u32,
    /// What the agent is doing right now, e.g. "thinking", "running run_command".
    pub activity: String,
    /// The latest thinking / answer text, trimmed to the last ~1k characters.
    pub thinking: String,
    pub text: String,
    pub tool_calls: u32,
    pub tokens_in: u64,
    pub tokens_out: u64,
}

/// What the project's orchestrator is doing, as shown in the control bar.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum RunState {
    Running,
    /// Paused, but agents are still finishing their current work.
    Draining,
    /// Paused and idle: safe to change models/config or restart the model server.
    Paused,
}

/// One line of a run log.
#[derive(Clone)]
pub enum LogLine {
    Info(String),
    Thinking(String),
    Text(String),
    Tool(String),
    Output(String),
}

pub struct Session {
    pub name: String,
    pub repo: PathBuf,
    handle: Handle,
    events: Receiver<Event>,
    pub tickets: BTreeMap<String, Ticket>,
    pub running: HashMap<String, RunProgress>,
    /// ticket id -> log of its latest run.
    pub logs: HashMap<String, Vec<LogLine>>,
    /// The latest problem and when it came; it leaves the status line after
    /// a few minutes or when dismissed (the Run button shows its own).
    pub error: Option<(String, Instant)>,
    /// The latest news and when it came; shown for a minute.
    pub info: Option<(String, Instant)>,
    pub paused: bool,
    /// Where finished work goes and what to fix, from the orchestrator.
    pub setup: Option<GitSetup>,
    /// Set while agents wait on a model server that is down or unusable.
    pub model_down: Option<ModelDown>,
    /// Why agent commands run on this machine though the repo has a dev container.
    pub not_isolated: Option<String>,
    /// Set while the base branch's checks fail: merges wait for the fix ticket.
    pub trunk_red: Option<TrunkRed>,
    /// Set while local merges wait for edits in your checkout: what's in the way.
    pub merges_wait: Option<String>,
    /// ETAs, time splits and forecast-vs-actual, from the orchestrator.
    pub forecast: Option<Forecast>,
    /// Background agents of this project and how their last runs went.
    pub ceremonies: Vec<CeremonyInfo>,
    /// How cards are ordered (the scheduler uses the same order).
    pub priority: PriorityConfig,
    forecast_cfg: ForecastConfig,
    /// Usual agent time per size, for weighting the Inbox.
    pub estimates: Estimates,
    /// Tickets that just started waiting on you, for OS notifications.
    pub alerts: Vec<(String, Status)>,
    /// The Run button's app.
    pub app: AppStatus,
    /// The app just came up: open this in the browser (taken by the UI).
    pub open_url: Option<String>,
    /// The project chat: your questions and its answers, oldest first.
    pub chat: Vec<ChatEntry>,
    /// What the chat's run is reading right now, while it works.
    pub asking: Option<String>,
    /// The board has been read from disk.
    loaded: bool,
    /// There was no code yet when the project opened.
    no_code: bool,
}

/// One question in the project chat, and its answer once it comes.
pub struct ChatEntry {
    pub question: String,
    pub reply: Option<dibber_core::ask::Reply>,
}

impl Session {
    pub fn open(name: String, repo: PathBuf) -> Result<Self> {
        let cfg = OrchestratorConfig::from_disk(&repo)?;
        let priority = cfg.project.priority.clone();
        let forecast_cfg = cfg.project.forecast.clone();
        let estimates = load_estimates(&repo, &forecast_cfg);
        let (handle, events, _thread) = orchestrator::spawn(cfg)?;
        Ok(Self {
            name,
            repo,
            handle,
            events,
            tickets: BTreeMap::new(),
            running: HashMap::new(),
            logs: HashMap::new(),
            error: None,
            info: None,
            paused: false,
            setup: None,
            model_down: None,
            not_isolated: None,
            trunk_red: None,
            merges_wait: None,
            forecast: None,
            ceremonies: vec![],
            priority,
            estimates,
            forecast_cfg,
            alerts: vec![],
            app: AppStatus::default(),
            open_url: None,
            chat: vec![],
            asking: None,
            loaded: false,
            no_code: false,
        })
    }

    /// Pick up project.toml changes the UI itself uses (card order).
    pub fn reload_settings(&mut self) {
        if let Ok(p) = dibber_core::config::ProjectConfig::load(&self.repo) {
            self.priority = p.priority;
            self.forecast_cfg = p.forecast;
        }
    }

    /// The tickets in these statuses, highest priority first.
    pub fn column(&self, statuses: &[Status]) -> Vec<&Ticket> {
        let mut v: Vec<&Ticket> =
            self.tickets.values().filter(|t| !t.meta.archived && statuses.contains(&t.meta.status)).collect();
        v.sort_by(|a, b| priority::order(a, b, &self.priority));
        v
    }

    /// Finished and dismissed tickets, archived ones included, newest first.
    pub fn finished(&self) -> Vec<&Ticket> {
        let mut v: Vec<&Ticket> =
            self.tickets.values().filter(|t| matches!(t.meta.status, Status::Done | Status::Dismissed)).collect();
        v.sort_by_key(|t| std::cmp::Reverse(t.meta.updated));
        v
    }

    pub fn send(&self, c: Command) {
        self.handle.send(c);
    }

    pub fn run_state(&self) -> RunState {
        match (self.paused, self.running.is_empty()) {
            (false, _) => RunState::Running,
            (true, false) => RunState::Draining,
            (true, true) => RunState::Paused,
        }
    }

    /// Tickets waiting on the product manager.
    pub fn attention_count(&self) -> usize {
        self.tickets.values().filter(|t| inbox::needs_you(t)).count()
    }

    /// What waits on you here, most urgent first.
    pub fn inbox(&self) -> Vec<inbox::Item> {
        inbox::items(self.tickets.values(), &self.priority, &self.estimates)
    }

    /// The git setup, when something about it has to be fixed now.
    pub fn setup_to_fix(&self) -> Option<&GitSetup> {
        self.setup.as_ref().filter(|s| s.needs_fixing(self.tickets.values()))
    }

    /// The project's light on the Home view; `snoozed` of what waits on you
    /// is put off until office hours.
    pub fn health(&self, snoozed: usize) -> health::Health {
        let unbacked = self.setup_to_fix().is_some();
        let (no_model, model_down) = match &self.model_down {
            Some(d) if d.kind == dibber_core::llm::ModelErrorKind::NotConfigured => (true, false),
            Some(_) => (false, true),
            None => (false, false),
        };
        let state = health::State {
            open: true,
            paused: self.paused,
            running: self.running.len(),
            unbacked,
            no_model,
            model_down,
            not_isolated: self.not_isolated.is_some(),
            merges_wait: self.merges_wait.is_some(),
            snoozed,
        };
        health::health(self.tickets.values(), state)
    }

    /// (done, total) children of an epic.
    pub fn epic_progress(&self, epic: &str) -> (usize, usize) {
        let kids: Vec<_> = self.tickets.values().filter(|t| t.meta.parent.as_deref() == Some(epic)).collect();
        let done = kids.iter().filter(|t| matches!(t.meta.status, Status::Done | Status::Dismissed)).count();
        (done, kids.len())
    }

    /// Nothing has been asked for in this project yet.
    pub fn first_request(&self) -> bool {
        self.loaded && !self.tickets.values().any(|t| t.meta.kind == Kind::Request)
    }

    /// First requests that suit this project.
    pub fn examples(&self) -> &'static [Example] {
        if self.no_code { &guide::NEW_PROJECT } else { &guide::EXISTING_PROJECT }
    }

    /// Apply all pending events. Returns true if anything changed.
    pub fn drain(&mut self) -> bool {
        let mut changed = false;
        while let Ok(e) = self.events.try_recv() {
            changed = true;
            self.apply(e);
        }
        changed
    }

    /// Ask the project chat; earlier answered questions go along as context.
    pub fn ask(&mut self, question: String) {
        let history = self
            .chat
            .iter()
            .filter_map(|c| {
                let r = c.reply.as_ref().filter(|r| r.error.is_none())?;
                Some(dibber_core::ask::Turn { question: c.question.clone(), answer: r.message.clone() })
            })
            .collect();
        self.chat.push(ChatEntry { question: question.clone(), reply: None });
        self.asking = Some("starting".into());
        self.send(Command::Ask { question, history });
    }

    fn apply(&mut self, e: Event) {
        match e {
            Event::Answer(reply) => {
                if let Some(c) = self.chat.iter_mut().rev().find(|c| c.reply.is_none()) {
                    c.reply = Some(reply);
                }
                self.asking = None;
            }
            Event::Asking(what) => {
                if self.asking.is_some() {
                    self.asking = Some(what);
                }
            }
            Event::Snapshot(ts) => {
                self.tickets = ts.into_iter().map(|t| (t.id().to_string(), t)).collect();
                if !std::mem::replace(&mut self.loaded, true) && self.first_request() {
                    let base = dibber_core::config::ProjectConfig::load(&self.repo).map(|p| p.base_branch);
                    self.no_code = base.is_ok_and(|b| dibber_core::onboarding::fingerprint(&self.repo, &b).empty);
                }
            }
            Event::TicketChanged(t) => {
                self.tickets.insert(t.id().to_string(), *t);
            }
            Event::RunStarted { ticket, role, model } => {
                self.logs
                    .insert(ticket.clone(), vec![LogLine::Info(format!("▶ {} started on {model}", role.as_str()))]);
                let now = Instant::now();
                self.running.insert(
                    ticket,
                    RunProgress {
                        role,
                        model,
                        started: now,
                        last_event: now,
                        turn: 0,
                        activity: "starting".into(),
                        thinking: String::new(),
                        text: String::new(),
                        tool_calls: 0,
                        tokens_in: 0,
                        tokens_out: 0,
                    },
                );
            }
            Event::Agent { ticket, event } => self.on_agent(&ticket, event),
            Event::RunFinished { ticket, role, outcome } => {
                self.running.remove(&ticket);
                self.log(&ticket, LogLine::Info(format!("■ {} finished: {outcome}", role.as_str())));
            }
            Event::NeedsAttention { ticket, status } => self.alerts.push((ticket, status)),
            Event::Paused(p) => self.paused = p,
            Event::Setup(s) => self.setup = Some(s),
            Event::ModelServer(d) => self.model_down = d,
            Event::Isolation(why) => self.not_isolated = why,
            Event::Trunk(t) => self.trunk_red = t,
            Event::MergesWait(why) => self.merges_wait = why,
            Event::App(a) => {
                if let AppState::Running { url, .. } = &a.state
                    && !matches!(self.app.state, AppState::Running { .. })
                {
                    self.open_url = Some(url.clone());
                }
                self.app = a;
            }
            Event::Forecast(f) => {
                // A new forecast means the history changed: refresh the per-size estimates too.
                self.estimates = load_estimates(&self.repo, &self.forecast_cfg);
                self.forecast = Some(*f);
            }
            Event::Ceremonies(c) => self.ceremonies = c,
            Event::Info(m) => self.info = Some((m, Instant::now())),
            Event::Error(e) => self.error = Some((e, Instant::now())),
            Event::Stopped => self.error = Some(("Orchestrator stopped.".into(), Instant::now())),
        }
    }

    fn log(&mut self, ticket: &str, line: LogLine) {
        let lines = self.logs.entry(ticket.to_string()).or_default();
        lines.push(line);
        if lines.len() > MAX_LOG_LINES {
            lines.drain(..lines.len() - MAX_LOG_LINES);
        }
    }

    /// Append streamed text to the last line if it's the same kind, else start one.
    fn log_stream(&mut self, ticket: &str, thinking: bool, text: &str) {
        let lines = self.logs.entry(ticket.to_string()).or_default();
        match (lines.last_mut(), thinking) {
            (Some(LogLine::Thinking(s)), true) | (Some(LogLine::Text(s)), false) => s.push_str(text),
            _ => lines.push(if thinking { LogLine::Thinking(text.into()) } else { LogLine::Text(text.into()) }),
        }
    }

    fn on_agent(&mut self, ticket: &str, e: AgentEvent) {
        if let Some(p) = self.running.get_mut(ticket) {
            p.last_event = Instant::now();
            match &e {
                AgentEvent::Turn { n } => {
                    p.turn = *n;
                    p.activity = "waiting for the model".into();
                    p.thinking.clear();
                    p.text.clear();
                }
                AgentEvent::Thinking { text } => {
                    p.activity = "thinking".into();
                    push_tail(&mut p.thinking, text);
                }
                AgentEvent::Text { text } => {
                    // A pass says which image it is making; a model just writes.
                    let artist = p.role == dibber_core::workflow::Role::Artist;
                    p.activity = if artist { text.trim().to_string() } else { "writing".into() };
                    push_tail(&mut p.text, text);
                }
                AgentEvent::ToolCall { name, .. } => {
                    p.activity = format!("running {name}");
                    p.tool_calls += 1;
                }
                AgentEvent::ToolOutput { .. } => p.activity = "reading tool output".into(),
                AgentEvent::Usage(u) => {
                    p.tokens_in += u.prompt_tokens;
                    p.tokens_out += u.completion_tokens;
                }
                AgentEvent::Started { .. } | AgentEvent::Harness { .. } => {}
            }
        }
        match e {
            AgentEvent::Thinking { text } => self.log_stream(ticket, true, &text),
            AgentEvent::Text { text } => self.log_stream(ticket, false, &text),
            AgentEvent::Turn { n } => self.log(ticket, LogLine::Info(format!("— turn {n}"))),
            AgentEvent::ToolCall { name, arguments } => {
                self.log(ticket, LogLine::Tool(format!("→ {name} {}", clip(&arguments, 200))))
            }
            AgentEvent::ToolOutput { output, .. } => {
                let first = output.lines().next().unwrap_or("");
                let n = output.lines().count();
                self.log(ticket, LogLine::Output(format!("← {} ({n} lines)", clip(first, 140))))
            }
            AgentEvent::Harness { kind, note } => {
                self.log(ticket, LogLine::Info(format!("— dibber: {} {note}", format!("{kind:?}").to_lowercase())))
            }
            AgentEvent::Usage(_) | AgentEvent::Started { .. } => {}
        }
    }
}

/// Usual agent time per size, from the project's history on disk.
pub fn load_estimates(repo: &std::path::Path, cfg: &ForecastConfig) -> Estimates {
    let log = metrics::load(repo).unwrap_or_default();
    Estimates::new(&metrics::histories(&log, chrono::Utc::now()), cfg)
}

fn push_tail(buf: &mut String, text: &str) {
    buf.push_str(text);
    if buf.len() > TAIL_CHARS * 2 {
        let mut cut = buf.len() - TAIL_CHARS;
        while !buf.is_char_boundary(cut) {
            cut += 1;
        }
        buf.drain(..cut);
    }
}

fn clip(s: &str, max: usize) -> String {
    let one_line = s.replace(['\n', '\r'], " ");
    if one_line.chars().count() <= max { one_line } else { one_line.chars().take(max).collect::<String>() + "…" }
}

/// "1:05" style elapsed time.
pub fn elapsed(since: Instant) -> String {
    let s = since.elapsed().as_secs();
    format!("{}:{:02}", s / 60, s % 60)
}

// ---------------------------------------------------------------------------
// Forecast, as words
// ---------------------------------------------------------------------------

/// A forecast's finish times as wall-clock times (it counts from `f.at`).
pub struct Finish {
    pub p50: chrono::DateTime<chrono::Local>,
    pub p85: chrono::DateTime<chrono::Local>,
    pub human_secs: f64,
}

impl Session {
    pub fn finish(&self, id: &str) -> Option<Finish> {
        let f = self.forecast.as_ref()?;
        let e = f.etas.get(id)?;
        let at = |secs: f64| (f.at + chrono::Duration::seconds(secs as i64)).with_timezone(&chrono::Local);
        Some(Finish { p50: at(e.p50_secs), p85: at(e.p85_secs), human_secs: e.human_secs })
    }

    /// For a card: "Likely 3h10m, 5h at most · 40m on you". "Roughly" when
    /// too few tickets have finished to go on.
    pub fn eta_line(&self, id: &str) -> Option<String> {
        let f = self.finish(id)?;
        let now = chrono::Local::now();
        let left = |t: chrono::DateTime<chrono::Local>| human_duration((t - now).num_seconds().max(0) as f64);
        let rough = self.forecast.as_ref().is_some_and(|f| f.low_confidence);
        let lead = if rough { "Roughly" } else { "Likely" };
        let mut line = format!("{lead} {}, {} at most", left(f.p50), left(f.p85));
        if f.human_secs >= 60.0 {
            line.push_str(&format!(" · {} on you", human_duration(f.human_secs)));
        }
        Some(line)
    }

    /// For the ticket panel: "agents 40m · queue 15m · waiting on you 1h1m".
    pub fn time_line(&self, id: &str) -> Option<String> {
        let s = self.forecast.as_ref()?.splits.get(id)?;
        Some(format!(
            "Time so far: agents {} · queued {} · waiting on you {}",
            human_duration(s.agent_secs),
            human_duration(s.queue_secs),
            human_duration(s.human_secs)
        ))
    }

    /// What ships when: requests and stand-alone tickets with an ETA, grouped
    /// by when they're 85% likely to be done.
    pub fn ship_groups(&self) -> Vec<(&'static str, Vec<(&Ticket, Finish)>)> {
        let now = chrono::Local::now();
        let end_of =
            |d: chrono::NaiveDate| d.and_hms_opt(23, 59, 59).and_then(|t| t.and_local_timezone(chrono::Local).single());
        let today = end_of(now.date_naive());
        // This week's Friday; on a weekend, next week's.
        let days_to_friday = (4 + 7 - now.weekday().num_days_from_monday() as i64) % 7;
        let friday = end_of(now.date_naive() + chrono::Duration::days(days_to_friday));

        let mut items: Vec<(&Ticket, Finish)> = self
            .tickets
            .values()
            .filter(|t| t.meta.parent.is_none())
            .filter_map(|t| self.finish(t.id()).map(|f| (t, f)))
            .collect();
        items.sort_by_key(|(_, f)| f.p85);
        let mut groups: Vec<(&'static str, Vec<(&Ticket, Finish)>)> =
            vec![("Today", vec![]), ("By Friday", vec![]), ("Later", vec![])];
        for (t, f) in items {
            let g = if today.is_some_and(|d| f.p85 <= d) {
                0
            } else if friday.is_some_and(|d| f.p85 <= d) {
                1
            } else {
                2
            };
            groups[g].1.push((t, f));
        }
        groups
    }

    /// Forecast vs. actual, newest first: (ticket, title, line, on_target).
    pub fn forecast_checks(&self) -> Vec<(String, String, String, Option<bool>)> {
        let Some(f) = &self.forecast else { return vec![] };
        f.checks
            .iter()
            .rev()
            .map(|c| {
                let r = &c.record;
                let title = self.tickets.get(&r.ticket).map(|t| t.meta.title.clone()).unwrap_or_default();
                let said = format!(
                    "{} {}, {} at most",
                    if r.low_confidence { "Roughly guessed" } else { "Guessed" },
                    human_duration(r.p50_secs),
                    human_duration(r.p85_secs)
                );
                match c.actual_secs {
                    Some(a) => {
                        let ok = a <= r.p85_secs;
                        let verdict = if ok { "on time" } else { "ran over" };
                        (r.ticket.clone(), title, format!("{said} · took {} · {verdict}", human_duration(a)), Some(ok))
                    }
                    None => {
                        let so_far = (chrono::Utc::now() - r.at).num_seconds().max(0) as f64;
                        (r.ticket.clone(), title, format!("{said} · {} so far", human_duration(so_far)), None)
                    }
                }
            })
            .collect()
    }
}

/// When something should be done, in words: "likely Tue 14:00, by 16:30 at
/// the latest" (the day is said again only when it changes). "Likely" is the
/// even-odds time; "at the latest" holds 85% of the time.
pub fn by_when(p50: chrono::DateTime<chrono::Local>, p85: chrono::DateTime<chrono::Local>) -> String {
    let late = if p50.date_naive() == p85.date_naive() { p85.format("%H:%M") } else { p85.format("%a %H:%M") };
    format!("likely {}, by {late} at the latest", p50.format("%a %H:%M"))
}
