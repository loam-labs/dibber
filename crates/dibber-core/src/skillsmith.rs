//! The skillsmith: project skills that are learned, earned and pruned.
//!
//! Skills an agent writes tend to help less than skills a person writes, so
//! here adding a skill is hard and retiring one is routine:
//!
//! - **Measured.** `report` reads the run transcripts (`.dibber/runs/`) and,
//!   for every skill, counts the runs it was offered in and loaded in, how
//!   those runs ended compared with runs that didn't load it, and how often
//!   its `watch` text showed up before and since it was added. It raises
//!   flags (unused, trial over, no effect, worse, stale) and lists repeated
//!   work that might deserve a skill. No model is involved.
//! - **Evidence-gated.** `propose_skills` refuses a new skill unless it cites
//!   at least three real runs, says what to watch for, and says why a line in
//!   AGENTS.md wouldn't do. One new skill per run; retiring is unlimited.
//! - **Approved, on trial.** Each proposal is a backlog ticket. Approving it
//!   (`apply`) is the only way Dibber writes a skill, and only under
//!   `.agents/skills/` (the open Agent Skills folder, see `skills.rs`). That
//!   folder is code, not Dibber state, so the change is committed on the
//!   proposal's own branch and merged like any ticket (locally or as a PR).
//!   A new skill starts as `dibber-status: trial`; when the trial is over,
//!   the next run must propose keeping or retiring it.
//! - **Undoable.** Retiring copies the folder to `.dibber/skills/retired/`
//!   (where no agent tool loads it) and deletes it on the branch; a built-in
//!   or global skill is listed in `[skills] disabled` instead.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use chrono::{DateTime, NaiveDate, Utc};
use serde::Serialize;
use serde_json::{Value, json};

use crate::config::{DIBBER_DIR, ProjectConfig, SkillsConfig};
use crate::retro;
use crate::skills::{self, Skill, Source};
use crate::ticket::{Kind, Priority, SkillAction, SkillChange, Status, Ticket, sections};
use crate::tools::{Tool, ToolCtx, ToolResult, truncate};
use crate::workflow::{Outcome, SkillDraft};

/// The report must leave the model room to work.
const MAX_REPORT: usize = 20_000;
/// Runs a new skill must cite.
pub const MIN_EVIDENCE_RUNS: usize = 3;
/// New skills per run (retiring, keeping and updating are not capped this way).
const MAX_ADDS: usize = 1;
const MAX_CHANGES: usize = 10;
const MAX_BODY: usize = 6_000;
/// Repeated work: a command in this many runs, an error in this many runs.
const REPEAT_RUNS: usize = 3;
/// "Worse": at least this many runs on each side, and this much more often bad.
const MIN_COMPARE: usize = 5;
const WORSE_BY: f64 = 0.25;

fn runs_dir(repo: &Path) -> PathBuf {
    repo.join(DIBBER_DIR).join("runs")
}

fn proposed_dir(repo: &Path) -> PathBuf {
    skills::state_dir(repo).join("proposed")
}

fn retired_dir(repo: &Path) -> PathBuf {
    skills::state_dir(repo).join("retired")
}

/// Where a proposal's draft waits: `.dibber/skills/proposed/<ticket>.md`.
/// Editing it before approving changes what gets added.
pub fn draft_path(repo: &Path, ticket: &str) -> PathBuf {
    proposed_dir(repo).join(format!("{ticket}.md"))
}

/// Skill names are folder names (the Agent Skills rule): lowercase letters,
/// digits and single dashes.
pub fn check_name(name: &str) -> Result<()> {
    if !skills::valid_name(name) {
        bail!("skill name {name:?}: use 1-64 lowercase letters, digits and single dashes, e.g. 'run-e2e-tests'");
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// What the transcripts show
// ---------------------------------------------------------------------------

/// One run, as far as skills are concerned.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct RunFacts {
    /// `<ticket>/<stamp>-<role>`, the id proposals cite.
    pub id: String,
    pub role: String,
    pub at: DateTime<Utc>,
    /// Ended badly: escalated, failed, out of turns, or never finished.
    pub bad: bool,
    /// Skills listed in its system prompt.
    pub offered: BTreeSet<String>,
    /// Skills it loaded with `use_skill`.
    pub used: BTreeSet<String>,
    /// `run_command` lines (whitespace collapsed) and whether each failed.
    pub commands: Vec<(String, bool)>,
    /// Tool errors, digits masked so the same error matches across runs.
    pub errors: BTreeSet<String>,
    pub searches: BTreeSet<String>,
    /// Every tool call and output, lowercased, for `watch` matching.
    pub text: String,
}

/// Run id from a transcript's place: `T-003` + `20261204-101500-coder.jsonl`.
fn run_id(ticket: &str, file_name: &str) -> String {
    format!("{ticket}/{}", file_name.trim_end_matches(".jsonl"))
}

/// Read one transcript.
pub fn parse_run(ticket: &str, file_name: &str, text: &str) -> Option<RunFacts> {
    let run = retro::parse_run(ticket, file_name, text)?;
    let bad = run.out_of_turns || matches!(run.outcome.as_str(), "escalate" | "failed" | "unfinished" | "unknown");
    let mut f = RunFacts { id: run_id(ticket, file_name), role: run.role, at: run.at, bad, ..RunFacts::default() };
    let mut pending: Option<(String, Value)> = None;
    for line in text.lines() {
        let Ok(v) = serde_json::from_str::<Value>(line) else { continue };
        let e = &v["event"];
        let str_of = |k: &str| e[k].as_str().unwrap_or("").to_string();
        match e["type"].as_str().unwrap_or("") {
            "started" => f.offered = offered_in(&str_of("system_prompt")),
            "tool_call" => {
                let (name, args) = (str_of("name"), str_of("arguments"));
                f.text.push_str(&args.to_lowercase());
                f.text.push('\n');
                let args: Value = serde_json::from_str(&args).unwrap_or(Value::Null);
                let arg = |k: &str| args[k].as_str().unwrap_or("").trim().to_string();
                match name.as_str() {
                    "use_skill" if !arg("name").is_empty() => {
                        f.used.insert(arg("name").trim_end_matches(".md").to_string());
                    }
                    "web_search" if !arg("query").is_empty() => {
                        f.searches.insert(arg("query").to_lowercase());
                    }
                    _ => {}
                }
                pending = Some((name, args));
            }
            "tool_output" => {
                let out = str_of("output");
                f.text.push_str(&out.to_lowercase());
                f.text.push('\n');
                if out.starts_with("error:") {
                    f.errors.insert(mask_digits(&clip(out.lines().next().unwrap_or(""), 140)));
                }
                if let Some((name, args)) = pending.take()
                    && name == "run_command"
                    && let Some(cmd) = args["command"].as_str()
                {
                    let failed = !out.starts_with("exit code: 0") && !out.starts_with("still running after ");
                    f.commands.push((normalize(cmd), failed));
                }
            }
            _ => {}
        }
    }
    Some(f)
}

/// Skill names in a system prompt's "# Skills" index (`- `name`: summary`).
fn offered_in(system_prompt: &str) -> BTreeSet<String> {
    let Some(start) = system_prompt.find("\n# Skills\n") else { return BTreeSet::new() };
    system_prompt[start + 1..]
        .lines()
        .skip(1)
        .take_while(|l| !l.starts_with("# "))
        .filter_map(|l| l.strip_prefix("- `")?.split_once('`').map(|(n, _)| n.to_string()))
        .collect()
}

fn normalize(cmd: &str) -> String {
    clip(&cmd.split_whitespace().collect::<Vec<_>>().join(" "), 120)
}

fn mask_digits(s: &str) -> String {
    s.chars().map(|c| if c.is_ascii_digit() { '#' } else { c }).collect()
}

fn clip(s: &str, max: usize) -> String {
    if s.chars().count() <= max {
        return s.to_string();
    }
    format!("{}...", s.chars().take(max).collect::<String>())
}

/// Every transcript, oldest first.
pub fn load_runs(repo: &Path) -> Vec<RunFacts> {
    let mut runs = vec![];
    retro::for_each_transcript(&runs_dir(repo), None, |ticket, name, text| {
        runs.extend(parse_run(ticket, name, text));
    });
    runs.sort_by_key(|r| r.at);
    runs
}

// ---------------------------------------------------------------------------
// The scorecard
// ---------------------------------------------------------------------------

/// Why a skill is flagged for review.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Flag {
    /// Offered in many runs, never loaded.
    Unused,
    /// On trial for long enough: decide keep or retire.
    TrialOver,
    /// Its `watch` text didn't get rarer.
    NoEffect,
    /// Runs that load it end badly clearly more often than runs that don't.
    Worse,
    /// It names paths that no longer exist.
    Stale(Vec<String>),
}

impl Flag {
    fn line(&self) -> String {
        match self {
            Flag::Unused => "unused: never loaded; propose `retire`".into(),
            Flag::TrialOver => "trial over: propose `keep` or `retire` from these numbers".into(),
            Flag::NoEffect => "no effect: its watch text is not rarer since it was added; propose `retire` (or `update` with a reason)".into(),
            Flag::Worse => "worse: runs that load it end badly more often; propose `retire` (or `update` with a reason)".into(),
            Flag::Stale(paths) => format!("stale: names paths that no longer exist ({}); propose `update` or `retire`", paths.join(", ")),
        }
    }
}

/// A skill's scorecard: where it comes from, its status and how it is used.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Card {
    pub name: String,
    pub source: Source,
    pub status: String,
    pub offered: usize,
    pub loaded: usize,
    pub last_used: Option<DateTime<Utc>>,
    /// Offered since it was added (the trial's clock).
    pub offered_since_added: usize,
    /// (bad, total) for runs that loaded it and offered runs that didn't.
    pub bad_loaded: (usize, usize),
    pub bad_not: (usize, usize),
    /// (runs with the watch text, runs) before and since it was added.
    pub watch_before: (usize, usize),
    pub watch_since: (usize, usize),
    pub flags: Vec<Flag>,
}

fn rate((n, of): (usize, usize)) -> f64 {
    if of == 0 { 0.0 } else { n as f64 / of as f64 }
}

fn added_at(s: &Skill) -> Option<DateTime<Utc>> {
    let d = NaiveDate::parse_from_str(&s.added, "%Y-%m-%d").ok()?;
    Some(d.and_hms_opt(0, 0, 0)?.and_utc())
}

/// Judge one skill from the runs.
pub fn card(repo: &Path, s: &Skill, runs: &[RunFacts], cfg: &SkillsConfig) -> Card {
    let added = added_at(s);
    let watch = s.watch.to_lowercase();
    let mut c = Card { name: s.name.clone(), source: s.source, status: s.status.clone(), ..Card::default() };
    for r in runs {
        let since = added.is_none_or(|a| r.at >= a);
        if !watch.is_empty() {
            let hit = usize::from(r.text.contains(&watch));
            let side = if since { &mut c.watch_since } else { &mut c.watch_before };
            *side = (side.0 + hit, side.1 + 1);
        }
        if !r.offered.contains(&s.name) {
            continue;
        }
        c.offered += 1;
        c.offered_since_added += usize::from(since);
        let side = if r.used.contains(&s.name) {
            c.loaded += 1;
            c.last_used = Some(r.at);
            &mut c.bad_loaded
        } else {
            &mut c.bad_not
        };
        *side = (side.0 + usize::from(r.bad), side.1 + 1);
    }
    let project = s.source == Source::Project;
    let worse =
        c.bad_loaded.1 >= MIN_COMPARE && c.bad_not.1 >= MIN_COMPARE && rate(c.bad_loaded) - rate(c.bad_not) >= WORSE_BY;
    if project && c.offered >= cfg.unused_after as usize && c.loaded == 0 {
        c.flags.push(Flag::Unused);
    }
    let trial_done = c.offered_since_added >= cfg.trial_runs as usize;
    if project && s.status == "trial" && trial_done {
        c.flags.push(Flag::TrialOver);
    }
    if project
        && trial_done
        && added.is_some()
        && c.watch_before.1 >= REPEAT_RUNS
        && c.watch_before.0 > 0
        && rate(c.watch_since) >= rate(c.watch_before) * 0.75
    {
        c.flags.push(Flag::NoEffect);
    }
    if worse {
        c.flags.push(Flag::Worse);
    }
    if project {
        let missing = missing_paths(repo, &s.body);
        if !missing.is_empty() {
            c.flags.push(Flag::Stale(missing));
        }
    }
    c
}

/// Repo paths a skill names in backticks (`src/app.rs:42`) that don't exist.
fn missing_paths(repo: &Path, body: &str) -> Vec<String> {
    let mut out = vec![];
    for (i, part) in body.split('`').enumerate() {
        let token = part.trim();
        let looks_like_path = i % 2 == 1
            && token.contains('/')
            && !token.contains(char::is_whitespace)
            && !token.contains("://")
            && !token.starts_with('/')
            && !token.starts_with('~')
            && !token.chars().any(|c| "<>{}*$|".contains(c));
        if !looks_like_path {
            continue;
        }
        // `src/app.rs:42` -> `src/app.rs`
        let path = token.split(':').next().unwrap_or(token).trim_start_matches("./");
        if !path.is_empty() && !repo.join(path).exists() && !out.iter().any(|p| p == path) {
            out.push(path.to_string());
        }
    }
    out
}

/// What the skillsmith works from: how each skill does, and the work that keeps repeating.
pub fn report(repo: &Path, project: &ProjectConfig, now: DateTime<Utc>) -> String {
    build(repo, &skills::all(repo), &load_runs(repo), &project.skills, now)
}

/// The report from data already loaded (for tests).
pub fn build(
    repo: &Path,
    all: &BTreeMap<String, Skill>,
    runs: &[RunFacts],
    cfg: &SkillsConfig,
    now: DateTime<Utc>,
) -> String {
    let mut parts = vec![format!(
        "{} agent runs on record (transcripts are local to this machine). Trial length: {} offered runs; \
         unused after {} offered runs with no load.",
        runs.len(),
        cfg.trial_runs,
        cfg.unused_after
    )];

    let cards: Vec<Card> =
        all.values().filter(|s| !cfg.disabled.contains(&s.name)).map(|s| card(repo, s, runs, cfg)).collect();
    let mut table = vec![
        "## Skills".to_string(),
        String::new(),
        "| skill | from | status | offered | loaded | last used | bad runs: loaded / not | watch: before / since |"
            .into(),
        "|---|---|---|---|---|---|---|---|".into(),
    ];
    for c in &cards {
        let from = match c.source {
            Source::Builtin => "built-in",
            Source::Legacy => "legacy .dibber/skills",
            Source::Global => "~/.agents",
            Source::ProjectCompat => ".claude (read only)",
            Source::Project => "project",
        };
        let status = if c.status.is_empty() { "kept".to_string() } else { c.status.clone() };
        let last = c.last_used.map_or("never".to_string(), |t| format!("{}d ago", (now - t).num_days()));
        let pct = |(n, of): (usize, usize)| if of == 0 { "-".to_string() } else { format!("{n}/{of}") };
        let watch = if c.watch_before.1 + c.watch_since.1 == 0 {
            "-".to_string()
        } else {
            format!("{} / {}", pct(c.watch_before), pct(c.watch_since))
        };
        table.push(format!(
            "| `{}` | {from} | {status} | {} | {} | {last} | {} / {} | {watch} |",
            c.name,
            c.offered,
            c.loaded,
            pct(c.bad_loaded),
            pct(c.bad_not)
        ));
    }
    if !cfg.disabled.is_empty() {
        table.push(String::new());
        table.push(format!("Switched off in `[skills] disabled`: {}.", cfg.disabled.join(", ")));
    }
    parts.push(table.join("\n"));

    let flagged: Vec<String> =
        cards.iter().flat_map(|c| c.flags.iter().map(move |f| format!("- `{}`: {}", c.name, f.line()))).collect();
    parts.push(if flagged.is_empty() {
        "## Flags\n\nNone. Nothing needs retiring or a decision.".into()
    } else {
        format!("## Flags (deal with these first)\n\n{}", flagged.join("\n"))
    });

    parts.push(repeated(runs));
    truncate(&parts.join("\n\n"), MAX_REPORT)
}

/// Work that showed up in several runs: candidates for a skill (or for a
/// context.md line, or a check).
fn repeated(runs: &[RunFacts]) -> String {
    // command -> (runs, failures, example run ids)
    let mut commands: BTreeMap<&str, (BTreeSet<&str>, usize)> = BTreeMap::new();
    let mut errors: BTreeMap<&str, BTreeSet<&str>> = BTreeMap::new();
    let mut searches: BTreeMap<&str, BTreeSet<&str>> = BTreeMap::new();
    for r in runs {
        for (cmd, failed) in &r.commands {
            let e = commands.entry(cmd).or_default();
            e.0.insert(&r.id);
            e.1 += usize::from(*failed);
        }
        for e in &r.errors {
            errors.entry(e).or_default().insert(&r.id);
        }
        for q in &r.searches {
            searches.entry(q).or_default().insert(&r.id);
        }
    }
    let examples = |ids: &BTreeSet<&str>| ids.iter().rev().take(3).copied().collect::<Vec<_>>().join(", ");
    let mut out = vec!["## Repeated work (only a lead: check the transcripts before proposing)".to_string()];
    let mut cmds: Vec<_> = commands.iter().filter(|(_, (ids, _))| ids.len() >= REPEAT_RUNS).collect();
    cmds.sort_by_key(|(_, (ids, fails))| std::cmp::Reverse((*fails, ids.len())));
    if !cmds.is_empty() {
        out.push(String::new());
        out.push(format!("Commands run in {REPEAT_RUNS}+ runs (failures first):"));
        for (cmd, (ids, fails)) in cmds.iter().take(12) {
            out.push(format!("- `{cmd}`: {} runs, failed {fails}x (e.g. {})", ids.len(), examples(ids)));
        }
    }
    let mut errs: Vec<_> = errors.iter().filter(|(_, ids)| ids.len() >= REPEAT_RUNS).collect();
    errs.sort_by_key(|(_, ids)| std::cmp::Reverse(ids.len()));
    if !errs.is_empty() {
        out.push(String::new());
        out.push(format!("Tool errors in {REPEAT_RUNS}+ runs:"));
        for (e, ids) in errs.iter().take(10) {
            out.push(format!("- {e} ({} runs, e.g. {})", ids.len(), examples(ids)));
        }
    }
    let qs: Vec<_> = searches.iter().filter(|(_, ids)| ids.len() >= 2).take(10).collect();
    if !qs.is_empty() {
        out.push(String::new());
        out.push("Web searches made in 2+ runs:".into());
        for (q, ids) in qs {
            out.push(format!("- \"{q}\" ({} runs, e.g. {})", ids.len(), examples(ids)));
        }
    }
    if out.len() == 1 {
        out.push(String::new());
        out.push("Nothing repeats often enough yet.".into());
    }
    out.join("\n")
}

// ---------------------------------------------------------------------------
// propose_skills: the gate
// ---------------------------------------------------------------------------

/// The skillsmith's terminal tool. Checks its proposals against the
/// project's runs and skills before they reach the product manager.
pub struct ProposeSkills {
    repo: PathBuf,
}

impl ProposeSkills {
    /// A tool that checks proposals against the skills in `repo`.
    pub fn new(repo: &Path) -> Self {
        Self { repo: repo.to_path_buf() }
    }
}

impl Tool for ProposeSkills {
    fn name(&self) -> &str {
        "propose_skills"
    }
    fn description(&self) -> &str {
        "Finish: put your skill changes (possibly none) in the backlog for the product manager to approve. \
         Ends this run. Changes that don't meet the bar are refused with the reason, so you can fix them."
    }
    fn parameters(&self) -> Value {
        let item = json!({"type":"object","properties":{
            "action":{"type":"string","enum":["add","update","keep","retire"]},
            "name":{"type":"string","description":"The skill's name: lowercase letters, digits, dashes"},
            "summary":{"type":"string","description":"add/update: the one index line agents see. Start with the trigger: 'Before <situation>, load this: ...'"},
            "roles":{"type":"array","items":{"type":"string","enum":["refiner","coder","reviewer"]},"description":"add/update: who it is for (omit = all)"},
            "body":{"type":"string","description":format!("add/update: the guide. Steps first, then reference; under {MAX_BODY} characters")},
            "watch":{"type":"string","description":"add/update: short text from the transcripts this skill should make rarer, e.g. a failing command or error message"},
            "why":{"type":"string","description":"add: what agents did without it (wasted turns, failed commands). keep/retire/update: the scorecard numbers behind it"},
            "overlap":{"type":"string","description":"add: what AGENTS.md and existing skills already say about this, and why one line in AGENTS.md won't do"},
            "evidence":{"type":"array","items":{"type":"string"},"description":format!("Run ids from the report, e.g. 'T-003/20261204-101500-coder', each with what it shows. add needs {MIN_EVIDENCE_RUNS}+ runs")}
        },"required":["action","name","why"]});
        json!({"type":"object","properties":{
            "skills":{"type":"array","items":item},
            "notes":{"type":"string","description":"What you looked at, what you decided about each flag, and why"}
        },"required":["skills","notes"]})
    }
    fn is_terminal(&self) -> bool {
        true
    }
    fn run(&self, mut args: Value, _ctx: &ToolCtx) -> Result<ToolResult> {
        let obj = args.as_object_mut().context("arguments must be a JSON object")?;
        obj.insert("type".into(), json!("propose_skills"));
        let outcome: Outcome = serde_json::from_value(args)
            .context("invalid arguments for propose_skills; check the schema and call it again")?;
        if let Outcome::ProposeSkills { skills, .. } = &outcome {
            check(&self.repo, skills)?;
        }
        Ok(ToolResult::Finish(outcome))
    }
}

/// The bar a proposal must clear. Errors go back to the model to fix.
pub fn check(repo: &Path, drafts: &[SkillDraft]) -> Result<()> {
    if drafts.len() > MAX_CHANGES {
        bail!("at most {MAX_CHANGES} changes per run");
    }
    let adds = drafts.iter().filter(|d| d.action == SkillAction::Add).count();
    if adds > MAX_ADDS {
        bail!("at most {MAX_ADDS} new skill per run: keep the one with the strongest evidence");
    }
    let all = skills::all(repo);
    let mut seen = BTreeSet::new();
    for d in drafts {
        let name = d.name.trim();
        check_name(name)?;
        if !seen.insert(name) {
            bail!("`{name}` appears twice; one change per skill");
        }
        let it = all.get(name);
        let project = it.is_some_and(|s| s.source == Source::Project);
        if d.why.trim().is_empty() {
            bail!("`{name}`: say why, with numbers from the report");
        }
        match d.action {
            SkillAction::Add => {
                if project {
                    bail!("`{name}` is already a project skill: use `update`");
                }
                check_text(name, d)?;
                if d.watch.trim().is_empty() {
                    bail!(
                        "`{name}`: give `watch`, the text in transcripts this skill should make rarer, so its effect can be measured"
                    );
                }
                if d.overlap.trim().is_empty() {
                    bail!(
                        "`{name}`: give `overlap`: what AGENTS.md and existing skills already say, and why one AGENTS.md line won't do"
                    );
                }
                let runs = evidence_runs(repo, &d.evidence);
                if runs.len() < MIN_EVIDENCE_RUNS {
                    bail!(
                        "`{name}`: cite at least {MIN_EVIDENCE_RUNS} runs from the report that needed this know-how \
                         (found {}: {}). With less evidence, propose nothing",
                        runs.len(),
                        if runs.is_empty() { "none".into() } else { runs.join(", ") }
                    );
                }
            }
            SkillAction::Update => {
                if !project {
                    bail!("`{name}` is not a project skill; `update` only changes skills in .agents/skills/");
                }
                check_text(name, d)?;
            }
            SkillAction::Keep => {
                if !it.is_some_and(|s| project && s.status == "trial") {
                    bail!("`{name}` is not a project skill on trial; nothing to keep");
                }
            }
            SkillAction::Retire => {
                if it.is_none() {
                    bail!("no skill named `{name}`");
                }
            }
        }
    }
    Ok(())
}

fn check_text(name: &str, d: &SkillDraft) -> Result<()> {
    if d.summary.trim().is_empty() || d.body.trim().is_empty() {
        bail!("`{name}`: give `summary` and `body`");
    }
    if d.body.len() > MAX_BODY {
        bail!("`{name}`: the body is {} characters; keep it under {MAX_BODY}", d.body.len());
    }
    Ok(())
}

/// The evidence entries that name a real run (`<ticket>/<stamp>-<role>`), deduplicated.
fn evidence_runs(repo: &Path, evidence: &[String]) -> Vec<String> {
    let mut out: Vec<String> = vec![];
    for e in evidence {
        let id = e.split(|c: char| c.is_whitespace() || c == ',' || c == ';').next().unwrap_or("");
        let id = id.trim_end_matches(':').trim_end_matches(".jsonl");
        let Some((ticket, file)) = id.split_once('/') else { continue };
        if ticket.contains("..") || file.contains("..") || file.contains('/') {
            continue;
        }
        if runs_dir(repo).join(ticket).join(format!("{file}.jsonl")).is_file() && !out.iter().any(|x| x == id) {
            out.push(id.to_string());
        }
    }
    out
}

// ---------------------------------------------------------------------------
// Proposals and approval
// ---------------------------------------------------------------------------

/// SKILL.md frontmatter (Agent Skills spec), in a stable order. Dibber's
/// bookkeeping goes in `metadata` under `dibber-` keys, as the spec asks.
#[derive(Serialize)]
struct Front<'a> {
    name: &'a str,
    description: &'a str,
    metadata: BTreeMap<String, String>,
}

struct Meta<'a> {
    roles: &'a [String],
    origin: &'a str,
    added: &'a str,
    status: &'a str,
    watch: &'a str,
}

fn render(name: &str, description: &str, meta: &Meta, body: &str) -> String {
    let mut metadata = BTreeMap::new();
    let pairs = [
        ("roles", meta.roles.join(" ")),
        ("origin", meta.origin.to_string()),
        ("added", meta.added.to_string()),
        ("status", meta.status.to_string()),
        ("watch", meta.watch.to_string()),
    ];
    for (k, v) in pairs {
        if !v.trim().is_empty() {
            metadata.insert(format!("dibber-{k}"), v.trim().to_string());
        }
    }
    let front = Front { name, description, metadata };
    let yaml = serde_yaml::to_string(&front).expect("frontmatter serializes");
    format!("---\n{yaml}---\n\n{}\n", body.trim())
}

/// The file an add or update would write (an update keeps the skill's history).
pub fn draft_text(repo: &Path, d: &SkillDraft) -> String {
    let existing = skills::all(repo).remove(d.name.trim()).filter(|s| s.source == Source::Project);
    let (origin, added, status) = match &existing {
        Some(s) => (
            if s.origin.is_empty() { "human".to_string() } else { s.origin.clone() },
            s.added.clone(),
            if s.status.is_empty() { "kept".to_string() } else { s.status.clone() },
        ),
        // `added` is set when you approve it.
        None => ("skillsmith".to_string(), String::new(), "trial".to_string()),
    };
    let roles: Vec<String> = d.roles.iter().map(|r| r.trim().to_lowercase()).filter(|r| !r.is_empty()).collect();
    let meta = Meta { roles: &roles, origin: &origin, added: &added, status: &status, watch: d.watch.trim() };
    render(d.name.trim(), d.summary.trim(), &meta, &d.body)
}

/// A proposal becomes a backlog ticket; an add or update also writes its
/// draft to `skills/proposed/<id>.md`.
pub fn proposal(repo: &Path, id: String, d: &SkillDraft) -> Result<Ticket> {
    let name = d.name.trim().to_string();
    check_name(&name)?;
    let title = match d.action {
        SkillAction::Add => format!("Add skill `{name}`: {}", clip(d.summary.trim(), 80)),
        SkillAction::Update => format!("Update skill `{name}`"),
        SkillAction::Keep => format!("Keep skill `{name}` (trial over)"),
        SkillAction::Retire => format!("Retire skill `{name}`"),
    };
    let mut t = Ticket::new(id.clone(), &title, Kind::Proposal, Status::Backlog);
    t.meta.size = Some(crate::ticket::Size::XS);
    t.meta.priority = Some(Priority { value: 2, risk: 0, confidence: 0.5, rank_override: None, class: None });
    t.meta.skill = Some(SkillChange { name: name.clone(), action: d.action });
    t.set_section(sections::GOAL, d.why.trim());
    let mut context = vec![];
    if !d.watch.trim().is_empty() {
        context.push(format!("Watch: `{}`", d.watch.trim()));
    }
    if !d.overlap.trim().is_empty() {
        context.push(format!("Overlap: {}", d.overlap.trim()));
    }
    if !d.evidence.is_empty() {
        let ev: Vec<String> = d.evidence.iter().map(|e| format!("- {}", e.trim())).collect();
        context.push(format!("Evidence (runs in `.dibber/runs/`):\n{}", ev.join("\n")));
    }
    if matches!(d.action, SkillAction::Add | SkillAction::Update) {
        let text = draft_text(repo, d);
        let path = draft_path(repo, &id);
        std::fs::create_dir_all(proposed_dir(repo))?;
        std::fs::write(&path, &text)?;
        context.push(format!(
            "Draft: `.dibber/skills/proposed/{id}.md`. Edit it before approving to change what gets {}.",
            if d.action == SkillAction::Add { "added" } else { "written" }
        ));
        // Indented, so its own `##` headings stay inside this section.
        let shown: Vec<String> = text.lines().map(|l| format!("    {l}")).collect();
        t.set_section(sections::SKILL_DRAFT, shown.join("\n"));
    }
    let change = SkillChange { name: name.clone(), action: d.action };
    if writes_files(repo, &change) {
        context.push(format!(
            "Approving commits the change to `.agents/skills/{name}/` on this proposal's branch and merges it like \
             any ticket (a pull request in PR mode)."
        ));
    } else {
        context.push("Not a project skill: approving adds it to `[skills] disabled` in project.toml.".into());
    }
    context.push(format!("Proposed by the skillsmith ceremony on {}.", Utc::now().format("%Y-%m-%d")));
    t.set_section(sections::CONTEXT, context.join("\n\n"));
    Ok(t)
}

/// Set (or add) `metadata.dibber-<key>` in a SKILL.md, keeping the body and
/// every other key.
fn set_meta(text: &str, keys: &[(&str, &str)]) -> Result<String> {
    let text = text.replace("\r\n", "\n");
    let (yaml, body) = match text.strip_prefix("---\n").and_then(|rest| rest.split_once("\n---")) {
        Some((yaml, body)) => (yaml.to_string(), body.trim_start_matches('-').trim().to_string()),
        None => (String::new(), text.trim().to_string()),
    };
    let mut map: serde_yaml::Mapping = if yaml.trim().is_empty() {
        serde_yaml::Mapping::new()
    } else {
        serde_yaml::from_str(&yaml).context("the skill's frontmatter isn't valid YAML")?
    };
    let mut metadata = match map.remove("metadata") {
        Some(serde_yaml::Value::Mapping(m)) => m,
        _ => serde_yaml::Mapping::new(),
    };
    for (k, v) in keys {
        map.remove(*k); // an old top-level key would shadow nothing; drop it
        metadata.insert(format!("dibber-{k}").into(), (*v).into());
    }
    map.insert("metadata".into(), serde_yaml::Value::Mapping(metadata));
    Ok(format!("---\n{}---\n\n{body}\n", serde_yaml::to_string(&map)?))
}

/// Does approving this change write under `.agents/skills/` (so it needs a
/// branch and a merge)? Only retiring a built-in or global skill doesn't:
/// that is a `[skills] disabled` line in project.toml.
pub fn writes_files(repo: &Path, change: &SkillChange) -> bool {
    change.action != SkillAction::Retire
        || skills::project_dir(repo).join(&change.name).join(skills::SKILL_FILE).is_file()
}

fn copy_dir(from: &Path, to: &Path) -> Result<()> {
    std::fs::create_dir_all(to)?;
    for e in std::fs::read_dir(from)?.flatten() {
        let p = e.path();
        if p.is_dir() {
            copy_dir(&p, &to.join(e.file_name()))?;
        } else {
            std::fs::copy(&p, to.join(e.file_name()))?;
        }
    }
    Ok(())
}

/// You approved skill proposal `ticket`: change `<root>/.agents/skills/`.
/// `root` is the proposal's worktree (its branch is then merged like any
/// ticket's); `repo` is the main checkout, which holds the draft, the
/// retired copies and project.toml. Returns what changed, for the log. The
/// only code that writes skills.
pub fn apply(repo: &Path, root: &Path, ticket: &str, change: &SkillChange, today: NaiveDate) -> Result<String> {
    let name = change.name.as_str();
    check_name(name)?;
    let dir = skills::project_dir(root).join(name);
    let file = dir.join(skills::SKILL_FILE);
    let shown = format!(".agents/skills/{name}/{}", skills::SKILL_FILE);
    let today = today.format("%Y-%m-%d").to_string();
    match change.action {
        SkillAction::Add | SkillAction::Update => {
            let draft = draft_path(repo, ticket);
            let text =
                std::fs::read_to_string(&draft).with_context(|| format!("the draft {} is missing", draft.display()))?;
            let parsed = skills::parse(name, &text);
            if parsed.body.trim().is_empty() {
                bail!("the draft for `{name}` has no text");
            }
            let text = if change.action == SkillAction::Add { set_meta(&text, &[("added", &today)])? } else { text };
            std::fs::create_dir_all(&dir)?;
            std::fs::write(&file, text)?;
            std::fs::remove_file(&draft)?;
            Ok(format!(
                "{} `{shown}`{}.",
                if change.action == SkillAction::Add { "Added" } else { "Updated" },
                if parsed.status == "trial" { " (on trial)" } else { "" }
            ))
        }
        SkillAction::Keep => {
            let text = std::fs::read_to_string(&file).with_context(|| format!("no project skill `{name}`"))?;
            std::fs::write(&file, set_meta(&text, &[("status", "kept")])?)?;
            Ok(format!("Kept `{name}`: no longer on trial."))
        }
        SkillAction::Retire if file.is_file() => {
            let dest = retired_dir(repo).join(name);
            let _ = std::fs::remove_dir_all(&dest);
            copy_dir(&dir, &dest)?;
            let text = std::fs::read_to_string(dest.join(skills::SKILL_FILE))?;
            std::fs::write(dest.join(skills::SKILL_FILE), set_meta(&text, &[("retired", &today)])?)?;
            std::fs::remove_dir_all(&dir)?;
            Ok(format!(
                "Retired `{name}`: a copy is in `.dibber/skills/retired/{name}/` (move it back to `.agents/skills/` to restore it)."
            ))
        }
        SkillAction::Retire => {
            let mut disabled = ProjectConfig::load(repo)?.skills.disabled;
            if !disabled.iter().any(|d| d == name) {
                disabled.push(name.to_string());
            }
            let arr: toml_edit::Array = disabled.iter().map(String::as_str).collect();
            ProjectConfig::set_in_table(repo, "skills", "disabled", arr)?;
            Ok(format!("Switched off `{name}` for this project (`[skills] disabled` in project.toml)."))
        }
    }
}

#[cfg(test)]
mod tests {
    use chrono::TimeZone;

    use super::*;

    fn repo(tag: &str) -> PathBuf {
        let repo = std::env::temp_dir().join(format!("dibber-skillsmith-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&repo);
        crate::config::init_project(&repo).unwrap();
        repo
    }

    fn line(event: Value) -> String {
        json!({"at": "2026-12-01T00:00:00Z", "event": event}).to_string()
    }

    /// A transcript: offered skills, then tool calls and outputs, then an outcome.
    fn transcript(offered: &[&str], calls: &[(&str, Value, &str)], outcome: &str) -> String {
        let index: Vec<String> = offered.iter().map(|n| format!("- `{n}`: how to {n}")).collect();
        let prompt = format!("Preamble\n\n# Skills\n\nHow-to guides:\n{}\n\n# Project context\n\nx", index.join("\n"));
        let mut lines = vec![line(json!({"type":"started","system_prompt":prompt,"input":""}))];
        for (name, args, out) in calls {
            lines.push(line(json!({"type":"tool_call","name":name,"arguments":args.to_string()})));
            lines.push(line(json!({"type":"tool_output","name":name,"output":out})));
        }
        lines.push(line(json!({"type":"outcome","outcome":{"type":outcome}})));
        lines.join("\n")
    }

    fn write_run(repo: &Path, ticket: &str, file: &str, text: &str) {
        let dir = runs_dir(repo).join(ticket);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join(file), text).unwrap();
    }

    fn at(day: u32) -> DateTime<Utc> {
        Utc.with_ymd_and_hms(2026, 12, day, 10, 0, 0).unwrap()
    }

    fn facts(id: &str, day: u32, offered: &[&str], used: &[&str], bad: bool, text: &str) -> RunFacts {
        RunFacts {
            id: id.into(),
            role: "coder".into(),
            at: at(day),
            bad,
            offered: offered.iter().map(|s| s.to_string()).collect(),
            used: used.iter().map(|s| s.to_string()).collect(),
            text: text.into(),
            ..RunFacts::default()
        }
    }

    fn draft(action: SkillAction, name: &str) -> SkillDraft {
        SkillDraft {
            action,
            name: name.into(),
            summary: "Before running e2e tests, load this".into(),
            roles: vec!["coder".into()],
            body: "## Steps\n1. Start the db first.".into(),
            watch: "connection refused".into(),
            why: "3 runs lost 10 turns each to a refused connection".into(),
            overlap: "AGENTS.md says nothing about the db".into(),
            evidence: vec![],
        }
    }

    #[test]
    fn transcripts_show_offered_used_commands_and_errors() {
        let text = transcript(
            &["check-page", "writing-tests"],
            &[
                ("use_skill", json!({"name":"writing-tests"}), "# Skill: writing-tests"),
                ("run_command", json!({"command":"npm   test"}), "exit code: 1 (took 2.0s)\nfail"),
                ("read_file", json!({"path":"x"}), "error: no file x123"),
                ("web_search", json!({"query":"Vitest Timeout"}), "1. ..."),
            ],
            "escalate",
        );
        let f = parse_run("T-001", "20261201-100000-coder.jsonl", &text).unwrap();
        assert_eq!(f.id, "T-001/20261201-100000-coder");
        assert_eq!(f.offered, ["check-page", "writing-tests"].map(String::from).into());
        assert_eq!(f.used, ["writing-tests".to_string()].into());
        assert_eq!(f.commands, vec![("npm test".to_string(), true)]);
        assert!(f.errors.contains("error: no file x###"), "{:?}", f.errors);
        assert!(f.searches.contains("vitest timeout"));
        assert!(f.bad, "an escalation is a bad ending");
    }

    #[test]
    fn scorecard_flags_unused_trial_over_no_effect_worse_and_stale() {
        let repo = repo("flags");
        let cfg = SkillsConfig { trial_runs: 3, unused_after: 4, ..SkillsConfig::default() };
        let skill = |name: &str, status: &str, watch: &str, body: &str| Skill {
            name: name.into(),
            source: Source::Project,
            status: status.into(),
            added: "2026-12-05".into(),
            watch: watch.into(),
            body: body.into(),
            ..Skill::default()
        };
        // The watch text is in every run before and after the change.
        let mut runs: Vec<RunFacts> =
            (1..=4).map(|d| facts(&format!("T-1/{d}"), d, &[], &[], false, "connection refused")).collect();
        runs.extend((5..=9).map(|d| facts(&format!("T-2/{d}"), d, &["db"], &[], false, "connection refused")));
        let c = card(&repo, &skill("db", "trial", "connection refused", "Run `src/db.rs`."), &runs, &cfg);
        assert_eq!(c.offered, 5);
        assert_eq!(c.watch_before, (4, 4));
        assert!(
            c.flags.contains(&Flag::Unused) && c.flags.contains(&Flag::TrialOver) && c.flags.contains(&Flag::NoEffect)
        );
        assert!(c.flags.contains(&Flag::Stale(vec!["src/db.rs".into()])), "{:?}", c.flags);

        // Loaded in 5 runs that all went badly; 5 offered runs without it went fine.
        let mut runs: Vec<RunFacts> = (1..=5).map(|d| facts(&format!("a/{d}"), d, &["x"], &["x"], true, "")).collect();
        runs.extend((6..=10).map(|d| facts(&format!("b/{d}"), d, &["x"], &[], false, "")));
        let c = card(&repo, &skill("x", "kept", "", "Fine."), &runs, &cfg);
        assert_eq!(c.flags, vec![Flag::Worse]);

        // A built-in that nobody loads is situational, not flagged.
        let builtin = Skill { source: Source::Builtin, ..skill("merge-conflicts", "", "", "") };
        assert!(card(&repo, &builtin, &runs, &cfg).flags.is_empty());
        let _ = std::fs::remove_dir_all(&repo);
    }

    #[test]
    fn report_lists_skills_flags_and_repeated_commands() {
        let repo = repo("report");
        let mut all = BTreeMap::new();
        all.insert("db".to_string(), Skill { name: "db".into(), source: Source::Project, ..Skill::default() });
        let runs: Vec<RunFacts> = (1..=3)
            .map(|d| RunFacts {
                commands: vec![("npm run e2e".into(), true)],
                ..facts(&format!("T-{d}/run"), d, &["db"], &[], false, "")
            })
            .collect();
        let r = build(&repo, &all, &runs, &SkillsConfig::default(), at(20));
        assert!(r.contains("| `db` | project | kept | 3 | 0 | never |"), "{r}");
        assert!(r.contains("`npm run e2e`: 3 runs, failed 3x"), "{r}");
        assert!(r.contains("## Flags\n\nNone."), "{r}");
        let _ = std::fs::remove_dir_all(&repo);
    }

    #[test]
    fn adding_needs_real_runs_watch_and_overlap() {
        let repo = repo("gate");
        let mut d = draft(SkillAction::Add, "run-e2e");
        let err = |d: &SkillDraft| format!("{:#}", check(&repo, std::slice::from_ref(d)).unwrap_err());
        assert!(err(&d).contains("cite at least 3 runs"), "{}", err(&d));
        d.evidence = (1..=3).map(|i| format!("T-00{i}/20261201-10000{i}-coder: refused")).collect();
        assert!(err(&d).contains("found 0"), "runs that don't exist don't count");
        for i in 1..=3 {
            write_run(&repo, &format!("T-00{i}"), &format!("20261201-10000{i}-coder.jsonl"), "");
        }
        check(&repo, std::slice::from_ref(&d)).unwrap();
        assert!(err(&SkillDraft { watch: String::new(), ..d.clone() }).contains("give `watch`"));
        assert!(err(&SkillDraft { overlap: String::new(), ..d.clone() }).contains("give `overlap`"));
        assert!(err(&SkillDraft { name: "Bad Name".into(), ..d.clone() }).contains("lowercase"));
        let two = [d.clone(), SkillDraft { name: "other".into(), ..d.clone() }];
        assert!(format!("{:#}", check(&repo, &two).unwrap_err()).contains("at most 1 new skill"));
        // Retiring needs no evidence beyond a reason, but the skill must exist.
        check(&repo, &[SkillDraft { why: "unused in 30 runs".into(), ..draft(SkillAction::Retire, "check-page") }])
            .unwrap();
        assert!(err(&draft(SkillAction::Retire, "nope")).contains("no skill named"));
        assert!(err(&draft(SkillAction::Update, "check-page")).contains("not a project skill"));
        let _ = std::fs::remove_dir_all(&repo);
    }

    #[test]
    fn approving_adds_on_trial_then_keeps_then_retires_undoably() {
        let repo = repo("apply");
        let d = draft(SkillAction::Add, "run-e2e");
        let t = proposal(&repo, "T-009".into(), &d).unwrap();
        assert_eq!(t.meta.skill, Some(SkillChange { name: "run-e2e".into(), action: SkillAction::Add }));
        assert!(t.section(sections::SKILL_DRAFT).unwrap().contains("    ## Steps"), "indented");
        // The ticket survives a round trip although the draft has its own headings.
        assert_eq!(Ticket::parse(&t.to_markdown()).unwrap().meta.skill, t.meta.skill);
        assert!(draft_path(&repo, "T-009").is_file());

        let today = NaiveDate::from_ymd_opt(2026, 12, 6).unwrap();
        let change = t.meta.skill.clone().unwrap();
        assert!(writes_files(&repo, &change));
        // Here the worktree is the repo itself; the orchestrator passes the proposal's worktree.
        apply(&repo, &repo, "T-009", &change, today).unwrap();
        assert!(!draft_path(&repo, "T-009").exists());
        let file = skills::project_dir(&repo).join("run-e2e/SKILL.md");
        let text = std::fs::read_to_string(&file).unwrap();
        assert!(
            text.starts_with("---\nname: run-e2e\ndescription: Before running e2e tests"),
            "spec frontmatter:\n{text}"
        );
        assert!(text.contains("  dibber-added: 2026-12-06") && text.contains("  dibber-roles: coder"), "{text}");
        let s = skills::all(&repo).remove("run-e2e").unwrap();
        assert_eq!(
            (s.source, s.status.as_str(), s.origin.as_str(), s.added.as_str()),
            (Source::Project, "trial", "skillsmith", "2026-12-06")
        );
        assert_eq!(s.watch, "connection refused");
        assert!(skills::for_role(&repo, crate::workflow::Role::Coder).iter().any(|s| s.name == "run-e2e"));

        apply(&repo, &repo, "T-010", &SkillChange { name: "run-e2e".into(), action: SkillAction::Keep }, today)
            .unwrap();
        assert_eq!(skills::all(&repo)["run-e2e"].status, "kept");

        std::fs::create_dir_all(skills::project_dir(&repo).join("run-e2e/scripts")).unwrap();
        std::fs::write(skills::project_dir(&repo).join("run-e2e/scripts/up.sh"), "up").unwrap();
        apply(&repo, &repo, "T-011", &SkillChange { name: "run-e2e".into(), action: SkillAction::Retire }, today)
            .unwrap();
        assert!(!skills::all(&repo).contains_key("run-e2e"), "retired skills aren't loaded");
        assert!(!skills::project_dir(&repo).join("run-e2e").exists());
        let kept = retired_dir(&repo).join("run-e2e");
        assert!(kept.join("SKILL.md").is_file() && kept.join("scripts/up.sh").is_file(), "and can be moved back");

        // A built-in can't be deleted: it is switched off for the project.
        let builtin = SkillChange { name: "check-page".into(), action: SkillAction::Retire };
        assert!(!writes_files(&repo, &builtin), "no branch needed");
        apply(&repo, &repo, "T-012", &builtin, today).unwrap();
        assert_eq!(ProjectConfig::load(&repo).unwrap().skills.disabled, ["check-page"]);

        // Names are folder names: nothing escapes `.agents/skills/`.
        let bad = SkillChange { name: "../../evil".into(), action: SkillAction::Keep };
        assert!(apply(&repo, &repo, "T-013", &bad, today).is_err());
        let _ = std::fs::remove_dir_all(&repo);
    }

    #[test]
    fn update_keeps_the_skills_history() {
        let repo = repo("update");
        std::fs::create_dir_all(skills::project_dir(&repo).join("db")).unwrap();
        std::fs::write(
            skills::project_dir(&repo).join("db/SKILL.md"),
            "---\nname: db\ndescription: Old\nmetadata:\n  dibber-origin: human\n  dibber-added: 2026-11-01\n  dibber-status: kept\n---\nOld text.",
        )
        .unwrap();
        let d = SkillDraft { body: "New text.".into(), ..draft(SkillAction::Update, "db") };
        check(&repo, std::slice::from_ref(&d)).unwrap();
        let t = proposal(&repo, "T-020".into(), &d).unwrap();
        let today = NaiveDate::from_ymd_opt(2026, 12, 6).unwrap();
        apply(&repo, &repo, "T-020", t.meta.skill.as_ref().unwrap(), today).unwrap();
        let s = skills::all(&repo).remove("db").unwrap();
        assert_eq!(
            (s.body.as_str(), s.origin.as_str(), s.added.as_str(), s.status.as_str()),
            ("New text.", "human", "2026-11-01", "kept")
        );
        let _ = std::fs::remove_dir_all(&repo);
    }
}
