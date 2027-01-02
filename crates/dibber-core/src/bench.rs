//! Benchmarks: a fixed set of requests, run headless, to A/B a prompt, skill
//! or harness change (docs/BENCHMARKS.md).
//!
//! A suite is one TOML file of cases. Each case seeds a throwaway repo (a
//! fixture directory or a git URL + commit), files the request, lets Dibber
//! run it to done with every gate on `never`, then runs the case's checks
//! (shell commands that must exit 0) on the merged base. The numbers come
//! from `.dibber/metrics.jsonl` (bounces, escalations, tokens), the event
//! stream (turns) and the run transcripts (failed edits, peak context, which
//! tool filled it); minutes are wall clock. `--repeat` runs each case several
//! times and `compare` then goes by each case's median.
//!
//! `Provider::Scripted` replays a canned run built from the case's
//! `scripted_files`, so CI exercises the whole harness with no model.
//! Results are one JSONL line per case plus a markdown table; `compare`
//! turns two result files into per-metric deltas.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::mpsc::Receiver;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use chrono::Utc;
use serde::{Deserialize, Serialize};
use serde_json::json;

use crate::agent::AgentEvent;
use crate::ask::Reply;
use crate::autonomy::Gate;
use crate::config::{Compaction, DIBBER_DIR, EditMode, ProjectConfig, init_project};
use crate::escalation::Question;
use crate::events::{Command, Event};
use crate::git;
use crate::llm::{ChatResponse, Delta, Msg, Provider as ModelProvider, ScriptedProvider as S, ToolSpec, Usage};
use crate::metrics::{self, Transition};
use crate::orchestrator::{OrchestratorConfig, spawn};
use crate::retro::{self, median};
use crate::ticket::{Kind, Status, Ticket};
use crate::workflow::{HumanAction, Role};

// ---------------------------------------------------------------------------
// Suite
// ---------------------------------------------------------------------------

/// A benchmark suite: a named list of cases, loaded from TOML.
#[derive(Deserialize, Clone, Debug, PartialEq)]
pub struct Suite {
    #[serde(default)]
    pub name: String,
    #[serde(rename = "case", default)]
    pub cases: Vec<Case>,
    /// Where relative fixture paths start: the suite file's folder.
    #[serde(skip)]
    pub base: PathBuf,
}

/// What a case exercises.
#[derive(Deserialize, Clone, Copy, Debug, PartialEq, Eq, Default)]
#[serde(rename_all = "lowercase")]
pub enum CaseKind {
    /// File a request and run it to done and acceptance.
    #[default]
    Request,
    /// Run the project setup pass; the card it proposes must verify.
    Onboard,
    /// Ask the project chat a question (optionally after a request merged).
    Ask,
    /// File a request on an empty repo and run only the refiner's first
    /// round: its first question must be the stack question.
    Refine,
}

/// One benchmark case: a request to run and what to expect of it.
#[derive(Deserialize, Clone, Debug, PartialEq)]
pub struct Case {
    pub name: String,
    /// `request` (default), `onboard`, `ask` or `refine`.
    #[serde(default)]
    pub kind: CaseKind,
    /// The request text, as you would type it. For an `ask` case it is
    /// optional: when given, it runs to done first and the question follows.
    #[serde(default)]
    pub request: String,
    /// `ask`: the question put to the project chat.
    #[serde(default)]
    pub question: String,
    /// `ask`: substrings the answer must contain (case-insensitive).
    #[serde(default)]
    pub expect: Vec<String>,
    /// `onboard`: substrings the proposed checks must contain (one check each).
    #[serde(default)]
    pub expect_checks_contain: Vec<String>,
    /// GIVEN/WHEN/THEN lines the spec should carry (the tester walks them).
    #[serde(default)]
    pub scenarios: String,
    /// A fixture directory (relative to the suite file) or a git URL.
    #[serde(default)]
    pub seed: String,
    /// For a git URL: the commit to check out.
    #[serde(default)]
    pub commit: String,
    /// Shell commands that must all exit 0 on the merged base.
    #[serde(default)]
    pub checks: Vec<String>,
    /// Programs the checks need; the case is skipped when one is not on PATH.
    #[serde(default)]
    pub requires: Vec<String>,
    /// Turn budget per agent run (default: the project's).
    #[serde(default)]
    pub max_turns: Option<u32>,
    /// Wall-clock cap in minutes (default: the run's).
    #[serde(default)]
    pub max_minutes: Option<u64>,
    /// Only for `--provider scripted`: files the canned coder writes.
    #[serde(default)]
    pub scripted_files: BTreeMap<String, String>,
    /// Only for `--provider scripted`, `onboard`: the checks the canned onboarder proposes.
    #[serde(default)]
    pub scripted_checks: Vec<String>,
    /// Only for `--provider scripted`, `onboard`: its preview start command (empty: none).
    #[serde(default)]
    pub scripted_preview: String,
    /// Only for `--provider scripted`, `ask`: the canned answer and its sources.
    #[serde(default)]
    pub scripted_answer: String,
    #[serde(default)]
    pub scripted_sources: Vec<String>,
    /// Only for `--provider scripted`, `refine`: the options of the canned stack question.
    #[serde(default)]
    pub scripted_options: Vec<String>,
}

impl Suite {
    /// Parse a suite from TOML, rejecting one without cases.
    pub fn parse(text: &str) -> Result<Self> {
        let s: Suite = toml::from_str(text).context("parsing suite")?;
        if s.cases.is_empty() {
            bail!("suite has no [[case]]");
        }
        let mut seen = std::collections::HashSet::new();
        for c in &s.cases {
            if !seen.insert(&c.name) {
                bail!("duplicate case name {:?}", c.name);
            }
            match c.kind {
                CaseKind::Request if c.request.trim().is_empty() => bail!("case {:?} has no request", c.name),
                CaseKind::Refine if c.request.trim().is_empty() => bail!("refine case {:?} has no request", c.name),
                CaseKind::Ask if c.question.trim().is_empty() => bail!("ask case {:?} has no question", c.name),
                _ => {}
            }
        }
        Ok(s)
    }

    /// `arg` is a path, or a bare name meaning `bench/<name>.toml`.
    pub fn load(arg: &str) -> Result<Self> {
        let mut path = PathBuf::from(arg);
        if !path.exists() {
            path = Path::new("bench").join(format!("{arg}.toml"));
        }
        let text = std::fs::read_to_string(&path).with_context(|| format!("reading {}", path.display()))?;
        let mut s = Self::parse(&text)?;
        s.base = path.parent().map(Path::to_path_buf).unwrap_or_default();
        if s.name.is_empty() {
            s.name = path.file_stem().map(|n| n.to_string_lossy().to_string()).unwrap_or_default();
        }
        Ok(s)
    }
}

// ---------------------------------------------------------------------------
// Results
// ---------------------------------------------------------------------------

/// What one case did: outcome, cost and timing.
#[derive(Serialize, Deserialize, Clone, Debug, Default, PartialEq)]
pub struct CaseResult {
    pub suite: String,
    pub case: String,
    /// `scripted`, or the model the run used.
    pub model: String,
    pub pass: bool,
    pub skipped: bool,
    /// Why it did not pass, if it did not.
    #[serde(default)]
    pub note: String,
    /// Times work went back to the coder (review or CI send-backs).
    pub bounces: u32,
    pub turns: u32,
    pub tokens_in: u64,
    pub tokens_out: u64,
    pub tokens_cached: u64,
    pub minutes: f64,
    /// Times a ticket landed in needs-human.
    pub escalations: u32,
    /// Request cases: did the walkthrough pass every scenario (None: no walkthrough ran).
    #[serde(default)]
    pub walkthrough: Option<bool>,
    /// Onboard cases: checks proposed, how many verified, and whether a
    /// preview (run command) was proposed.
    #[serde(default)]
    pub checks_proposed: u32,
    #[serde(default)]
    pub checks_passed: u32,
    #[serde(default)]
    pub preview_proposed: bool,
    /// Refine cases: options the first question offered.
    #[serde(default)]
    pub options: u32,
    /// Ask cases: answer length (characters) and how many sources it cited.
    #[serde(default)]
    pub answer_len: u32,
    #[serde(default)]
    pub sources: u32,
    /// The coder's edit mode (`replace` or `hashline`), for A/B runs.
    #[serde(default)]
    pub edit_mode: String,
    /// `edit_file` calls that failed (no match, stale anchor...).
    #[serde(default)]
    pub edit_errors: u32,
    /// Which repeat of the case this is (1 for the first, `--repeat`).
    #[serde(default)]
    pub rep: u32,
    /// The largest prompt of any one agent turn: how full the context got.
    #[serde(default)]
    pub peak_prompt_tokens: u64,
    /// The tool whose output took the most context, with its share,
    /// e.g. `read_file 62%`.
    #[serde(default)]
    pub top_tool: String,
    /// The median first-turn prompt of the case's agent runs: the fixed
    /// prompt every turn carries.
    #[serde(default)]
    pub first_prompt_tokens: u64,
}

/// What `.dibber/metrics.jsonl` says about one run.
#[derive(Debug, Default, PartialEq)]
pub struct Aggregate {
    pub bounces: u32,
    pub escalations: u32,
    pub tokens_in: u64,
    pub tokens_out: u64,
    pub tokens_cached: u64,
    pub model: Option<String>,
}

/// Count what happened to tickets in a case from its transition log.
pub fn aggregate(log: &[Transition]) -> Aggregate {
    let mut a = Aggregate::default();
    for t in log {
        match t.to {
            Status::ChangesRequested => a.bounces += 1,
            Status::NeedsHuman => a.escalations += 1,
            _ => {}
        }
        a.tokens_in += t.tokens_in;
        a.tokens_out += t.tokens_out;
        a.tokens_cached += t.tokens_cached;
        if a.model.is_none() {
            a.model = t.model.clone();
        }
    }
    a
}

// ---------------------------------------------------------------------------
// Running
// ---------------------------------------------------------------------------

/// Which model a benchmark run uses.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Provider {
    /// The models in `~/.dibber/config.toml`.
    Configured,
    /// A canned run, no model.
    Scripted,
}

/// Settings for a benchmark run: provider, output folder and limits.
#[derive(Clone, Debug)]
pub struct Options {
    pub provider: Provider,
    pub out: PathBuf,
    /// Default wall-clock cap per case.
    pub max_minutes: u64,
    /// Override the project's `edit_mode` (`--edit-mode`), to A/B edit tools.
    pub edit_mode: Option<EditMode>,
    /// Override the project's `compaction` (`--compaction`).
    pub compaction: Option<Compaction>,
    /// Runs of each case (`--repeat`); one run of a real model is noisy.
    pub repeat: u32,
}

impl Default for Options {
    fn default() -> Self {
        Self {
            provider: Provider::Configured,
            out: PathBuf::from("bench/results"),
            max_minutes: 30,
            edit_mode: None,
            compaction: None,
            repeat: 1,
        }
    }
}

/// One scripted "model" shared by every role, in call order.
struct Shared(Arc<S>);
impl ModelProvider for Shared {
    fn chat(&self, m: &[Msg], t: &[ToolSpec], f: &mut dyn FnMut(Delta)) -> Result<ChatResponse> {
        self.0.chat(m, t, f)
    }
    fn model_name(&self) -> String {
        "scripted".into()
    }
}

const DEFAULT_SCENARIO: &str = "GIVEN the project WHEN the request is done THEN it works as asked";

/// The canned run: by kind, what the scripted "model" says, in call order.
fn script(case: &Case) -> Vec<ChatResponse> {
    match case.kind {
        CaseKind::Request => request_script(case),
        CaseKind::Onboard => {
            let mut args = json!({"checks": case.scripted_checks, "notes": "scripted: read the repo"});
            if !case.scripted_preview.is_empty() {
                args["preview"] = json!({"start": case.scripted_preview, "url": "http://localhost:{port}/"});
            }
            vec![S::call("propose_setup", args)]
        }
        CaseKind::Ask => {
            let mut v = if case.request.trim().is_empty() { vec![] } else { request_script(case) };
            v.push(S::call("answer", json!({"message": case.scripted_answer, "sources": case.scripted_sources})));
            v
        }
        CaseKind::Refine => {
            let q = json!({
                "question": "What should we build this with?",
                "why": "Everything else rests on the stack.",
                "options": case.scripted_options
            });
            vec![S::call("ask_user", json!({"questions": [q]}))]
        }
    }
}

/// A request's canned run: spec, the case's files, submit, approve, walkthrough.
fn request_script(case: &Case) -> Vec<ChatResponse> {
    let scenarios = if case.scenarios.trim().is_empty() { DEFAULT_SCENARIO } else { case.scenarios.trim() };
    let spec = json!({
        "user_story": format!("As a user, I want: {}", case.request),
        "scenarios": scenarios,
        "tickets": [{
            "title": case.name, "user_story": case.request, "goal": case.request,
            "bdd": scenarios, "size": "XS"
        }]
    });
    let mut v = vec![S::call("propose_spec", spec)];
    for (path, content) in &case.scripted_files {
        v.push(S::call("write_file", json!({"path": path, "content": content})));
    }
    v.push(S::call("submit_for_review", json!({"work_log": "scripted"})));
    v.push(S::call("approve", json!({"notes": "scripted", "summary": "Done."})));
    let answers: Vec<_> = (1..=crate::walkthrough::scenarios(scenarios).len().max(1))
        .map(|n| json!({"scenario": n.to_string(), "passed": true, "evidence": "scripted"}))
        .collect();
    v.push(S::call("submit_walkthrough", json!({"scenarios": answers, "summary": "Done."})));
    v
}

fn on_path(program: &str) -> bool {
    let Some(paths) = std::env::var_os("PATH") else { return false };
    std::env::split_paths(&paths)
        .any(|dir| ["", ".exe", ".cmd", ".bat"].iter().any(|ext| dir.join(format!("{program}{ext}")).is_file()))
}

fn copy_dir(from: &Path, to: &Path) -> Result<()> {
    std::fs::create_dir_all(to)?;
    for e in std::fs::read_dir(from)? {
        let e = e?;
        if e.file_name() == ".git" {
            continue;
        }
        let dest = to.join(e.file_name());
        if e.file_type()?.is_dir() {
            copy_dir(&e.path(), &dest)?;
        } else {
            std::fs::copy(e.path(), dest)?;
        }
    }
    Ok(())
}

/// A fresh repo on `main` holding the case's seed.
fn make_repo(suite: &Suite, case: &Case, dir: &Path) -> Result<()> {
    if dir.exists() {
        let _ = std::fs::remove_dir_all(dir);
    }
    let parent = dir.parent().context("no parent dir")?;
    std::fs::create_dir_all(parent)?;
    let name = dir.file_name().context("no dir name")?.to_string_lossy().to_string();
    if case.seed.contains("://") || case.seed.ends_with(".git") {
        git::git(parent, &["clone", "-q", &case.seed, &name])?;
        if !case.commit.is_empty() {
            git::git(dir, &["checkout", "-q", "-B", "main", &case.commit])?;
        }
    } else {
        std::fs::create_dir_all(dir)?;
        if !case.seed.is_empty() {
            copy_dir(&suite.base.join(&case.seed), dir)?;
        }
        git::git(dir, &["init", "-q", "-b", "main"])?;
    }
    for (k, v) in
        [("user.email", "dibber-bench@example.invalid"), ("user.name", "Dibber Bench"), ("core.autocrlf", "false")]
    {
        git::git(dir, &["config", k, v])?;
    }
    if !dir.join("README.md").exists() && git::git(dir, &["rev-parse", "--verify", "-q", "HEAD"]).is_err() {
        std::fs::write(dir.join("README.md"), "benchmark seed\n")?;
    }
    git::commit_all(dir, "benchmark seed")?;
    Ok(())
}

/// Run each check on the merged base; `Err(why)` names the first that failed.
fn run_checks(project: &ProjectConfig, repo: &Path, checks: &[String]) -> std::result::Result<(), String> {
    let sh = project.shell_prefix();
    for c in checks {
        let out = crate::proc::command(&sh[0])
            .args(&sh[1..])
            .arg(c)
            .current_dir(repo)
            .output()
            .map_err(|e| format!("check `{c}` could not start: {e}"))?;
        if !out.status.success() {
            let text = String::from_utf8_lossy(&[out.stdout, out.stderr].concat()).trim().to_string();
            let tail: String = text.chars().rev().take(300).collect::<Vec<_>>().into_iter().rev().collect();
            return Err(format!("check `{c}` failed: {tail}"));
        }
    }
    Ok(())
}

/// How a request's run ended.
struct Driven {
    /// Reached done, or acceptance with the walkthrough recorded.
    finished: bool,
    turns: u32,
    /// Why not, when it did not finish.
    why: String,
    /// The walkthrough passed every scenario (None: no walkthrough ran).
    walkthrough: Option<bool>,
}

/// Pump events until the request finishes (through its walkthrough), stalls or the
/// clock runs out.
fn drive(events: &Receiver<Event>, handle: &crate::orchestrator::Handle, limit: Duration) -> Driven {
    let deadline = Instant::now() + limit;
    let mut turns = 0;
    let mut answers = 0;
    let mut req: Option<Ticket> = None;
    let stop = |turns, why: String| Driven { finished: false, turns, why, walkthrough: None };
    loop {
        let left = deadline.saturating_duration_since(Instant::now());
        match events.recv_timeout(left) {
            Ok(Event::Snapshot(ts)) => req = ts.into_iter().find(|t| t.id() == "R-001").or(req),
            Ok(Event::TicketChanged(t)) if t.id() == "R-001" => req = Some(*t),
            Ok(Event::Agent { event: AgentEvent::Turn { .. }, .. }) => turns += 1,
            Ok(Event::Error(e)) => return stop(turns, format!("orchestrator error: {e}")),
            Ok(_) => {}
            Err(_) => return stop(turns, "timed out".into()),
        }
        let Some(r) = req.take() else { continue };
        let status = r.meta.status;
        let walkthrough = r.meta.walkthrough.as_ref().map(crate::ticket::WalkthroughSummary::all_passed);
        req = Some(r);
        match status {
            Status::Done => return Driven { finished: true, turns, why: String::new(), walkthrough },
            // At acceptance the walkthrough is still to come: wait for its card.
            Status::Acceptance if walkthrough.is_some() => {
                return Driven { finished: true, turns, why: String::new(), walkthrough };
            }
            Status::NeedsHuman | Status::Dismissed => return stop(turns, format!("request ended in {status}")),
            Status::AwaitingUser if answers < 3 => {
                answers += 1;
                let text = "Use your best judgment and do not ask further questions.".to_string();
                handle.send(Command::Human { ticket: "R-001".into(), action: HumanAction::Answer { text } });
                // The ticket still shows awaiting-user until the answer lands.
                if let Some(r) = req.as_mut() {
                    r.meta.status = Status::Refining;
                }
            }
            Status::AwaitingUser => return stop(turns, "kept asking questions".into()),
            _ => {}
        }
    }
}

/// Pump events until the refiner asks its first questions: (questions, turns, why not).
fn drive_refine(events: &Receiver<Event>, limit: Duration) -> (Vec<Question>, u32, String) {
    let deadline = Instant::now() + limit;
    let mut turns = 0;
    loop {
        let left = deadline.saturating_duration_since(Instant::now());
        let t = match events.recv_timeout(left) {
            Ok(Event::Snapshot(ts)) => ts.into_iter().find(|t| t.id() == "R-001"),
            Ok(Event::TicketChanged(t)) if t.id() == "R-001" => Some(*t),
            Ok(Event::Agent { event: AgentEvent::Turn { .. }, .. }) => {
                turns += 1;
                None
            }
            Ok(Event::Error(e)) => return (vec![], turns, format!("orchestrator error: {e}")),
            Ok(_) => None,
            Err(_) => return (vec![], turns, "timed out".into()),
        };
        let Some(t) = t else { continue };
        match t.meta.status {
            Status::AwaitingUser => return (t.meta.questions, turns, String::new()),
            Status::NeedsHuman | Status::Dismissed | Status::SpecReview => {
                return (vec![], turns, format!("the refiner did not ask a question (request is {})", t.meta.status));
            }
            _ => {}
        }
    }
}

/// True when `text` names a source: a URL or a date (a year, or `2025-03`).
fn cites_source(text: &str) -> bool {
    let low = text.to_lowercase();
    low.contains("http://")
        || low.contains("https://")
        || low.contains("www.")
        || low.as_bytes().windows(4).any(|w| w.iter().all(u8::is_ascii_digit) && (w[0] == b'2') && w[1] == b'0')
}

/// An option that hands the choice back: "your call", "you decide", ...
fn is_your_call(option: &str) -> bool {
    let low = option.to_lowercase();
    ["your call", "you decide", "you choose", "you pick", "up to you", "your choice", "no preference", "surprise me"]
        .iter()
        .any(|k| low.contains(k))
}

/// Judge the first round: the first question is about the stack, has 2-3 real
/// options plus a "your call" one, and cites a version source (a URL or date in
/// an option, or in the question's `why`). Simple checks on the question data.
fn judge_refine(questions: &[Question], r: &mut CaseResult) -> std::result::Result<(), String> {
    let q = questions.first().ok_or("no question was asked")?;
    r.options = q.options.len() as u32;
    let low = q.question.to_lowercase();
    let about_stack =
        ["stack", "framework", "language", "technolog", "built with", "built using"].iter().any(|k| low.contains(k))
            || (low.contains("build") && (low.contains(" with") || low.contains(" using")));
    if !about_stack {
        return Err(format!("the first question is not about the stack: {:?}", q.question));
    }
    let real: Vec<_> = q.options.iter().filter(|o| !is_your_call(o)).collect();
    if !(2..=3).contains(&real.len()) {
        return Err(format!("the stack question has {} real options (want 2-3): {:?}", real.len(), q.options));
    }
    if real.len() == q.options.len() {
        return Err(format!("no \"your call\" option: {:?}", q.options));
    }
    if !cites_source(&q.why) && !real.iter().any(|o| cites_source(o)) {
        return Err(format!("no option cites a version source (URL or date): {:?}", q.options));
    }
    Ok(())
}

/// Pump events until the setup run's proposal card appears: (card, turns, why not).
fn drive_onboard(events: &Receiver<Event>, limit: Duration) -> (Option<Ticket>, u32, String) {
    let deadline = Instant::now() + limit;
    let mut turns = 0;
    let is_card = |t: &Ticket| t.meta.kind == Kind::Proposal && t.meta.setup.is_some();
    loop {
        let left = deadline.saturating_duration_since(Instant::now());
        match events.recv_timeout(left) {
            Ok(Event::Snapshot(ts)) => {
                if let Some(t) = ts.into_iter().find(is_card) {
                    return (Some(t), turns, String::new());
                }
            }
            Ok(Event::TicketChanged(t)) if is_card(&t) => return (Some(*t), turns, String::new()),
            Ok(Event::Agent { event: AgentEvent::Turn { .. }, .. }) => turns += 1,
            Ok(Event::RunFinished { role: Role::Onboarder, outcome, .. }) if outcome != "propose_setup" => {
                return (None, turns, format!("the setup run ended without a proposal ({outcome})"));
            }
            Ok(Event::Error(e)) => return (None, turns, format!("orchestrator error: {e}")),
            Ok(_) => {}
            Err(_) => return (None, turns, "timed out".into()),
        }
    }
}

/// Pump events until the chat answers: (reply, why not).
fn drive_answer(events: &Receiver<Event>, limit: Duration) -> (Option<Reply>, String) {
    let deadline = Instant::now() + limit;
    loop {
        let left = deadline.saturating_duration_since(Instant::now());
        match events.recv_timeout(left) {
            Ok(Event::Answer(r)) => {
                return match r.error.clone() {
                    Some(e) => (None, format!("the chat did not answer: {e}")),
                    None => (Some(r), String::new()),
                };
            }
            Ok(Event::Error(e)) => return (None, format!("orchestrator error: {e}")),
            Ok(_) => {}
            Err(_) => return (None, "timed out".into()),
        }
    }
}

/// Judge the setup card: checks were proposed, every one verified, and any
/// `expect_checks_contain` substring is in some check. Fills the result's numbers.
fn judge_onboard(case: &Case, card: &Ticket, r: &mut CaseResult) -> std::result::Result<(), String> {
    let draft = card.meta.setup.as_ref().ok_or("the card has no setup")?;
    let body = card.section(crate::ticket::sections::SETUP).unwrap_or("");
    let passed = |c: &str| body.lines().any(|l| l.trim().starts_with("- \u{2713}") && l.contains(&format!("`{c}`")));
    r.checks_proposed = draft.checks.len() as u32;
    r.checks_passed = draft.checks.iter().filter(|c| passed(c)).count() as u32;
    r.preview_proposed = draft.preview.as_ref().is_some_and(|p| !p.start.is_empty() || !p.url.is_empty());
    if draft.checks.is_empty() {
        return Err("no checks were proposed".into());
    }
    if r.checks_passed != r.checks_proposed {
        let bad: Vec<_> = draft.checks.iter().filter(|c| !passed(c)).collect();
        return Err(format!("{} of {} checks did not pass: {bad:?}", bad.len(), draft.checks.len()));
    }
    for want in &case.expect_checks_contain {
        if !draft.checks.iter().any(|c| c.contains(want.as_str())) {
            return Err(format!("no proposed check contains {want:?}: {:?}", draft.checks));
        }
    }
    Ok(())
}

/// Judge the chat's answer: it cites a source and holds every `expect` substring.
fn judge_answer(case: &Case, reply: &Reply, r: &mut CaseResult) -> std::result::Result<(), String> {
    r.answer_len = reply.message.chars().count() as u32;
    r.sources = reply.sources.len() as u32;
    if reply.message.trim().is_empty() {
        return Err("the answer is empty".into());
    }
    if reply.sources.is_empty() {
        return Err("the answer cites no source".into());
    }
    let low = reply.message.to_lowercase();
    match case.expect.iter().find(|e| !low.contains(&e.to_lowercase())) {
        Some(missing) => Err(format!("the answer does not mention {missing:?}: {}", reply.message.trim())),
        None => Ok(()),
    }
}

/// Run one case end to end in a scratch repo and record the result.
pub fn run_case(suite: &Suite, case: &Case, opts: &Options) -> CaseResult {
    let mut r = CaseResult {
        suite: suite.name.clone(),
        case: case.name.clone(),
        model: if opts.provider == Provider::Scripted { "scripted".into() } else { String::new() },
        ..Default::default()
    };
    if let Some(missing) = case.requires.iter().find(|p| !on_path(p)) {
        r.skipped = true;
        r.note = format!("skipped: `{missing}` not found");
        return r;
    }
    if let Err(e) = run_case_inner(suite, case, opts, &mut r) {
        r.pass = false;
        r.note = format!("{e:#}");
    }
    r
}

fn run_case_inner(suite: &Suite, case: &Case, opts: &Options, r: &mut CaseResult) -> Result<()> {
    // Unique per run: cases (and parallel tests) with the same name must not
    // share a work folder.
    static RUNS: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
    let n = RUNS.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let work = std::env::temp_dir().join(format!("dibber-bench-{}-{n}", std::process::id())).join(&case.name);
    let repo = work.join("repo");
    make_repo(suite, case, &repo)?;
    let mut cfg = match opts.provider {
        Provider::Configured => OrchestratorConfig::from_disk(&repo)?,
        Provider::Scripted => {
            init_project(&repo)?;
            let model = Arc::new(S::new(script(case)));
            OrchestratorConfig {
                repo: repo.clone(),
                project: ProjectConfig::load(&repo)?,
                worktrees_dir: PathBuf::new(),
                providers: Arc::new(move |_| Ok(Box::new(Shared(model.clone())) as Box<dyn ModelProvider>)),
                code_host: Arc::new(crate::github::GhCli),
                reloadable: false,
                secret_vars: Default::default(),
                onboard: false,
                assets: None,
            }
        }
    };
    cfg.onboard = false;
    cfg.worktrees_dir = work.join("worktrees");
    cfg.project.autonomy.spec_review = Gate::Never;
    cfg.project.autonomy.merge_review = Gate::Never;
    cfg.project.autonomy.acceptance = Gate::Never;
    if let Some(n) = case.max_turns {
        cfg.project.max_agent_turns = n;
    }
    if let Some(m) = opts.edit_mode {
        cfg.project.edit_mode = m;
    }
    if let Some(c) = opts.compaction {
        cfg.project.compaction = c;
    }
    r.edit_mode = cfg.project.edit_mode.as_str().into();
    git::commit_path(&repo, DIBBER_DIR, "init dibber")?;
    let project = cfg.project.clone();

    let limit = Duration::from_secs(60 * case.max_minutes.unwrap_or(opts.max_minutes));
    let start = Instant::now();
    let (handle, events, thread) = spawn(cfg)?;
    let mut turns = 0;
    let mut extra = Usage::default();
    // Ok = the case's own verdict; Err = why it did not pass.
    let mut verdict: std::result::Result<(), String> = Ok(());
    let mut ran_request = false;
    let has_request = !case.request.trim().is_empty();
    if case.kind == CaseKind::Refine {
        handle.send(Command::NewRequest { title: case.name.clone(), text: case.request.clone() });
        let (qs, t, why) = drive_refine(&events, limit);
        turns += t;
        verdict = if qs.is_empty() { Err(why) } else { judge_refine(&qs, r) };
    } else if case.kind == CaseKind::Request || (case.kind == CaseKind::Ask && has_request) {
        handle.send(Command::NewRequest { title: case.name.clone(), text: case.request.clone() });
        let d = drive(&events, &handle, limit);
        turns += d.turns;
        r.walkthrough = d.walkthrough;
        ran_request = d.finished;
        if !d.finished {
            verdict = Err(d.why);
        }
    }
    if verdict.is_ok() {
        match case.kind {
            CaseKind::Request | CaseKind::Refine => {}
            CaseKind::Onboard => {
                handle.send(Command::RunOnboarding);
                let (card, t, why) = drive_onboard(&events, limit.saturating_sub(start.elapsed()));
                turns += t;
                verdict = match card {
                    Some(card) => judge_onboard(case, &card, r),
                    None => Err(why),
                };
            }
            CaseKind::Ask => {
                handle.send(Command::Ask { question: case.question.clone(), history: vec![] });
                let (reply, why) = drive_answer(&events, limit.saturating_sub(start.elapsed()));
                verdict = match reply {
                    Some(reply) => {
                        turns += reply.turns;
                        extra = Usage {
                            prompt_tokens: reply.tokens_in,
                            completion_tokens: reply.tokens_out,
                            cached_tokens: reply.tokens_cached,
                        };
                        judge_answer(case, &reply, r)
                    }
                    None => Err(why),
                };
            }
        }
    }
    if verdict.is_ok() {
        handle.send(Command::Shutdown);
        let _ = thread.join();
    } else {
        handle.send(Command::StopNow);
        handle.send(Command::Shutdown);
    }
    // Hundredths: plenty for a report, and it survives the JSON round trip exactly.
    r.minutes = (start.elapsed().as_secs_f64() / 60.0 * 100.0).round() / 100.0;
    r.turns = turns;

    let a = aggregate(&metrics::load(&repo)?);
    r.bounces = a.bounces;
    r.escalations = a.escalations;
    r.tokens_in = a.tokens_in + extra.prompt_tokens;
    r.tokens_out = a.tokens_out + extra.completion_tokens;
    r.tokens_cached = a.tokens_cached + extra.cached_tokens;
    read_transcripts(&repo.join(DIBBER_DIR).join("runs"), r);
    if r.model.is_empty() {
        r.model = a.model.unwrap_or_default();
    }
    if let Err(why) = verdict {
        r.note = why;
        return Ok(());
    }
    let checks = if ran_request { &case.checks[..] } else { &[] };
    match run_checks(&project, &repo, checks) {
        Ok(()) => r.pass = true,
        Err(e) => r.note = e,
    }
    if r.pass {
        let _ = std::fs::remove_dir_all(&work);
    }
    Ok(())
}

/// Run the whole suite and write the results; returns the JSONL path.
pub fn run_suite(suite: &Suite, opts: &Options) -> Result<(PathBuf, Vec<CaseResult>)> {
    let mut results = vec![];
    let reps = opts.repeat.max(1);
    for case in &suite.cases {
        for rep in 1..=reps {
            let label = if reps > 1 { format!("{} ({rep} of {reps})", case.name) } else { case.name.clone() };
            eprintln!("bench: {label} ...");
            let mut r = run_case(suite, case, opts);
            r.rep = rep;
            eprintln!(
                "bench: {label} -> {}",
                if r.skipped {
                    "skipped"
                } else if r.pass {
                    "pass"
                } else {
                    "FAIL"
                }
            );
            let skipped = r.skipped;
            results.push(r);
            if skipped {
                break; // a missing tool won't appear on the next try
            }
        }
    }
    std::fs::create_dir_all(&opts.out)?;
    let stamp = Utc::now().format("%Y%m%d-%H%M%S");
    let path = opts.out.join(format!("{}-{stamp}.jsonl", suite.name));
    let lines: Vec<String> = results.iter().map(serde_json::to_string).collect::<Result<_, _>>()?;
    std::fs::write(&path, lines.join("\n") + "\n")?;
    std::fs::write(path.with_extension("md"), summary(&results))?;
    Ok((path, results))
}

// ---------------------------------------------------------------------------
// Reports
// ---------------------------------------------------------------------------

/// A short text summary of a set of results: one row per run, then the
/// headline numbers, then each case's median when cases ran more than once.
pub fn summary(rs: &[CaseResult]) -> String {
    let repeated = rs.iter().any(|r| r.rep > 1);
    let mut s = String::from(
        "| case | pass | walkthrough | bounces | turns | tokens in | tokens out | cached | peak context | top tool | minutes | escalations | notes |\n\
         |---|---|---|---|---|---|---|---|---|---|---|---|---|\n",
    );
    for r in rs {
        let pass = if r.skipped {
            "skipped"
        } else if r.pass {
            "yes"
        } else {
            "NO"
        };
        let walkthrough = match r.walkthrough {
            Some(true) => "yes",
            Some(false) => "NO",
            None => "-",
        };
        let mut notes = vec![];
        if r.checks_proposed > 0 {
            notes.push(format!(
                "checks {}/{} passed{}",
                r.checks_passed,
                r.checks_proposed,
                if r.preview_proposed { ", preview proposed" } else { "" }
            ));
        }
        if r.options > 0 {
            notes.push(format!("{} options", r.options));
        }
        if r.edit_errors > 0 {
            notes.push(format!("{} failed edits", r.edit_errors));
        }
        if r.answer_len > 0 {
            notes.push(format!("answer {} chars, {} sources", r.answer_len, r.sources));
        }
        let case = if repeated { format!("{} #{}", r.case, r.rep) } else { r.case.clone() };
        s += &format!(
            "| {} | {} | {} | {} | {} | {} | {} | {} | {} | {} | {:.1} | {} | {} |\n",
            case,
            pass,
            walkthrough,
            r.bounces,
            r.turns,
            r.tokens_in,
            r.tokens_out,
            r.tokens_cached,
            r.peak_prompt_tokens,
            r.top_tool,
            r.minutes,
            r.escalations,
            notes.join("; ")
        );
    }
    let k = kpis(rs);
    s += &format!(
        "\nPass rate: {}/{}\nTokens per passed run: {}\nMinutes per passed run: {}\nPrompt cache hits: {:.0}%\n",
        k.passed,
        k.ran,
        k.tokens_per_pass.map_or("none passed".into(), |t| format!("{t:.0}")),
        k.minutes_per_pass.map_or("none passed".into(), |m| format!("{m:.1}")),
        k.cache_hit_pct,
    );
    if repeated {
        s += "\nMedian per case, with the range across runs:\n\n\
              | case | passed | turns | tokens in | first prompt | peak context | minutes |\n|---|---|---|---|---|---|---|\n";
        for (case, runs) in by_case(rs) {
            let spread = |f: fn(&CaseResult) -> f64| {
                let v: Vec<f64> = runs.iter().map(|r| f(r)).collect();
                let (lo, hi) = (v.iter().copied().fold(f64::MAX, f64::min), v.iter().copied().fold(0.0, f64::max));
                format!("{} ({}-{})", trim(median(v)), trim(lo), trim(hi))
            };
            s += &format!(
                "| {case} | {}/{} | {} | {} | {} | {} | {} |\n",
                runs.iter().filter(|r| r.pass).count(),
                runs.len(),
                spread(|r| r.turns.into()),
                spread(|r| r.tokens_in as f64),
                spread(|r| r.first_prompt_tokens as f64),
                spread(|r| r.peak_prompt_tokens as f64),
                spread(|r| r.minutes),
            );
        }
    }
    s
}

/// A number without a pointless `.0`.
fn trim(x: f64) -> String {
    if x.fract() == 0.0 { format!("{x:.0}") } else { format!("{x:.1}") }
}

/// The headline numbers of a set of results. Cost per passed run charges
/// failed runs to the passes, so a change that saves tokens by failing more
/// doesn't look like a win.
#[derive(Debug, PartialEq)]
pub struct Kpis {
    pub ran: usize,
    pub passed: usize,
    pub tokens_per_pass: Option<f64>,
    pub minutes_per_pass: Option<f64>,
    pub cache_hit_pct: f64,
}

pub fn kpis(rs: &[CaseResult]) -> Kpis {
    let ran: Vec<&CaseResult> = rs.iter().filter(|r| !r.skipped).collect();
    let passed = ran.iter().filter(|r| r.pass).count();
    let tokens: u64 = ran.iter().map(|r| r.tokens_in + r.tokens_out).sum();
    let minutes: f64 = ran.iter().map(|r| r.minutes).sum();
    let tokens_in: u64 = ran.iter().map(|r| r.tokens_in).sum();
    let cached: u64 = ran.iter().map(|r| r.tokens_cached).sum();
    let per_pass = |x: f64| (passed > 0).then(|| x / passed as f64);
    Kpis {
        ran: ran.len(),
        passed,
        tokens_per_pass: per_pass(tokens as f64),
        minutes_per_pass: per_pass(minutes),
        cache_hit_pct: if tokens_in == 0 { 0.0 } else { cached as f64 * 100.0 / tokens_in as f64 },
    }
}

/// The runs that weren't skipped, grouped by case, in the order cases first appear.
fn by_case(rs: &[CaseResult]) -> Vec<(String, Vec<&CaseResult>)> {
    let mut out: Vec<(String, Vec<&CaseResult>)> = vec![];
    for r in rs.iter().filter(|r| !r.skipped) {
        match out.iter_mut().find(|(c, _)| *c == r.case) {
            Some((_, v)) => v.push(r),
            None => out.push((r.case.clone(), vec![r])),
        }
    }
    out
}

/// What the run transcripts under `runs` say: failed edits, the fullest
/// context of any turn, and the tool whose output took the most room.
fn read_transcripts(runs: &Path, r: &mut CaseResult) {
    let mut by_tool: BTreeMap<String, u64> = BTreeMap::new();
    let mut firsts = vec![];
    for run in retro::load_runs(runs, None) {
        if run.first_prompt_tokens > 0 {
            firsts.push(run.first_prompt_tokens as f64);
        }
        r.edit_errors += run.edit_errors;
        r.peak_prompt_tokens = r.peak_prompt_tokens.max(run.peak_prompt_tokens);
        for (tool, chars) in run.context_by_tool {
            *by_tool.entry(tool).or_default() += chars;
        }
    }
    r.first_prompt_tokens = median(firsts) as u64;
    let total: u64 = by_tool.values().sum();
    if let Some((tool, chars)) = by_tool.iter().max_by_key(|(_, c)| **c).filter(|_| total > 0) {
        r.top_tool = format!("{tool} {:.0}%", *chars as f64 * 100.0 / total as f64);
    }
}

/// Read results saved by an earlier run.
pub fn load_results(path: &Path) -> Result<Vec<CaseResult>> {
    let text = std::fs::read_to_string(path).with_context(|| format!("reading {}", path.display()))?;
    text.lines().filter(|l| !l.trim().is_empty()).map(|l| Ok(serde_json::from_str(l)?)).collect()
}

/// How one metric moved between two runs of a case.
#[derive(Debug, PartialEq)]
pub struct MetricDelta {
    /// A case name, or `(all)` for the totals.
    pub case: String,
    pub metric: &'static str,
    pub a: f64,
    pub b: f64,
}

impl MetricDelta {
    /// The change from the first run to the second (`b - a`).
    pub fn change(&self) -> f64 {
        self.b - self.a
    }
}

const METRICS: [&str; 12] = [
    "pass",
    "walkthrough",
    "bounces",
    "turns",
    "tokens_in",
    "tokens_out",
    "tokens_cached",
    "peak_prompt_tokens",
    "first_prompt_tokens",
    "minutes",
    "escalations",
    "edit_errors",
];

fn metrics_of(r: &CaseResult) -> [f64; 12] {
    [
        f64::from(u8::from(r.pass)),
        f64::from(u8::from(r.walkthrough == Some(true))),
        r.bounces.into(),
        r.turns.into(),
        r.tokens_in as f64,
        r.tokens_out as f64,
        r.tokens_cached as f64,
        r.peak_prompt_tokens as f64,
        r.first_prompt_tokens as f64,
        r.minutes,
        r.escalations.into(),
        r.edit_errors.into(),
    ]
}

/// One case's metrics over its runs: the median of each, except pass and
/// walkthrough, which are the share of runs that passed.
fn case_metrics(runs: &[&CaseResult]) -> [f64; 12] {
    let all: Vec<[f64; 12]> = runs.iter().map(|r| metrics_of(r)).collect();
    std::array::from_fn(|i| {
        let v: Vec<f64> = all.iter().map(|m| m[i]).collect();
        if i < 2 { v.iter().sum::<f64>() / v.len() as f64 } else { median(v) }
    })
}

/// Per-metric changes from `a` to `b` for cases in both (changed ones only),
/// then the totals over those cases (pass is the pass count), then the
/// headline numbers. A case run several times counts by its median.
pub fn compare(a: &[CaseResult], b: &[CaseResult]) -> Vec<MetricDelta> {
    let mut out = vec![];
    let mut totals = [(0.0, 0.0); 12];
    let b_cases = by_case(b);
    for (case, ra) in by_case(a) {
        let Some((_, rb)) = b_cases.iter().find(|(c, _)| *c == case) else { continue };
        let (x, y) = (case_metrics(&ra), case_metrics(rb));
        for i in 0..METRICS.len() {
            if x[i] != y[i] {
                out.push(MetricDelta { case: case.clone(), metric: METRICS[i], a: x[i], b: y[i] });
            }
            totals[i].0 += x[i];
            totals[i].1 += y[i];
        }
    }
    out.extend(METRICS.iter().zip(totals).map(|(metric, (a, b))| MetricDelta { case: "(all)".into(), metric, a, b }));
    let (ka, kb) = (kpis(a), kpis(b));
    let pass_rate = |k: &Kpis| if k.ran == 0 { 0.0 } else { k.passed as f64 * 100.0 / k.ran as f64 };
    let none = f64::NAN; // no run passed: nothing to divide by
    for (metric, x, y) in [
        ("pass_rate_pct", pass_rate(&ka), pass_rate(&kb)),
        ("tokens_per_pass", ka.tokens_per_pass.unwrap_or(none), kb.tokens_per_pass.unwrap_or(none)),
        ("minutes_per_pass", ka.minutes_per_pass.unwrap_or(none), kb.minutes_per_pass.unwrap_or(none)),
        ("cache_hit_pct", ka.cache_hit_pct, kb.cache_hit_pct),
    ] {
        out.push(MetricDelta { case: "(headline)".into(), metric, a: x, b: y });
    }
    out
}

/// A text report comparing two result sets, case by case.
pub fn compare_report(a: &[CaseResult], b: &[CaseResult]) -> String {
    let mut s = String::from("| case | metric | a | b | change |\n|---|---|---|---|---|\n");
    for d in compare(a, b) {
        s += &format!("| {} | {} | {:.1} | {:.1} | {:+.1} |\n", d.case, d.metric, d.a, d.b, d.change());
    }
    s
}

// ---------------------------------------------------------------------------
// Command line
// ---------------------------------------------------------------------------

/// `dibber --bench <suite> [--out dir] [--provider scripted|configured]
/// [--max-minutes n] [--repeat n] [--edit-mode replace|hashline] [--compaction summary|elide]`
/// or `dibber --compare <a.jsonl> <b.jsonl>`.
/// None when `args` is neither; otherwise the process exit code.
pub fn cli(args: &[String]) -> Option<i32> {
    let has = |f: &str| args.iter().any(|a| a == f);
    let after = |f: &str, n: usize| -> Option<Vec<&String>> {
        let i = args.iter().position(|a| a == f)?;
        args.get(i + 1..i + 1 + n).map(|s| s.iter().collect())
    };
    if !has("--bench") && !has("--compare") {
        return None;
    }
    let result = (|| -> Result<i32> {
        if has("--compare") {
            let Some(p) = after("--compare", 2) else { bail!("usage: --compare <a.jsonl> <b.jsonl>") };
            print!("{}", compare_report(&load_results(Path::new(p[0]))?, &load_results(Path::new(p[1]))?));
            return Ok(0);
        }
        let Some(name) = after("--bench", 1) else { bail!("usage: --bench <suite> [--out dir]") };
        let mut opts = Options::default();
        if let Some(o) = after("--out", 1) {
            opts.out = PathBuf::from(o[0]);
        }
        if let Some(m) = after("--max-minutes", 1) {
            opts.max_minutes = m[0].parse().context("--max-minutes")?;
        }
        if let Some(n) = after("--repeat", 1) {
            opts.repeat = n[0].parse().context("--repeat")?;
            if opts.repeat == 0 {
                bail!("--repeat must be at least 1");
            }
        }
        if let Some(m) = after("--edit-mode", 1) {
            opts.edit_mode = Some(match m[0].as_str() {
                "replace" => EditMode::Replace,
                "hashline" => EditMode::Hashline,
                other => bail!("unknown edit mode {other:?} (replace or hashline)"),
            });
        }
        if let Some(c) = after("--compaction", 1) {
            opts.compaction = Some(match c[0].as_str() {
                "summary" => Compaction::Summary,
                "elide" => Compaction::Elide,
                other => bail!("unknown compaction {other:?} (summary or elide)"),
            });
        }
        if let Some(p) = after("--provider", 1) {
            opts.provider = match p[0].as_str() {
                "scripted" => Provider::Scripted,
                "configured" => Provider::Configured,
                other => bail!("unknown provider {other:?} (scripted or configured)"),
            };
        }
        let (path, results) = run_suite(&Suite::load(name[0])?, &opts)?;
        print!("{}", summary(&results));
        println!("results: {}", path.display());
        Ok(i32::from(results.iter().any(|r| !r.skipped && !r.pass)))
    })();
    Some(result.unwrap_or_else(|e| {
        eprintln!("dibber: {e:#}");
        2
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_failed_edits_peak_context_and_top_tool_from_transcripts() {
        let runs = std::env::temp_dir().join(format!("dibber-bench-edits-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&runs);
        std::fs::create_dir_all(runs.join("T-001")).unwrap();
        // The transcript's own format: every event wrapped as {"at", "event"}.
        let lines = [
            json!({"type":"started","system_prompt":"s","input":"i"}),
            json!({"type":"usage","prompt_tokens":900,"completion_tokens":5}),
            json!({"type":"tool_output","name":"edit_file","output":"error: old_text not found"}),
            json!({"type":"tool_output","name":"edit_file","output":"edited"}),
            json!({"type":"tool_output","name":"read_file","output":"x".repeat(200)}),
            json!({"type":"usage","prompt_tokens":4_000,"completion_tokens":5}),
            json!({"type":"tool_output","name":"edit_file","output":"error: nothing was changed: line 3 changed"}),
        ];
        let text: Vec<String> = lines.iter().map(|e| json!({"at": "x", "event": e}).to_string()).collect();
        std::fs::write(runs.join("T-001").join("20261204-101500-coder.jsonl"), text.join("\n")).unwrap();
        let mut r = CaseResult::default();
        read_transcripts(&runs, &mut r);
        assert_eq!((r.edit_errors, r.peak_prompt_tokens, r.first_prompt_tokens), (2, 4_000, 900));
        assert!(r.top_tool.starts_with("read_file "), "{}", r.top_tool);
        let mut none = CaseResult::default();
        read_transcripts(&runs.join("missing"), &mut none);
        assert_eq!(none, CaseResult::default());
        let _ = std::fs::remove_dir_all(&runs);
    }
    use crate::ticket::Kind;

    const SUITE: &str = r#"
name = "t"
[[case]]
name = "a"
request = "do a"
checks = ["true"]
[case.scripted_files]
"x.txt" = "x\n"
[[case]]
name = "b"
request = "do b"
requires = ["definitely-not-a-program"]
"#;

    fn t(to: Status, tin: u64, tout: u64) -> Transition {
        Transition {
            ticket: "T-001".into(),
            kind: Kind::Task,
            size: None,
            from: None,
            to,
            at: Utc::now(),
            actor: "agent:coder".into(),
            model: Some("m".into()),
            tokens_in: tin,
            tokens_out: tout,
            tokens_cached: tin / 2,
        }
    }

    #[test]
    fn parses_suite() {
        let s = Suite::parse(SUITE).unwrap();
        assert_eq!(s.cases.len(), 2);
        assert_eq!(s.cases[0].scripted_files["x.txt"], "x\n");
        assert_eq!(s.cases[1].requires, ["definitely-not-a-program"]);
        assert!(Suite::parse("name = \"e\"").is_err());
        assert!(Suite::parse("[[case]]\nname='a'\nrequest='r'\n[[case]]\nname='a'\nrequest='r'").is_err());
    }

    #[test]
    fn shipped_suite_parses() {
        let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../bench");
        let s = Suite::load(dir.join("smoke.toml").to_str().unwrap()).unwrap();
        assert!(s.cases.len() >= 2);
        for c in &s.cases {
            assert!(c.seed.is_empty() || s.base.join(&c.seed).is_dir(), "{}", c.name);
        }
    }

    /// The suite CI runs (`dibber --bench smoke --provider scripted`) passes.
    #[test]
    fn shipped_suite_passes_scripted() {
        let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../bench/smoke.toml");
        let suite = Suite::load(path.to_str().unwrap()).unwrap();
        let out = std::env::temp_dir().join(format!("dibber-bench-ship-{}", std::process::id()));
        let opts = Options {
            provider: Provider::Scripted,
            out: out.clone(),
            max_minutes: 2,
            edit_mode: None,
            compaction: None,
            repeat: 1,
        };
        let (_, results) = run_suite(&suite, &opts).unwrap();
        let _ = std::fs::remove_dir_all(out);
        assert!(results.iter().all(|r| r.pass), "{results:#?}");
    }

    /// The onboarding and chat suite CI runs passes with the scripted provider.
    #[test]
    fn shipped_onboard_suite_passes_scripted() {
        let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../bench/onboard.toml");
        let suite = Suite::load(path.to_str().unwrap()).unwrap();
        assert_eq!(suite.cases.iter().filter(|c| c.kind == CaseKind::Onboard).count(), 1);
        assert_eq!(suite.cases.iter().filter(|c| c.kind == CaseKind::Ask).count(), 2);
        let out = std::env::temp_dir().join(format!("dibber-bench-onb-{}", std::process::id()));
        let opts = Options {
            provider: Provider::Scripted,
            out: out.clone(),
            max_minutes: 2,
            edit_mode: None,
            compaction: None,
            repeat: 1,
        };
        let (_, results) = run_suite(&suite, &opts).unwrap();
        let _ = std::fs::remove_dir_all(out);
        assert!(results.iter().all(|r| r.pass || r.skipped), "{results:#?}");
        let onboard = results.iter().find(|r| r.case == "onboard-shell-app").unwrap();
        assert!(onboard.skipped || (onboard.checks_proposed == 1 && onboard.checks_passed == 1), "{onboard:?}");
        let ask = results.iter().find(|r| r.case == "ask-which-tests-exist").unwrap();
        assert!(ask.skipped || (ask.sources == 1 && ask.answer_len > 0 && ask.turns >= 1), "{ask:?}");
    }

    #[test]
    fn parses_new_kinds_and_rejects_incomplete_cases() {
        let s = Suite::parse(
            "[[case]]\nname='o'\nkind='onboard'\nexpect_checks_contain=['test']\n\
             [[case]]\nname='q'\nkind='ask'\nquestion='why?'\nexpect=['x']",
        )
        .unwrap();
        assert_eq!((s.cases[0].kind, s.cases[1].kind), (CaseKind::Onboard, CaseKind::Ask));
        assert!(Suite::parse("[[case]]\nname='q'\nkind='ask'").is_err());
        assert!(Suite::parse("[[case]]\nname='r'").is_err());
        assert!(Suite::parse("[[case]]\nname='r'\nkind='nope'\nrequest='x'").is_err());
    }

    #[test]
    fn judges_answers() {
        let case =
            Suite::parse("[[case]]\nname='q'\nkind='ask'\nquestion='?'\nexpect=['Shout']").unwrap().cases.remove(0);
        let mut r = CaseResult::default();
        let reply = Reply { message: "It can SHOUT.".into(), sources: vec!["lib.sh".into()], ..Reply::default() };
        assert!(judge_answer(&case, &reply, &mut r).is_ok());
        assert_eq!((r.answer_len, r.sources), (13, 1));
        let no_source = Reply { sources: vec![], ..reply.clone() };
        assert!(judge_answer(&case, &no_source, &mut r).unwrap_err().contains("source"));
        let off = Reply { message: "No idea.".into(), ..reply };
        assert!(judge_answer(&case, &off, &mut r).unwrap_err().contains("Shout"));
    }

    fn q(question: &str, why: &str, options: &[&str]) -> Question {
        Question {
            question: question.into(),
            why: why.into(),
            options: options.iter().map(|s| s.to_string()).collect(),
        }
    }

    #[test]
    fn judges_the_stack_question() {
        let mut r = CaseResult::default();
        let good = q(
            "What should we build this with?",
            "",
            &["Vite 7 (https://vite.dev, Dec 2026)", "Plain JS (MDN, 2026-12)", "Your call"],
        );
        assert!(judge_refine(&[good], &mut r).is_ok());
        assert_eq!(r.options, 3);
        // The source may sit in the question's why instead.
        let why = q("Which stack?", "Versions from https://vite.dev", &["Vite", "Plain JS", "You decide"]);
        assert!(judge_refine(&[why], &mut r).is_ok());
        let err = |qs: Vec<Question>| judge_refine(&qs, &mut CaseResult::default()).unwrap_err();
        assert!(err(vec![]).contains("no question"));
        assert!(err(vec![q("Should it have sound?", "", &["Yes", "No"])]).contains("not about the stack"));
        assert!(
            err(vec![q("Which stack?", "", &["A 2026", "B 2026", "C 2026", "D 2026", "Your call"])]).contains("2-3")
        );
        assert!(err(vec![q("Which stack?", "", &["A 2026", "B 2026"])]).contains("your call"));
        assert!(err(vec![q("Which stack?", "", &["A", "B", "Your call"])]).contains("version source"));
        let built = q("What should we build the game with?", "", &["A 2026", "B", "Your call"]);
        assert!(judge_refine(&[built], &mut r).is_ok());
    }

    #[test]
    fn shipped_new_project_suite_passes_scripted() {
        let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../bench/new-project.toml");
        let suite = Suite::load(path.to_str().unwrap()).unwrap();
        assert_eq!(suite.cases[0].kind, CaseKind::Refine);
        let out = std::env::temp_dir().join(format!("dibber-bench-np-{}", std::process::id()));
        let opts = Options {
            provider: Provider::Scripted,
            out: out.clone(),
            max_minutes: 2,
            edit_mode: None,
            compaction: None,
            repeat: 1,
        };
        let (_, results) = run_suite(&suite, &opts).unwrap();
        let _ = std::fs::remove_dir_all(out);
        assert!(results.iter().all(|r| r.pass), "{results:#?}");
        assert_eq!(results[0].options, 3);
        assert!(results[0].turns >= 1, "{:?}", results[0]);
    }

    #[test]
    fn judges_the_setup_card() {
        use crate::onboarding::{Ran, SetupDraft, Verdict};
        let project = ProjectConfig::default();
        let repo = std::env::temp_dir().join(format!("dibber-bench-card-{}", std::process::id()));
        let draft = SetupDraft { checks: vec!["sh test.sh".into(), "sh lint.sh".into()], ..Default::default() };
        let ran = |second| {
            vec![
                Ran { command: "sh test.sh".into(), what: "check", verdict: Verdict::Passed, tail: String::new() },
                Ran { command: "sh lint.sh".into(), what: "check", verdict: second, tail: String::new() },
            ]
        };
        let case =
            Suite::parse("[[case]]\nname='o'\nkind='onboard'\nexpect_checks_contain=['lint']").unwrap().cases.remove(0);
        let mut r = CaseResult::default();
        let card = crate::onboarding::card(&repo, "P-001".into(), &project, &draft, &ran(Verdict::Passed));
        assert!(judge_onboard(&case, &card, &mut r).is_ok(), "{r:?}");
        assert_eq!((r.checks_proposed, r.checks_passed, r.preview_proposed), (2, 2, false));
        let card = crate::onboarding::card(&repo, "P-001".into(), &project, &draft, &ran(Verdict::Failed));
        let err = judge_onboard(&case, &card, &mut r).unwrap_err();
        assert!(err.contains("1 of 2") && r.checks_passed == 1, "{err}");
        let case = Suite::parse("[[case]]\nname='o'\nkind='onboard'\nexpect_checks_contain=['cargo']")
            .unwrap()
            .cases
            .remove(0);
        let card = crate::onboarding::card(&repo, "P-001".into(), &project, &draft, &ran(Verdict::Passed));
        assert!(judge_onboard(&case, &card, &mut r).unwrap_err().contains("cargo"));
    }

    #[test]
    fn scripted_ask_after_a_request_end_to_end() {
        let s = Suite::parse(
            r#"
[[case]]
name = "ask-after"
kind = "ask"
request = "Add x.txt"
scenarios = "GIVEN the repo WHEN I read x.txt THEN it says x\nGIVEN x.txt WHEN I grep THEN it matches"
question = "What is in x.txt?"
expect = ["x"]
scripted_answer = "It holds x."
scripted_sources = ["x.txt"]
[case.scripted_files]
"x.txt" = "x\n"
"#,
        )
        .unwrap();
        let opts = Options {
            provider: Provider::Scripted,
            out: std::env::temp_dir(),
            max_minutes: 1,
            edit_mode: None,
            compaction: None,
            repeat: 1,
        };
        let r = run_case(&s, &s.cases[0], &opts);
        assert!(r.pass, "{r:?}");
        assert_eq!(r.walkthrough, Some(true), "the walkthrough ran through both scenarios: {r:?}");
        assert_eq!(r.sources, 1);
        assert!(summary(&[r]).contains("| yes |"));
    }

    #[test]
    fn aggregates_metrics() {
        let log = vec![
            t(Status::InReview, 100, 10),
            t(Status::ChangesRequested, 50, 5),
            t(Status::InReview, 20, 2),
            t(Status::NeedsHuman, 0, 0),
            t(Status::ChangesRequested, 0, 0),
        ];
        let a = aggregate(&log);
        assert_eq!((a.bounces, a.escalations), (2, 1));
        assert_eq!((a.tokens_in, a.tokens_out, a.tokens_cached), (170, 17, 85));
        assert_eq!(a.model.as_deref(), Some("m"));
        let text: String = log.iter().map(|x| serde_json::to_string(x).unwrap() + "\n").collect();
        let parsed: Vec<Transition> = text.lines().map(|l| serde_json::from_str(l).unwrap()).collect();
        assert_eq!(aggregate(&parsed), a);
    }

    fn res(case: &str, pass: bool, turns: u32, tin: u64) -> CaseResult {
        CaseResult { case: case.into(), pass, turns, tokens_in: tin, ..Default::default() }
    }

    #[test]
    fn compare_gives_deltas() {
        let a = vec![res("x", true, 10, 100), res("y", false, 5, 50)];
        let b = vec![res("x", true, 8, 100), res("y", true, 5, 70), res("z", true, 1, 1)];
        let d = compare(&a, &b);
        let find = |c: &str, m: &str| d.iter().find(|d| d.case == c && d.metric == m).unwrap();
        assert_eq!(find("x", "turns").change(), -2.0);
        assert_eq!(find("y", "pass").change(), 1.0);
        assert_eq!(find("y", "tokens_in").change(), 20.0);
        assert!(!d.iter().any(|d| d.case == "x" && d.metric == "tokens_in"));
        assert!(!d.iter().any(|d| d.case == "z"));
        assert_eq!(find("(all)", "pass").change(), 1.0);
        assert_eq!(find("(all)", "turns").change(), -2.0);
        assert!(compare_report(&a, &b).contains("| y | pass |"));
    }

    #[test]
    fn repeated_cases_compare_by_median_and_headline_numbers() {
        let run = |case: &str, rep: u32, pass: bool, turns: u32, tin: u64| CaseResult {
            rep,
            minutes: 2.0,
            ..res(case, pass, turns, tin)
        };
        let a = vec![run("x", 1, true, 10, 100), run("x", 2, false, 30, 900), run("x", 3, true, 12, 120)];
        let b = vec![run("x", 1, true, 9, 80), run("x", 2, true, 11, 90), run("x", 3, true, 50, 100)];
        let d = compare(&a, &b);
        let find = |c: &str, m: &str| d.iter().find(|d| d.case == c && d.metric == m).unwrap();
        assert_eq!((find("x", "turns").a, find("x", "turns").b), (12.0, 11.0), "medians, not sums or outliers");
        assert_eq!(find("x", "tokens_in").change(), -30.0);
        assert!((find("x", "pass").a - 2.0 / 3.0).abs() < 1e-9, "pass is the share of runs");
        assert_eq!(find("(headline)", "tokens_per_pass").a, 560.0, "failed runs are charged to the passes");
        assert_eq!(find("(headline)", "tokens_per_pass").b, 90.0);
        assert_eq!(find("(headline)", "minutes_per_pass").a, 3.0);

        let k = kpis(&[res("y", false, 1, 10)]);
        assert_eq!((k.ran, k.passed, k.tokens_per_pass), (1, 0, None));
        let md = summary(&a);
        assert!(md.contains("| x #2 | NO |"), "{md}");
        assert!(md.contains("| x | 2/3 | 12 (10-30) | 120 (100-900) | 0 (0-0) |"), "{md}");
        assert!(md.contains("Tokens per passed run: 560"), "{md}");
    }

    #[test]
    fn missing_tool_skips_case() {
        let s = Suite::parse(SUITE).unwrap();
        let r = run_case(&s, &s.cases[1], &Options { provider: Provider::Scripted, ..Default::default() });
        assert!(r.skipped && !r.pass, "{r:?}");
    }

    #[test]
    fn scripted_case_end_to_end() {
        let mut s = Suite::parse(SUITE).unwrap();
        s.cases[0].checks = vec!["test -f x.txt".into(), "grep -q x x.txt".into()];
        let out = std::env::temp_dir().join(format!("dibber-bench-out-{}", std::process::id()));
        let opts = Options {
            provider: Provider::Scripted,
            out: out.clone(),
            max_minutes: 1,
            edit_mode: None,
            compaction: None,
            repeat: 1,
        };
        let r = run_case(&s, &s.cases[0], &opts);
        assert!(r.pass, "{r:?}");
        assert!(r.turns >= 3, "{r:?}");
        assert_eq!(r.model, "scripted");

        // A failing check is a failed case, not an error.
        s.cases[0].checks = vec!["test -f nope.txt".into()];
        let r = run_case(&s, &s.cases[0], &opts);
        assert!(!r.pass && r.note.contains("failed"), "{r:?}");

        s.cases.truncate(1);
        let (path, results) = run_suite(&s, &Options { repeat: 2, ..opts.clone() }).unwrap();
        assert_eq!(results.iter().map(|r| r.rep).collect::<Vec<_>>(), [1, 2]);
        assert_eq!(load_results(&path).unwrap(), results);
        let md = std::fs::read_to_string(path.with_extension("md")).unwrap();
        assert!(md.contains("Median per case"), "{md}");
        let _ = std::fs::remove_dir_all(out);
    }
}
