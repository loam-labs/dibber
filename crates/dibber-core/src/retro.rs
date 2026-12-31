//! The retro's numbers: what happened since the last retro, measured, so the
//! retro agent argues from evidence instead of impressions.
//!
//! Everything here is deterministic and cheap. It reads `metrics.jsonl` (where
//! time went, review bounces, escalations), the tickets (what reviewers
//! blocked on, what escalations said) and the run transcripts in
//! `.dibber/runs/` (turns, outcomes, tool errors, and every time the loop
//! stepped in: `AgentEvent::Harness`). The retro ceremony gets the report as
//! an attachment, and it is saved with the retro in `.dibber/retros/`.
//!
//! It also answers a standing question from the roadmap: does each harness
//! component (nudges, the check gate, review items, elision, the watchdog)
//! still pay for itself with the current models?

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

use chrono::{DateTime, NaiveDateTime, Utc};
use serde_json::Value;

use crate::assets::pass::PassCost;
use crate::config::DIBBER_DIR;
use crate::forecast::{self, Record, human_duration};
use crate::metrics::{self, TicketHistory, Transition};
use crate::ticket::{Kind, Size, Status, Ticket, sections};
use crate::tools::truncate;

/// The report must leave the model room to work.
const MAX_REPORT: usize = 24_000;
const MAX_FINDINGS: usize = 25;
const MAX_ESCALATIONS: usize = 12;

/// Every way the loop steps in (`agent::Harness`, as serialized), with what
/// it is for: (kind, what fires it).
const HARNESS: &[(&str, &str)] = &[
    ("text_nudge", "plain-text nudge: the model replied without a tool call"),
    ("repeat_nudge", "repeat nudge: the same call 3 times in a row"),
    ("budget", "turn-budget note: check-in at 2/3, wrap-up, last turn"),
    ("compacted", "compaction: older turns replaced by the model's own summary"),
    ("elided", "context elision: old tool output dropped to fit the window"),
    ("items_unanswered", "submit refused: blocking review items not answered"),
    ("checks_broken", "submit refused: a check that passed before now fails (the gate)"),
];

/// One agent run, read back from its transcript.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Run {
    /// The ticket's folder name, or `ceremonies`.
    pub ticket: String,
    /// `coder`, `reviewer`, `chat-coder`, `dreamer`...
    pub role: String,
    pub at: DateTime<Utc>,
    pub turns: u32,
    /// The outcome's type (`submit_for_review`, `escalate`...), or
    /// `unfinished` when the run never reported one (crash, abandoned).
    pub outcome: String,
    pub out_of_turns: bool,
    /// Harness kind -> how often it fired in this run.
    pub harness: BTreeMap<String, u32>,
    pub tool_errors: u32,
    pub tool_timeouts: u32,
    /// Commands still running at their check-in (`run_command`/`wait_command`).
    pub check_ins: u32,
    /// Commands that were stopped or timed out instead of ending.
    pub commands_stopped: u32,
    pub tokens_in: u64,
    pub tokens_out: u64,
    /// Of `tokens_in`, the ones the server took from its prompt cache.
    pub tokens_cached: u64,
    /// The largest prompt of any one turn: how full the context got.
    pub peak_prompt_tokens: u64,
    /// Tool name -> characters of its output the model was shown.
    pub context_by_tool: BTreeMap<String, u64>,
    /// `edit_file` calls that failed (no match, stale anchor...).
    pub edit_errors: u32,
    /// The first turn's prompt: what the run costs before it has done anything.
    pub first_prompt_tokens: u64,
    /// Of that first prompt, characters of system prompt and of ticket input.
    pub system_prompt_chars: u64,
    pub input_chars: u64,
}

/// Tool outputs logged in a transcript that never reach the model.
const NOT_IN_CONTEXT: &[&str] = &["red-green"];

/// The report for the retro, covering everything since `since` (None = all history).
pub fn report(repo: &Path, tickets: &[Ticket], since: Option<DateTime<Utc>>, now: DateTime<Utc>) -> String {
    let log = metrics::load(repo).unwrap_or_default();
    let runs = load_runs(&repo.join(DIBBER_DIR).join("runs"), since);
    let churn = Churn::read(repo, since);
    let report = build(&log, tickets, &runs, forecast::load_records(repo), Some(&churn), since, now);
    match images(&PassCost::load(repo, since), tickets) {
        Some(images) => format!("{report}\n\n{images}"),
        None => report,
    }
}

/// What making images cost, and how often one had to go back.
fn images(passes: &[PassCost], tickets: &[Ticket]) -> Option<String> {
    let made: usize = passes.iter().map(|p| p.images).sum();
    if made == 0 {
        return None;
    }
    let sum = |f: fn(&PassCost) -> f64| passes.iter().map(f).sum::<f64>();
    let swaps = passes.iter().filter(|p| p.swapped).count();
    let mut out = format!(
        "## Images\n\n- {} passes, {swaps} with a model swap, made {made} images in {:.0} seconds, {:.1} each\n",
        passes.len(),
        sum(|p| p.make_secs),
        sum(|p| p.make_secs) / made as f64
    );
    if swaps > 0 {
        out.push_str(&format!(
            "- Swapping took {:.0} seconds in all: {:.0} to free the graphics card, {:.0} until the chat model was back\n",
            sum(|p| p.free_secs) + sum(|p| p.back_secs),
            sum(|p| p.free_secs),
            sum(|p| p.back_secs)
        ));
    }
    let sets = tickets.iter().filter(|t| t.meta.kind == Kind::Asset).filter_map(|t| t.meta.assets.as_ref());
    for a in sets.flat_map(|s| &s.items).filter(|a| a.looks.len() > 1) {
        let why: Vec<&str> = a.looks.iter().map(|l| l.defect.as_str()).filter(|d| !d.is_empty()).collect();
        out.push_str(&format!("- `{}` was looked at {} times: {}\n", a.path, a.looks.len(), why.join("; ")));
    }
    Some(out)
}

/// How much code the tickets added and removed, and the files that grew
/// largest: agents add far more readily than they delete, so the retro
/// keeps an eye on it.
#[derive(Debug, Default, PartialEq)]
pub struct Churn {
    /// Ticket id, lines added, lines removed, from its own commits
    /// (`T-012: ...`), `.dibber/` left out. In id order.
    pub tickets: Vec<(String, u64, u64)>,
    /// The largest tracked files by line count, largest first.
    pub largest: Vec<(String, usize)>,
}

/// Files the "largest files" list skips: lockfiles are generated, not written.
fn generated(path: &str) -> bool {
    let name = path.rsplit('/').next().unwrap_or(path);
    name.ends_with(".lock") || name.contains("-lock.") || name == "go.sum"
}

impl Churn {
    /// Read from git: the ticket commits since `since`, and today's file sizes.
    pub fn read(repo: &Path, since: Option<DateTime<Utc>>) -> Self {
        let mut args = vec!["log".to_string(), "--no-merges".into(), "--numstat".into(), "--format=@@%s".into()];
        if let Some(s) = since {
            args.push(format!("--since={}", s.to_rfc3339()));
        }
        let args: Vec<&str> = args.iter().map(String::as_str).collect();
        let log = crate::git::git(repo, &args).unwrap_or_default();
        let mut largest: Vec<(String, usize)> = crate::git::git(repo, &["ls-files"])
            .unwrap_or_default()
            .lines()
            .filter(|f| !f.starts_with(DIBBER_DIR) && !generated(f))
            .filter_map(|f| {
                let text = std::fs::read(repo.join(f)).ok()?;
                let text = std::str::from_utf8(&text).ok()?;
                Some((f.to_string(), text.lines().count()))
            })
            .collect();
        largest.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
        largest.truncate(3);
        Self { tickets: parse_numstat_log(&log), largest }
    }
}

/// `git log --numstat --format=@@%s` -> lines added and removed per ticket.
pub fn parse_numstat_log(log: &str) -> Vec<(String, u64, u64)> {
    let mut per: BTreeMap<String, (u64, u64)> = BTreeMap::new();
    let mut ticket: Option<String> = None;
    for line in log.lines() {
        if let Some(subject) = line.strip_prefix("@@") {
            ticket = subject
                .split_once(": ")
                .map(|(id, _)| id)
                .filter(|id| id.split_once('-').is_some_and(|(p, n)| !p.is_empty() && n.parse::<u32>().is_ok()))
                .map(str::to_string);
            continue;
        }
        let (Some(id), mut cols) = (&ticket, line.split('\t')) else { continue };
        let (Some(a), Some(d), Some(path)) = (cols.next(), cols.next(), cols.next()) else { continue };
        if path.starts_with(DIBBER_DIR) {
            continue;
        }
        let e = per.entry(id.clone()).or_default();
        e.0 += a.parse::<u64>().unwrap_or(0); // "-" for a binary file
        e.1 += d.parse::<u64>().unwrap_or(0);
    }
    per.into_iter().map(|(id, (a, d))| (id, a, d)).collect()
}

fn churn_section(c: &Churn) -> String {
    let mut out = String::from("## Code churn\n\n");
    if c.tickets.is_empty() {
        out.push_str("No ticket commits in this period.\n");
    } else {
        let added: u64 = c.tickets.iter().map(|t| t.1).sum();
        let removed: u64 = c.tickets.iter().map(|t| t.2).sum();
        let ratio = if added == 0 { 0.0 } else { removed as f64 / added as f64 };
        out.push_str(&format!(
            "{} tickets added {added} lines and removed {removed}: {:.0} removed per 100 added.\n",
            c.tickets.len(),
            ratio * 100.0
        ));
        let shrank: Vec<&str> = c.tickets.iter().filter(|t| t.2 > t.1).map(|t| t.0.as_str()).collect();
        if shrank.is_empty() {
            out.push_str("No ticket left the code smaller. Is anything ready to go: dead code, duplication, a file that grew too big?\n");
        } else {
            out.push_str(&format!("Tickets that left the code smaller: {}.\n", shrank.join(", ")));
        }
        let mut top: Vec<&(String, u64, u64)> = c.tickets.iter().collect();
        top.sort_by_key(|t| std::cmp::Reverse(t.1));
        let top: Vec<String> = top.iter().take(3).map(|t| format!("{} +{} -{}", t.0, t.1, t.2)).collect();
        out.push_str(&format!("Most added: {}.\n", top.join(", ")));
    }
    if !c.largest.is_empty() {
        let files: Vec<String> = c.largest.iter().map(|(f, n)| format!("`{f}` {n} lines")).collect();
        out.push_str(&format!("Largest files now: {}.\n", files.join(", ")));
    }
    out
}

/// `dibber --report <repo> [--since <date> | --since-last-retro]`: the retro's numbers for a
/// project, printed whole, plus what each role's fixed prompt is made of.
/// For tuning prompts and the harness from real runs. None when `args` don't
/// ask for it; otherwise the process exit code.
pub fn cli(args: &[String]) -> Option<i32> {
    let i = args.iter().position(|a| a == "--report")?;
    let Some(repo) = args.get(i + 1).map(std::path::PathBuf::from) else {
        eprintln!("usage: dibber --report <repo> [--since <date> | --since-last-retro]");
        return Some(2);
    };
    let result = (|| -> anyhow::Result<String> {
        anyhow::ensure!(repo.join(DIBBER_DIR).is_dir(), "{} has no .dibber folder", repo.display());
        let since = match args.iter().position(|a| a == "--since") {
            Some(i) => {
                let text = args.get(i + 1).map(String::as_str).unwrap_or("");
                Some(parse_since(text).ok_or_else(|| {
                    anyhow::anyhow!("--since takes a date like 2026-12-14 or a time like 2026-12-14T09:30:00Z")
                })?)
            }
            None if args.iter().any(|a| a == "--since-last-retro") => last_retro(&repo),
            None => None,
        };
        let tickets: Vec<Ticket> = crate::board::Board::load(&repo)?.all().cloned().collect();
        let log = metrics::load(&repo).unwrap_or_default();
        let runs = load_runs(&repo.join(DIBBER_DIR).join("runs"), since);
        let mut out = sections(&log, &tickets, &runs, forecast::load_records(&repo), since, Utc::now());
        out.push(prompt_sizes(&repo)?);
        Ok(out.join("\n\n"))
    })();
    Some(match result {
        Ok(text) => {
            println!("{text}");
            0
        }
        Err(e) => {
            eprintln!("dibber: {e:#}");
            2
        }
    })
}

/// `2026-12-14` (midnight UTC) or a full RFC 3339 time.
fn parse_since(text: &str) -> Option<DateTime<Utc>> {
    if let Ok(t) = DateTime::parse_from_rfc3339(text) {
        return Some(t.with_timezone(&Utc));
    }
    Some(chrono::NaiveDate::parse_from_str(text, "%Y-%m-%d").ok()?.and_hms_opt(0, 0, 0)?.and_utc())
}

/// What each working role's fixed prompt is made of in this project, as it
/// would be built today.
fn prompt_sizes(repo: &Path) -> anyhow::Result<String> {
    use crate::workflow::Role;
    let project = crate::config::ProjectConfig::load(repo)?;
    let roles = [Role::Refiner, Role::Coder, Role::Reviewer, Role::Tester];
    let mut table: Vec<(&str, Vec<usize>)> = vec![];
    for role in roles {
        for (part, chars) in crate::roles::prompt_breakdown(role, repo, &project)? {
            match table.iter_mut().find(|(p, _)| *p == part) {
                Some((_, v)) => v.push(chars),
                None => table.push((part, vec![chars])),
            }
        }
    }
    let head: Vec<&str> = roles.iter().map(|r| r.as_str()).collect();
    let mut out = vec![
        "## What each role's fixed prompt is made of".to_string(),
        String::new(),
        "Characters, as built today. Divide by about 4 for tokens. All of it is sent with every turn.".into(),
        String::new(),
        format!("| Part | {} |", head.join(" | ")),
        format!("|---|{}", "---|".repeat(roles.len())),
    ];
    for (part, v) in &table {
        out.push(format!("| {part} | {} |", v.iter().map(|n| n.to_string()).collect::<Vec<_>>().join(" | ")));
    }
    let totals: Vec<String> =
        (0..roles.len()).map(|i| table.iter().map(|(_, v)| v[i]).sum::<usize>().to_string()).collect();
    out.push(format!("| total | {} |", totals.join(" | ")));
    Ok(out.join("\n"))
}

fn retros_dir(repo: &Path) -> std::path::PathBuf {
    repo.join(DIBBER_DIR).join("retros")
}

const FILE_STAMP: &str = "%Y-%m-%d-%H%M";

/// When the last retro was written (`.dibber/retros/<stamp>.md`, UTC), if ever.
pub fn last_retro(repo: &Path) -> Option<DateTime<Utc>> {
    std::fs::read_dir(retros_dir(repo))
        .ok()?
        .flatten()
        .filter_map(|f| {
            let name = f.file_name().to_string_lossy().to_string();
            let stamp = name.strip_suffix(".md")?;
            Some(NaiveDateTime::parse_from_str(stamp, FILE_STAMP).ok()?.and_utc())
        })
        .max()
}

/// Write a retro: its notes, what it proposed, and the data it looked at.
pub fn save(
    repo: &Path,
    now: DateTime<Utc>,
    notes: &str,
    proposed: &[(String, String)],
    report: &str,
) -> anyhow::Result<std::path::PathBuf> {
    let dir = retros_dir(repo);
    std::fs::create_dir_all(&dir)?;
    let path = dir.join(format!("{}.md", now.format(FILE_STAMP)));
    let proposed = if proposed.is_empty() {
        "Nothing this time.".to_string()
    } else {
        proposed.iter().map(|(id, title)| format!("- {id}: {title}")).collect::<Vec<_>>().join("\n")
    };
    let text = format!(
        "# Retro {}\n\n{}\n\n## Proposed changes (in the backlog)\n\n{proposed}\n\n# The data it looked at\n\n{}\n",
        now.format("%Y-%m-%d"),
        notes.trim(),
        report.replace("\n## ", "\n### ")
    );
    std::fs::write(&path, text)?;
    Ok(path)
}

/// Every transcript under `runs_dir` that started at or after `since`, oldest first.
pub fn load_runs(runs_dir: &Path, since: Option<DateTime<Utc>>) -> Vec<Run> {
    let mut runs = vec![];
    for_each_transcript(runs_dir, since, |ticket, name, text| runs.extend(parse_run(ticket, name, text)));
    runs.sort_by_key(|r| r.at);
    runs
}

/// Call `f(ticket, file_name, text)` for every transcript under `runs_dir`
/// (`<ticket>/<stamp>-<role>.jsonl`) that started at or after `since`.
pub fn for_each_transcript(runs_dir: &Path, since: Option<DateTime<Utc>>, mut f: impl FnMut(&str, &str, &str)) {
    let Ok(dirs) = std::fs::read_dir(runs_dir) else { return };
    for dir in dirs.flatten().filter(|d| d.path().is_dir()) {
        let ticket = dir.file_name().to_string_lossy().to_string();
        let Ok(files) = std::fs::read_dir(dir.path()) else { continue };
        for file in files.flatten() {
            let name = file.file_name().to_string_lossy().to_string();
            let Some(at) = started_at(&name) else { continue };
            if since.is_some_and(|s| at < s) {
                continue;
            }
            if let Ok(text) = std::fs::read_to_string(file.path()) {
                f(&ticket, &name, &text);
            }
        }
    }
}

/// Transcripts are named `<%Y%m%d-%H%M%S>-<role>.jsonl` (UTC).
fn started_at(file_name: &str) -> Option<DateTime<Utc>> {
    let stamp = file_name.get(..15)?;
    file_name.ends_with(".jsonl").then_some(())?;
    Some(NaiveDateTime::parse_from_str(stamp, "%Y%m%d-%H%M%S").ok()?.and_utc())
}

/// Read one transcript (`{"at":..., "event": {...}}` per line).
pub fn parse_run(ticket: &str, file_name: &str, text: &str) -> Option<Run> {
    let at = started_at(file_name)?;
    // `<stamp>-<role>.jsonl`, or `<stamp>-<role>.2.jsonl` for a second run that
    // second. Chat replies are just `<stamp>.jsonl`.
    let role = file_name.get(15..)?.strip_prefix('-').and_then(|r| r.split('.').next()).unwrap_or("chat").to_string();
    let mut run = Run { ticket: ticket.to_string(), role, at, outcome: "unfinished".into(), ..Run::default() };
    let mut last_tool = String::new();
    for line in text.lines() {
        let Ok(v) = serde_json::from_str::<Value>(line) else { continue };
        let e = &v["event"];
        let str_of = |k: &str| e[k].as_str().unwrap_or("").to_string();
        match e["type"].as_str().unwrap_or("") {
            "turn" => run.turns = run.turns.max(e["n"].as_u64().unwrap_or(0) as u32),
            "started" => {
                run.system_prompt_chars = str_of("system_prompt").len() as u64;
                run.input_chars = str_of("input").len() as u64;
            }
            "usage" => {
                let prompt = e["prompt_tokens"].as_u64().unwrap_or(0);
                if run.first_prompt_tokens == 0 {
                    run.first_prompt_tokens = prompt;
                }
                run.tokens_in += prompt;
                run.tokens_out += e["completion_tokens"].as_u64().unwrap_or(0);
                run.tokens_cached += e["cached_tokens"].as_u64().unwrap_or(0);
                run.peak_prompt_tokens = run.peak_prompt_tokens.max(prompt);
            }
            "harness" => *run.harness.entry(str_of("kind")).or_default() += 1,
            "tool_call" => last_tool = str_of("name"),
            "tool_output" => {
                let out = str_of("output");
                let name = str_of("name");
                if !NOT_IN_CONTEXT.contains(&name.as_str()) {
                    *run.context_by_tool.entry(name.clone()).or_default() += out.len() as u64;
                }
                run.check_ins += u32::from(out.starts_with("still running after "));
                run.commands_stopped +=
                    u32::from(out.starts_with("stopped after ") || out.starts_with("timed out after "));
                // Check runs and refused submits are counted elsewhere.
                let counted = matches!(str_of("name").as_str(), "check" | "submit_for_review") || last_tool == "check";
                run.edit_errors += u32::from(name == "edit_file" && out.starts_with("error:"));
                if out.starts_with("error:") && !counted {
                    run.tool_errors += 1;
                    run.tool_timeouts += u32::from(out.contains("didn't finish within"));
                }
            }
            "outcome" => {
                let o = &e["outcome"];
                run.outcome = o["type"].as_str().unwrap_or("unknown").to_string();
                run.out_of_turns = o["error"].as_str().is_some_and(|s| s.starts_with("no result after"));
            }
            _ => {}
        }
    }
    Some(run)
}

/// The whole report, from data already loaded (pure, for tests), cut to
/// leave the retro agent room to work.
pub fn build(
    log: &[Transition],
    tickets: &[Ticket],
    runs: &[Run],
    records: Vec<Record>,
    churn: Option<&Churn>,
    since: Option<DateTime<Utc>>,
    now: DateTime<Utc>,
) -> String {
    let mut parts = sections(log, tickets, runs, records, since, now);
    if let Some(c) = churn {
        parts.push(churn_section(c));
    }
    truncate(&parts.join("\n\n"), MAX_REPORT)
}

/// The report's sections, in order.
fn sections(
    log: &[Transition],
    tickets: &[Ticket],
    runs: &[Run],
    records: Vec<Record>,
    since: Option<DateTime<Utc>>,
    now: DateTime<Utc>,
) -> Vec<String> {
    let by_id: BTreeMap<&str, &Ticket> = tickets.iter().map(|t| (t.id(), t)).collect();
    let in_period = |at: DateTime<Utc>| since.is_none_or(|s| at >= s);
    let recent: Vec<&Transition> = log.iter().filter(|t| in_period(t.at)).collect();
    let hist = metrics::histories(log, now);
    let period = match since {
        Some(s) => format!(
            "Period: from {}, {} ago.",
            s.format("%Y-%m-%d %H:%M UTC"),
            human_duration((now - s).num_seconds() as f64)
        ),
        None => "Period: all history (this is the first retro).".to_string(),
    };
    let mut parts = vec![period, flow(&hist, &by_id, &in_period)];
    parts.push(review(&recent, &by_id));
    parts.push(escalations(&recent, &by_id));
    parts.push(runs_table(runs));
    parts.push(input_tokens(&recent));
    parts.push(context_sources(runs));
    parts.push(harness(runs, &recent, &by_id));
    parts.extend(forecasts(records, &hist, &in_period));
    parts
}

pub(crate) fn median(mut v: Vec<f64>) -> f64 {
    if v.is_empty() {
        return 0.0;
    }
    v.sort_by(f64::total_cmp);
    let mid = v.len() / 2;
    if v.len() % 2 == 1 { v[mid] } else { (v[mid - 1] + v[mid]) / 2.0 }
}

fn clip(s: &str, max: usize) -> String {
    let s = s.split_whitespace().collect::<Vec<_>>().join(" ");
    if s.chars().count() <= max { s } else { format!("{}...", s.chars().take(max).collect::<String>()) }
}

fn title<'a>(by_id: &BTreeMap<&str, &'a Ticket>, id: &str) -> &'a str {
    by_id.get(id).map_or("(gone)", |t| t.meta.title.as_str())
}

/// Tasks finished, by size: how long agents worked on them and how long they
/// waited on the human, plus the tickets far off their size's median.
fn flow(
    hist: &BTreeMap<String, TicketHistory>,
    by_id: &BTreeMap<&str, &Ticket>,
    in_period: &dyn Fn(DateTime<Utc>) -> bool,
) -> String {
    let done: Vec<(&String, &TicketHistory)> = hist
        .iter()
        .filter(|(_, h)| matches!(h.kind, Kind::Task | Kind::Chore) && h.done.is_some_and(in_period))
        .collect();
    if done.is_empty() {
        return "## Flow\n\nNo tasks finished in this period.".into();
    }
    let mut out = vec![
        "## Flow (tasks finished)".to_string(),
        String::new(),
        "| Size | Done | Median agent time | Median waiting on you |".into(),
        "|---|---|---|---|".into(),
    ];
    let mut medians: BTreeMap<Option<Size>, f64> = BTreeMap::new();
    for size in [Some(Size::XS), Some(Size::S), Some(Size::M), Some(Size::L), None] {
        let group: Vec<&TicketHistory> = done.iter().filter(|(_, h)| h.size == size).map(|(_, h)| *h).collect();
        if group.is_empty() {
            continue;
        }
        let agent = median(group.iter().map(|h| h.split.agent_secs).collect());
        let human = median(group.iter().map(|h| h.split.human_secs).collect());
        medians.insert(size, agent);
        let name = size.map_or("unsized".to_string(), |s| format!("{s:?}"));
        out.push(format!("| {name} | {} | {} | {} |", group.len(), human_duration(agent), human_duration(human)));
    }
    let outliers: Vec<String> = done
        .iter()
        .filter_map(|(id, h)| {
            let m = *medians.get(&h.size)?;
            let n = done.iter().filter(|(_, o)| o.size == h.size).count();
            (n >= 3 && m > 0.0 && h.split.agent_secs > 2.0 * m).then(|| {
                let size = h.size.map_or("unsized".to_string(), |s| format!("{s:?}"));
                format!(
                    "- {id} [{size}] {}: {} of agent time, {:.1}x the {size} median",
                    title(by_id, id),
                    human_duration(h.split.agent_secs),
                    h.split.agent_secs / m
                )
            })
        })
        .collect();
    if !outliers.is_empty() {
        out.push(String::new());
        out.push("Took far longer than their size suggests (sized wrong, or the agents struggled):".into());
        out.extend(outliers);
    }
    out.join("\n")
}

/// Reviews: how often work bounced, what reviewers blocked on, and what the
/// human sent back after the reviewer approved it.
fn review(recent: &[&Transition], by_id: &BTreeMap<&str, &Ticket>) -> String {
    let mut bounces: BTreeMap<&str, u32> = BTreeMap::new();
    let mut approved = 0;
    let mut pm_sent_back: BTreeSet<&str> = BTreeSet::new();
    for t in recent {
        match (t.from, t.to) {
            (Some(Status::InReview), Status::ChangesRequested) => *bounces.entry(&t.ticket).or_default() += 1,
            (Some(Status::InReview), Status::MergeReview | Status::Merging) => approved += 1,
            (Some(Status::MergeReview), Status::ChangesRequested) if t.actor == "human" => {
                pm_sent_back.insert(&t.ticket);
            }
            _ => {}
        }
    }
    let sent_back: u32 = bounces.values().sum();
    if approved + sent_back == 0 {
        return "## Review\n\nNo reviews in this period.".into();
    }
    let mut out = vec![
        "## Review".to_string(),
        String::new(),
        format!("Reviews: {} ({approved} approved, {sent_back} sent back to the coder).", approved + sent_back),
    ];
    let repeat: Vec<String> = bounces.iter().filter(|(_, n)| **n >= 2).map(|(id, n)| format!("{id} ({n}x)")).collect();
    if !repeat.is_empty() {
        out.push(format!("Sent back twice or more: {}.", repeat.join(", ")));
    }
    let findings: Vec<String> = bounces
        .keys()
        .filter_map(|id| Some((*id, by_id.get(id)?.section(sections::REVIEW_LOG)?)))
        .flat_map(|(id, log)| {
            log.lines()
                .filter(|l| l.contains("[BLOCKING]"))
                .map(move |l| format!("- {id}: {}", clip(l.trim_start_matches("- "), 220)))
        })
        .collect();
    if !findings.is_empty() {
        out.push(String::new());
        out.push("What reviewers blocked on (look for the same problem coming back):".into());
        out.extend(findings.iter().take(MAX_FINDINGS).cloned());
        if findings.len() > MAX_FINDINGS {
            out.push(format!("- ...and {} more", findings.len() - MAX_FINDINGS));
        }
    }
    if !pm_sent_back.is_empty() {
        out.push(String::new());
        out.push("You sent these back after the reviewer approved them (the review missed something):".into());
        for id in pm_sent_back {
            let why = by_id
                .get(id)
                .and_then(|t| t.section(sections::REVIEW_LOG))
                .and_then(|log| log.rsplit("**Product manager: changes requested**").next())
                .map(|s| clip(s, 300))
                .unwrap_or_default();
            out.push(format!("- {id} {}: {why}", title(by_id, id)));
        }
    }
    out.join("\n")
}

/// The latest escalation block on a ticket (from its last "**Raised by").
fn last_escalation(t: &Ticket) -> Option<String> {
    let log = t.section(sections::ESCALATIONS)?;
    let start = log.rfind("**Raised by")?;
    Some(clip(&log[start..], 500))
}

/// Every time a ticket landed in front of the human as Needs human.
fn escalations(recent: &[&Transition], by_id: &BTreeMap<&str, &Ticket>) -> String {
    let esc: Vec<&&Transition> = recent.iter().filter(|t| t.to == Status::NeedsHuman).collect();
    if esc.is_empty() {
        return "## Escalations\n\nNone in this period.".into();
    }
    let mut by_actor: BTreeMap<&str, u32> = BTreeMap::new();
    for t in &esc {
        *by_actor.entry(t.actor.as_str()).or_default() += 1;
    }
    let who: Vec<String> = by_actor.iter().map(|(a, n)| format!("{a} {n}")).collect();
    let mut out = vec![
        "## Escalations (Needs human)".to_string(),
        String::new(),
        format!("{} in this period, by who was running: {}.", esc.len(), who.join(", ")),
        "Ask of each: could the agent have assumed and recorded it instead? Was it the harness, not the work?".into(),
        String::new(),
    ];
    let ids: BTreeSet<&str> = esc.iter().map(|t| t.ticket.as_str()).collect();
    for id in ids.iter().take(MAX_ESCALATIONS) {
        let block = by_id.get(id).and_then(|t| last_escalation(t)).unwrap_or_else(|| "(no escalation text)".into());
        out.push(format!("- {id} {}: {block}", title(by_id, id)));
    }
    if ids.len() > MAX_ESCALATIONS {
        out.push(format!("- ...and {} more tickets", ids.len() - MAX_ESCALATIONS));
    }
    out.join("\n")
}

/// Per role: how runs ended, how long they took, what they cost.
fn runs_table(runs: &[Run]) -> String {
    if runs.is_empty() {
        return "## Agent runs\n\nNo run transcripts in this period.".into();
    }
    let mut roles: BTreeMap<&str, Vec<&Run>> = BTreeMap::new();
    for r in runs {
        roles.entry(r.role.as_str()).or_default().push(r);
    }
    let mut out = vec![
        "## Agent runs".to_string(),
        String::new(),
        "| Role | Runs | Outcomes | Median turns | Out of turns | Tool errors (timeouts) | Tokens in / out |".into(),
        "|---|---|---|---|---|---|---|".into(),
    ];
    for (role, rs) in roles {
        let mut outcomes: BTreeMap<&str, u32> = BTreeMap::new();
        for r in &rs {
            *outcomes.entry(r.outcome.as_str()).or_default() += 1;
        }
        let outcomes: Vec<String> = outcomes.iter().map(|(o, n)| format!("{o} {n}")).collect();
        let turns = median(rs.iter().map(|r| r.turns as f64).collect());
        let sum = |f: fn(&Run) -> u64| rs.iter().map(|r| f(r)).sum::<u64>();
        out.push(format!(
            "| {role} | {} | {} | {turns} | {} | {} ({}) | {} / {} |",
            rs.len(),
            outcomes.join(", "),
            rs.iter().filter(|r| r.out_of_turns).count(),
            sum(|r| r.tool_errors as u64),
            sum(|r| r.tool_timeouts as u64),
            sum(|r| r.tokens_in),
            sum(|r| r.tokens_out),
        ));
    }
    out.join("\n")
}

/// Input tokens per run (a metrics row that carries tokens is one run), by
/// role and ticket size: what a hosted model would bill for, and how much of
/// it the server's prompt cache served. Then the runs that used the most.
fn input_tokens(recent: &[&Transition]) -> String {
    const TOP: usize = 3;
    let runs: Vec<&&Transition> = recent.iter().filter(|t| t.tokens_in > 0 && t.actor.starts_with("agent:")).collect();
    if runs.is_empty() {
        return "## Input tokens per run

No token counts in this period."
            .into();
    }
    let mut groups: BTreeMap<(String, String), Vec<&Transition>> = BTreeMap::new();
    for t in &runs {
        let size = t.size.map_or("unsized".to_string(), |s| format!("{s:?}"));
        groups.entry((t.actor.trim_start_matches("agent:").to_string(), size)).or_default().push(t);
    }
    let k = |n: f64| format!("{:.0}k", n / 1000.0);
    let mut out = vec![
        "## Input tokens per run".to_string(),
        String::new(),
        "| Role | Size | Runs | Median | P90 | Max | Cached |".into(),
        "|---|---|---|---|---|---|---|".into(),
    ];
    for ((role, size), g) in &groups {
        let mut v: Vec<f64> = g.iter().map(|t| t.tokens_in as f64).collect();
        v.sort_by(f64::total_cmp);
        let p90 = v[((v.len() as f64 * 0.9).ceil() as usize).max(1) - 1];
        let cached =
            g.iter().map(|t| t.tokens_cached).sum::<u64>() as f64 / g.iter().map(|t| t.tokens_in).sum::<u64>() as f64;
        out.push(format!(
            "| {role} | {size} | {} | {} | {} | {} | {:.0}% |",
            g.len(),
            k(median(v.clone())),
            k(p90),
            k(v[v.len() - 1]),
            cached * 100.0
        ));
    }
    let mut top = runs;
    top.sort_by_key(|t| std::cmp::Reverse(t.tokens_in));
    out.push(String::new());
    out.push("Largest runs:".into());
    for t in top.iter().take(TOP) {
        out.push(format!(
            "- {} ({}): {} in, {} cached",
            t.ticket,
            t.actor.trim_start_matches("agent:"),
            k(t.tokens_in as f64),
            k(t.tokens_cached as f64)
        ));
    }
    out.join(
        "
",
    )
}

/// What filled the agents' context: peak prompt size per role, and which
/// tools' output took the most room. The first place to look when runs get
/// expensive or hit the window.
fn context_sources(runs: &[Run]) -> String {
    const TOP: usize = 8;
    let total: u64 = runs.iter().flat_map(|r| r.context_by_tool.values()).sum();
    if total == 0 {
        return "## Where context went\n\nNo tool output in this period.".into();
    }
    let k = |n: f64| format!("{:.0}k", n / 1000.0);
    let mut out = vec!["## Where context went".to_string(), String::new()];
    let mut roles: BTreeMap<&str, Vec<f64>> = BTreeMap::new();
    for r in runs.iter().filter(|r| r.peak_prompt_tokens > 0) {
        roles.entry(r.role.as_str()).or_default().push(r.peak_prompt_tokens as f64);
    }
    let mut firsts: BTreeMap<&str, Vec<&Run>> = BTreeMap::new();
    for r in runs.iter().filter(|r| r.first_prompt_tokens > 0) {
        firsts.entry(r.role.as_str()).or_default().push(r);
    }
    if !firsts.is_empty() {
        out.push("The first turn's prompt, sent again with every turn after it:".into());
        for (role, rs) in &firsts {
            let chars = |f: fn(&Run) -> u64| median(rs.iter().map(|r| f(r) as f64).collect());
            out.push(format!(
                "- {role}: {} tokens median. The system prompt is {} characters and the ticket input {}.",
                k(median(rs.iter().map(|r| r.first_prompt_tokens as f64).collect())),
                k(chars(|r| r.system_prompt_chars)),
                k(chars(|r| r.input_chars)),
            ));
        }
        out.push(String::new());
    }
    if !roles.is_empty() {
        let peaks: Vec<String> = roles
            .into_iter()
            .map(|(role, v)| {
                let max = v.iter().copied().fold(0.0, f64::max);
                format!("{role} {} median, {} max", k(median(v)), k(max))
            })
            .collect();
        out.push(format!("Largest prompt in a run, in tokens: {}.", peaks.join("; ")));
        out.push(String::new());
    }
    let mut tools: BTreeMap<&str, (u64, u32)> = BTreeMap::new();
    for r in runs {
        for (name, chars) in &r.context_by_tool {
            let e = tools.entry(name.as_str()).or_default();
            e.0 += chars;
            e.1 += 1;
        }
    }
    let mut tools: Vec<(&str, (u64, u32))> = tools.into_iter().collect();
    tools.sort_by_key(|(_, (chars, _))| std::cmp::Reverse(*chars));
    out.push("| Tool | Share of tool output | About tokens | Runs |".into());
    out.push("|---|---|---|---|".into());
    for (name, (chars, n)) in tools.iter().take(TOP) {
        out.push(format!(
            "| {name} | {:.0}% | {} | {n} |",
            *chars as f64 * 100.0 / total as f64,
            k(*chars as f64 / crate::agent::CHARS_PER_TOKEN as f64)
        ));
    }
    if tools.len() > TOP {
        out.push(format!("| {} other tools | | | |", tools.len() - TOP));
    }
    out.join("\n")
}

/// For each way the loop steps in: how often it fired, and how the runs it
/// fired in ended. A component that never fires, or fires and the run fails
/// anyway, is a candidate to change or remove.
fn harness(runs: &[Run], recent: &[&Transition], by_id: &BTreeMap<&str, &Ticket>) -> String {
    let mut out = vec![
        "## Harness components".to_string(),
        String::new(),
        format!("Across {} runs in this period:", runs.len()),
        String::new(),
    ];
    for (kind, what) in HARNESS {
        let fired: Vec<&Run> = runs.iter().filter(|r| r.harness.contains_key(*kind)).collect();
        if fired.is_empty() {
            out.push(format!("- {what}: never fired"));
            continue;
        }
        let times: u32 = fired.iter().map(|r| r.harness[*kind]).sum();
        let mut ended: BTreeMap<&str, u32> = BTreeMap::new();
        for r in &fired {
            *ended.entry(r.outcome.as_str()).or_default() += 1;
        }
        let ended: Vec<String> = ended.iter().map(|(o, n)| format!("{o} {n}")).collect();
        out.push(format!("- {what}: {times}x in {} runs; those runs ended: {}", fired.len(), ended.join(", ")));
    }
    let check_ins: u32 = runs.iter().map(|r| r.check_ins).sum();
    let stopped: u32 = runs.iter().map(|r| r.commands_stopped).sum();
    let with: Vec<&str> =
        runs.iter().filter(|r| r.check_ins + r.commands_stopped > 0).map(|r| r.ticket.as_str()).collect();
    out.push(format!(
        "- command check-in (run_command hands back a command still running; stopped = it never ended): {}",
        if check_ins + stopped == 0 {
            "never fired".to_string()
        } else {
            let tickets: BTreeSet<&str> = with.into_iter().collect();
            format!(
                "{check_ins} check-ins, {stopped} commands stopped or timed out, on {}",
                tickets.into_iter().collect::<Vec<_>>().join(", ")
            )
        }
    ));
    // The stall watchdog shows up as an escalation, not in the transcript.
    let stalls: BTreeSet<&str> = recent
        .iter()
        .filter(|t| t.to == Status::NeedsHuman)
        .filter(|t| {
            by_id.get(t.ticket.as_str()).and_then(|x| last_escalation(x)).is_some_and(|e| e.contains("No progress for"))
        })
        .map(|t| t.ticket.as_str())
        .collect();
    out.push(format!(
        "- stall watchdog (stops a run that goes silent): {}",
        if stalls.is_empty() {
            "never fired".to_string()
        } else {
            format!("stopped runs on {}", stalls.into_iter().collect::<Vec<_>>().join(", "))
        }
    ));
    out.join("\n")
}

/// Requests whose first forecast can now be compared with what happened.
fn forecasts(
    records: Vec<Record>,
    hist: &BTreeMap<String, TicketHistory>,
    in_period: &dyn Fn(DateTime<Utc>) -> bool,
) -> Option<String> {
    let checks: Vec<forecast::Check> = forecast::checks(records, hist)
        .into_iter()
        .filter(|c| c.actual_secs.is_some() && hist.get(&c.record.ticket).and_then(|h| h.done).is_some_and(in_period))
        .collect();
    if checks.is_empty() {
        return None;
    }
    let within = checks.iter().filter(|c| c.actual_secs.unwrap_or(0.0) <= c.record.p85_secs).count();
    let mut out = vec![
        "## Forecast vs. actual".to_string(),
        String::new(),
        format!("{within} of {} requests finished within their P85 forecast.", checks.len()),
    ];
    for c in &checks {
        let actual = c.actual_secs.unwrap_or(0.0);
        let verdict = if actual <= c.record.p50_secs {
            "at or under P50"
        } else if actual <= c.record.p85_secs {
            "between P50 and P85"
        } else {
            "over P85"
        };
        let low = if c.record.low_confidence { ", low-confidence forecast" } else { "" };
        out.push(format!(
            "- {}: P50 {}, P85 {} -> took {} ({verdict}{low})",
            c.record.ticket,
            human_duration(c.record.p50_secs),
            human_duration(c.record.p85_secs),
            human_duration(actual)
        ));
    }
    Some(out.join("\n"))
}

// ---------------------------------------------------------------------------
// Forecast calibration
// ---------------------------------------------------------------------------

/// Finished tickets of a size needed before its own median replaces the guess.
const CALIBRATE_MIN: usize = 3;
/// Changes smaller than this (relative) aren't worth a config edit.
const CALIBRATE_MIN_CHANGE: f64 = 0.15;

/// One `[forecast]` guess brought in line with what actually happened.
#[derive(Clone, Debug, PartialEq)]
pub struct Tweak {
    /// The project.toml key under `[forecast]`, e.g. `s_minutes`.
    pub key: &'static str,
    pub old: f64,
    pub new: f64,
    /// "median of 6 finished S tickets", "scaled like the measured sizes (x1.8)".
    pub why: String,
}

/// New `[forecast]` guesses from all finished tasks so far:
/// - a size with `CALIBRATE_MIN`+ finished tickets gets its median agent time;
/// - the other sizes are scaled by how far off the measured sizes' guesses
///   were (agents that take 2x on S likely take 2x on L too);
/// - `human_minutes` gets the median wait on you.
///
/// The forecast only falls back to these guesses below `min_samples`, so
/// this matters most early on, which is exactly when the defaults are
/// furthest from your team's pace. Only real changes are returned.
pub fn calibrate(hist: &BTreeMap<String, TicketHistory>, cfg: &crate::config::ForecastConfig) -> Vec<Tweak> {
    let done: Vec<&TicketHistory> =
        hist.values().filter(|h| matches!(h.kind, Kind::Task | Kind::Chore) && h.done.is_some()).collect();
    if done.len() < CALIBRATE_MIN {
        return vec![];
    }
    let keys = [(Size::XS, "xs_minutes"), (Size::S, "s_minutes"), (Size::M, "m_minutes"), (Size::L, "l_minutes")];
    let mut measured: Vec<(Size, &'static str, f64, usize)> = vec![];
    for (size, key) in keys {
        let mins: Vec<f64> = done.iter().filter(|h| h.size == Some(size)).map(|h| h.split.agent_secs / 60.0).collect();
        if mins.len() >= CALIBRATE_MIN {
            measured.push((size, key, median(mins.clone()), mins.len()));
        }
    }
    let ratio = median(measured.iter().map(|(size, _, m, _)| m / cfg.agent_minutes(*size).max(1.0)).collect());

    let mut out = vec![];
    let mut push = |key: &'static str, old: f64, new: f64, why: String| {
        let new = new.round().max(1.0);
        if old <= 0.0 || ((new - old) / old).abs() > CALIBRATE_MIN_CHANGE {
            out.push(Tweak { key, old, new, why });
        }
    };
    for (size, key) in keys {
        let old = cfg.agent_minutes(size);
        match measured.iter().find(|(s, ..)| *s == size) {
            Some((_, _, m, n)) => push(key, old, *m, format!("median of {n} finished {size:?} tickets")),
            None if !measured.is_empty() => {
                push(key, old, old * ratio, format!("scaled like the measured sizes (x{ratio:.1})"))
            }
            None => {}
        }
    }
    let waits: Vec<f64> = done.iter().map(|h| h.split.human_secs / 60.0).collect();
    push("human_minutes", cfg.human_minutes, median(waits), format!("median wait on you over {} tickets", done.len()));
    out
}

/// The calibration as a report section (for the retro's notes and file).
pub fn calibration_text(tweaks: &[Tweak]) -> Option<String> {
    if tweaks.is_empty() {
        return None;
    }
    let mut out = vec![
        "## Forecast calibration (applied)".to_string(),
        String::new(),
        "Dibber updated the `[forecast]` guesses in .dibber/project.toml to match how long work really took:".into(),
    ];
    for t in tweaks {
        out.push(format!("- `{}`: {} -> {} ({})", t.key, t.old, t.new, t.why));
    }
    Some(out.join("\n"))
}

#[cfg(test)]
mod tests {
    use chrono::TimeZone;

    use super::*;

    fn at(min: i64) -> DateTime<Utc> {
        Utc.timestamp_opt(1_800_000_000 + min * 60, 0).unwrap()
    }

    fn tr(ticket: &str, from: Option<Status>, to: Status, min: i64, actor: &str) -> Transition {
        Transition {
            ticket: ticket.into(),
            kind: Kind::Task,
            size: Some(Size::S),
            from,
            to,
            at: at(min),
            actor: actor.into(),
            model: None,
            tokens_in: 0,
            tokens_out: 0,
            tokens_cached: 0,
        }
    }

    #[test]
    fn transcripts_become_runs() {
        let lines = [
            r#"{"at":"x","event":{"type":"started","system_prompt":"abcd","input":"ef"}}"#,
            r#"{"at":"x","event":{"type":"turn","n":1}}"#,
            r#"{"at":"x","event":{"type":"usage","prompt_tokens":100,"completion_tokens":7}}"#,
            r#"{"at":"x","event":{"type":"tool_call","name":"run_command","arguments":"{}"}}"#,
            r#"{"at":"x","event":{"type":"tool_output","name":"run_command","output":"error: run_command didn't finish within 630s"}}"#,
            r#"{"at":"x","event":{"type":"harness","kind":"checks_broken","note":""}}"#,
            r#"{"at":"x","event":{"type":"tool_output","name":"submit_for_review","output":"error: submit refused."}}"#,
            r#"{"at":"x","event":{"type":"turn","n":2}}"#,
            r#"{"at":"x","event":{"type":"outcome","outcome":{"type":"failed","error":"no result after 2 turns"}}}"#,
        ];
        let run = parse_run("T-001", "20261204-101500-coder.jsonl", &lines.join("\n")).unwrap();
        assert_eq!((run.role.as_str(), run.turns, run.outcome.as_str()), ("coder", 2, "failed"));
        assert!(run.out_of_turns);
        assert_eq!((run.system_prompt_chars, run.input_chars), (4, 2));
        assert_eq!(
            (run.tool_errors, run.tool_timeouts),
            (1, 1),
            "the refused submit is a harness event, not a tool error"
        );
        assert_eq!(run.harness["checks_broken"], 1);
        assert_eq!((run.tokens_in, run.tokens_out), (100, 7));
        assert_eq!((run.peak_prompt_tokens, run.first_prompt_tokens), (100, 100));
        let shown = "error: run_command didn't finish within 630s".len() as u64;
        assert_eq!(run.context_by_tool["run_command"], shown);
        assert!(run.context_by_tool.contains_key("submit_for_review"));
        assert_eq!(run.at, Utc.with_ymd_and_hms(2026, 12, 4, 10, 15, 0).unwrap());
        let second = parse_run("T-001", "20261204-101500-chat-coder.2.jsonl", "").unwrap();
        assert_eq!((second.role.as_str(), second.outcome.as_str()), ("chat-coder", "unfinished"));
        assert!(parse_run("T-001", "notes.txt", "").is_none());
        assert_eq!(parse_run("_chat", "20261210-192939.jsonl", "").unwrap().role, "chat");
    }

    #[test]
    fn report_covers_flow_review_escalations_and_harness() {
        use Status::*;
        let mut t1 = Ticket::new("T-001", "Login form", Kind::Task, Done);
        t1.set_section(
            sections::REVIEW_LOG,
            "**Round 0: changes requested**\n- **B1** [BLOCKING] `a.js:3` empty email crashes\n\n\
             **Product manager: changes requested**\n\nThe button is still blue",
        );
        let mut t2 = Ticket::new("T-002", "Export", Kind::Task, NeedsHuman);
        t2.set_section(sections::ESCALATIONS, "**Raised by dibber**: No progress for 20 minutes while running x.");
        let log = vec![
            tr("T-001", None, Todo, 0, "dibber"),
            tr("T-001", Some(Todo), InProgress, 1, "dibber"),
            tr("T-001", Some(InProgress), Review, 31, "agent:coder"),
            tr("T-001", Some(Review), InReview, 31, "dibber"),
            tr("T-001", Some(InReview), ChangesRequested, 41, "agent:reviewer"),
            tr("T-001", Some(ChangesRequested), InProgress, 41, "dibber"),
            tr("T-001", Some(InProgress), Review, 51, "agent:coder"),
            tr("T-001", Some(Review), InReview, 51, "dibber"),
            tr("T-001", Some(InReview), MergeReview, 56, "agent:reviewer"),
            tr("T-001", Some(MergeReview), ChangesRequested, 70, "human"),
            tr("T-001", Some(ChangesRequested), Done, 90, "dibber"),
            tr("T-002", None, Todo, 0, "dibber"),
            tr("T-002", Some(Todo), InProgress, 1, "dibber"),
            tr("T-002", Some(InProgress), NeedsHuman, 30, "agent:coder"),
        ];
        let mut fired = Run { role: "coder".into(), outcome: "submit_for_review".into(), turns: 12, ..Run::default() };
        fired.harness.insert("budget".into(), 2);
        let runs = vec![fired, Run { role: "reviewer".into(), outcome: "approve".into(), turns: 6, ..Run::default() }];
        let report = build(&log, &[t1, t2], &runs, vec![], None, None, at(100));

        assert!(report.contains("first retro"), "{report}");
        assert!(report.contains("| S | 1 |"), "{report}");
        assert!(report.contains("Reviews: 2 (1 approved, 1 sent back"), "{report}");
        assert!(report.contains("- T-001: **B1** [BLOCKING] `a.js:3` empty email crashes"), "{report}");
        assert!(report.contains("T-001 Login form: The button is still blue"), "{report}");
        assert!(report.contains("1 in this period, by who was running: agent:coder 1"), "{report}");
        assert!(report.contains("turn-budget note: check-in at 2/3, wrap-up, last turn: 2x in 1 runs; those runs ended: submit_for_review 1"), "{report}");
        assert!(report.contains("context elision: old tool output dropped to fit the window: never fired"), "{report}");
        assert!(report.contains("stall watchdog (stops a run that goes silent): stopped runs on T-002"), "{report}");
        assert!(report.contains("| coder | 1 | submit_for_review 1 | 12 |"), "{report}");

        // A later retro only looks at what happened since.
        let later = build(&log, &[], &[], vec![], None, Some(at(95)), at(100));
        assert!(
            later.contains("No tasks finished")
                && later.contains("No reviews")
                && later.contains("None in this period"),
            "{later}"
        );
    }

    #[test]
    fn since_takes_a_date_or_a_time() {
        assert_eq!(parse_since("2026-12-14"), Some(Utc.with_ymd_and_hms(2026, 12, 14, 0, 0, 0).unwrap()));
        assert_eq!(
            parse_since("2026-12-14T09:30:00+01:00"),
            Some(Utc.with_ymd_and_hms(2026, 12, 14, 8, 30, 0).unwrap())
        );
        assert_eq!(parse_since("yesterday"), None);
        assert_eq!(parse_since(""), None);
    }

    #[test]
    fn context_sources_rank_tools_by_their_share_of_output() {
        let usage = |p: u64, c: u64| {
            format!(
                r#"{{"at":"x","event":{{"type":"usage","prompt_tokens":{p},"completion_tokens":1,"cached_tokens":{c}}}}}"#
            )
        };
        let out = |name: &str, n: usize| {
            format!(r#"{{"at":"x","event":{{"type":"tool_output","name":"{name}","output":"{}"}}}}"#, "a".repeat(n))
        };
        let text = [
            usage(1_000, 0),
            out("read_file", 6_000),
            usage(30_000, 900),
            out("run_command", 2_000),
            out("red-green", 50_000),
            usage(20_000, 20_000),
        ]
        .join("\n");
        let run = parse_run("T-001", "20261204-101500-coder.jsonl", &text).unwrap();
        assert_eq!((run.tokens_in, run.tokens_cached, run.peak_prompt_tokens), (51_000, 20_900, 30_000));
        assert!(!run.context_by_tool.contains_key("red-green"), "the proof is never shown to the model");

        let report = context_sources(&[run]);
        assert!(report.contains("coder 30k median, 30k max"), "{report}");
        assert!(report.contains("- coder: 1k tokens median."), "{report}");
        let rows: Vec<&str> =
            report.lines().filter(|l| l.starts_with("| read_file") || l.starts_with("| run_command")).collect();
        assert_eq!(rows, ["| read_file | 75% | 2k | 1 |", "| run_command | 25% | 0k | 1 |"], "{report}");
        assert!(context_sources(&[]).contains("No tool output"));
    }

    #[test]
    fn input_tokens_by_role_and_size_with_the_largest_runs() {
        let run = |ticket: &str, size: Size, min: i64, tokens_in: u64, cached: u64| {
            let mut t = tr(ticket, Some(Status::InProgress), Status::Review, min, "agent:coder");
            t.size = Some(size);
            (t.tokens_in, t.tokens_cached) = (tokens_in, cached);
            t
        };
        let log = [
            run("T-001", Size::S, 1, 100_000, 50_000),
            run("T-002", Size::S, 2, 300_000, 0),
            run("T-003", Size::S, 3, 200_000, 100_000),
            run("T-004", Size::L, 4, 1_700_000, 0),
            tr("T-005", Some(Status::Todo), Status::InProgress, 5, "dibber"),
        ];
        let recent: Vec<&Transition> = log.iter().collect();
        let report = input_tokens(&recent);
        assert!(report.contains("| coder | S | 3 | 200k | 300k | 300k | 25% |"), "{report}");
        assert!(report.contains("| coder | L | 1 | 1700k | 1700k | 1700k | 0% |"), "{report}");
        let largest: Vec<&str> = report.lines().filter(|l| l.starts_with("- T-")).collect();
        assert_eq!(largest.len(), 3, "{report}");
        assert!(largest[0].starts_with("- T-004 (coder): 1700k in"), "{report}");
        assert!(largest[1].starts_with("- T-002"), "{report}");
        assert!(input_tokens(&[]).contains("No token counts"));
    }

    #[test]
    fn calibration_moves_guesses_toward_what_really_happened() {
        let cfg = crate::config::ForecastConfig::default(); // S 25m, M 60m, L 150m, waits 30m
        let done = |size: Size, agent_min: f64, human_min: f64| TicketHistory {
            kind: Kind::Task,
            size: Some(size),
            status: Status::Done,
            split: metrics::TimeSplit { agent_secs: agent_min * 60.0, queue_secs: 0.0, human_secs: human_min * 60.0 },
            created: at(0),
            coder_runs: 1,
            done: Some(at(10)),
        };
        let mut hist = BTreeMap::new();
        for (i, m) in [40.0, 50.0, 60.0].iter().enumerate() {
            hist.insert(format!("T-00{i}"), done(Size::S, *m, 30.0));
        }
        hist.insert("T-010".into(), done(Size::M, 500.0, 31.0)); // one M ticket: not enough to measure M
        let tweaks = calibrate(&hist, &cfg);
        let get = |k: &str| tweaks.iter().find(|t| t.key == k).map(|t| t.new);
        assert_eq!(get("s_minutes"), Some(50.0), "{tweaks:?}");
        assert_eq!(get("m_minutes"), Some(120.0), "unmeasured sizes scale like S did (x2)");
        assert_eq!(get("l_minutes"), Some(300.0));
        assert_eq!(get("xs_minutes"), Some(20.0));
        assert_eq!(get("human_minutes"), None, "30m is already right");
        assert!(calibration_text(&tweaks).unwrap().contains("`s_minutes`: 25 -> 50 (median of 3 finished S tickets)"));

        hist.retain(|k, _| k == "T-010");
        assert!(calibrate(&hist, &cfg).is_empty(), "too little history");
    }

    #[test]
    fn churn_counts_ticket_commits_and_skips_dibber_files() {
        let log = "@@T-002: Shrink the parser\n3\t40\tsrc/parse.js\n\n\
                   @@dibber: T-002 merging -> done\n5\t1\t.dibber/tickets/T-002.md\n\n\
                   @@T-001: Add login\n120\t2\tsrc/login.js\n10\t0\t.dibber/x.md\n-\t-\tlogo.png\n\n\
                   @@Merge pull request #4\n9\t9\tsrc/other.js\n";
        let t = parse_numstat_log(log);
        assert_eq!(t, [("T-001".to_string(), 120, 2), ("T-002".to_string(), 3, 40)]);
        let c = Churn { tickets: t, largest: vec![("src/login.js".into(), 400)] };
        let text = churn_section(&c);
        assert!(text.contains("2 tickets added 123 lines and removed 42: 34 removed per 100 added."), "{text}");
        assert!(text.contains("left the code smaller: T-002."), "{text}");
        assert!(text.contains("`src/login.js` 400 lines"), "{text}");
        assert!(generated("web/package-lock.json") && generated("Cargo.lock") && !generated("src/lock.rs"));
    }
}
