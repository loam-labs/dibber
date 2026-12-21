//! Onboarding: one setup run for a new project, shown as one card.
//!
//! Adding a project used to mean hand-editing `.dibber/project.toml` (checks,
//! `[preview]`, `[services]`) and filing setup tickets. Now one read-only run
//! of the onboarder (plus web research) proposes all of it:
//!
//! - **Proposed.** `propose_setup` is its only output: `checks`, `[preview]`,
//!   `[services]` and, when the repo has none, an AGENTS.md draft. It is
//!   refused with the reason if its shape is wrong, so the model can fix it.
//! - **Verified before you are asked.** Dibber (not the model) runs the
//!   proposed setup command and each check in a clean worktree of the base
//!   branch, with the scrubbed environment, and records pass or fail with the
//!   output's tail (`verify`). Services are not started, and the card says so.
//! - **One card.** `card` makes a single backlog proposal: each command with
//!   its result, the settings as TOML exactly as they will be written, what
//!   is kept because you already set it, the AGENTS.md draft and the notes.
//! - **Approved, then applied.** Approving (`apply`) writes the settings to
//!   project.toml with `toml_edit`, keeping your comments and every value you
//!   had already set, and the ticket is done. It is Dibber's own state, so it
//!   is committed with the other `.dibber/` changes. AGENTS.md is code: it is
//!   never written directly; approving files a normal chore (`agents_chore`)
//!   that agents build on a branch and that merges like any ticket. A
//!   `devcontainer.json` draft (for a repo with code and none) is the same:
//!   checked with `devcontainer.rs`'s parser before the card is shown, run
//!   (setup and checks) inside its container when Docker is there, and filed
//!   as the chore `DEVCONTAINER_TITLE` on approval.
//!
//! The autonomy dial never approves this card: it changes how every agent works.
//! It starts by itself whenever the project needs it (`due`): once the base
//! branch has code, and again when its setup files change. Failures retry with
//! backoff, then become a `setup_fix` ticket for the agents (`fix_for`).

use std::collections::BTreeMap;
use std::path::Path;

use anyhow::{Context, Result, bail};
use chrono::Utc;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};
use toml_edit::{DocumentMut, Item, Table, value};

use crate::agent;
use crate::config::{LspServer, Preview, ProjectConfig, ServiceConfig, ServiceScope};
use crate::ticket::{Kind, Priority, Size, Status, Ticket, sections};
use crate::tools::{Tool, ToolCtx, ToolResult};
use crate::workflow::Outcome;

/// The card's title.
pub const TITLE: &str = "Set up this project";
/// The chore approving the card files, for the AGENTS.md draft.
pub const AGENTS_TITLE: &str = "Add AGENTS.md";
/// The chore approving the card files, for the dev container draft.
pub const DEVCONTAINER_TITLE: &str = "Add a dev container";
/// Turn budget of the setup run (reading, a little research, one proposal).
pub const TURNS: u32 = 30;

const MAX_CHECKS: usize = 8;
const MAX_AGENTS_MD: usize = 8_000;
const MAX_PRODUCT_MD: usize = 4_000;
const MAX_DEVCONTAINER: usize = 4_000;
/// How much of a command's output the card shows.
const TAIL_LINES: usize = 12;
const TAIL_CHARS: usize = 800;

// ---------------------------------------------------------------------------
// What the onboarder proposes
// ---------------------------------------------------------------------------

/// `[preview]`: what the Run button and `check_page` use. Empty = not proposed.
#[derive(Serialize, Deserialize, Clone, PartialEq, Debug, Default)]
pub struct PreviewDraft {
    #[serde(default)]
    pub setup: String,
    #[serde(default)]
    pub start: String,
    #[serde(default)]
    pub url: String,
}

/// The onboarder's proposal, as it is stored on the card.
#[derive(Serialize, Deserialize, Clone, PartialEq, Debug, Default)]
pub struct SetupDraft {
    #[serde(default)]
    pub checks: Vec<String>,
    /// Formatter commands (`format` in project.toml): run after the coder's edits.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub format: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub preview: Option<PreviewDraft>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub services: BTreeMap<String, ServiceConfig>,
    /// Language servers for diagnostics after each edit (`[[lsp]]`).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub lsp: Vec<LspServer>,
    /// The AGENTS.md text (only proposed when the repo has none).
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub agents_md: String,
    /// A `.dibber/product.md` draft (only proposed when there is none).
    /// Approving writes it; it is never written over an existing file.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub product_md: String,
    /// A `.devcontainer/devcontainer.json` draft (only proposed when the repo
    /// has none). Image-based; already parsed by `devcontainer::parse`.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub devcontainer: String,
    /// What it looked at, what it couldn't settle.
    #[serde(default)]
    pub notes: String,
}

// ---------------------------------------------------------------------------
// When the setup run starts by itself
// ---------------------------------------------------------------------------
//
// Setup is not a one-time button. It runs whenever the project needs it:
// - a project nobody has set up, once the base branch has something to set
//   up (an empty repo waits for the first request's walking skeleton);
// - the base branch's setup files changed since the last run: a manifest or
//   lockfile appeared or went, or the dev container, CI, toolchain pins,
//   task runners or AGENTS.md changed.
// A run that fails is retried with backoff (`retry_after`); one that keeps
// failing files a `setup_fix` ticket for the agents instead of asking you.

/// What the base branch says about how the project is built.
#[derive(Clone, PartialEq, Eq, Debug, Default)]
pub struct Fingerprint {
    /// Stable hash of the setup files (see `SETUP_NAMES`, `SETUP_CONTENT`).
    pub hash: String,
    /// Nothing but meta files (README, LICENSE, `.dibber/`, docs): nothing to set up yet.
    pub empty: bool,
}

/// Files whose presence says how the project is built (a dependency bump
/// changes their content, not the toolchain, so only the path counts). A
/// trigger hint only: what the files mean is the onboarder's job.
const SETUP_NAMES: [&str; 33] = [
    "package.json",
    "deno.json",
    "deno.jsonc",
    "Cargo.toml",
    "pyproject.toml",
    "setup.py",
    "setup.cfg",
    "requirements.txt",
    "Pipfile",
    "environment.yml",
    "go.mod",
    "Gemfile",
    "pom.xml",
    "build.gradle",
    "build.gradle.kts",
    "settings.gradle",
    "settings.gradle.kts",
    "composer.json",
    "mix.exs",
    "pubspec.yaml",
    "Package.swift",
    "CMakeLists.txt",
    "meson.build",
    "build.zig",
    "stack.yaml",
    "dune-project",
    "flake.nix",
    "shell.nix",
    "go.work",
    "project.clj",
    "deps.edn",
    "build.sbt",
    "WORKSPACE",
];

/// Files whose content says how the project is built, tested or run.
const SETUP_CONTENT: [&str; 12] = [
    "AGENTS.md",
    "Makefile",
    "justfile",
    "Taskfile.yml",
    "Dockerfile",
    "docker-compose.yml",
    "compose.yaml",
    ".tool-versions",
    ".nvmrc",
    ".python-version",
    "rust-toolchain",
    "rust-toolchain.toml",
];

/// Folders whose every file counts by content: the dev container and CI.
const SETUP_DIRS: [&str; 4] = [".devcontainer/", ".github/workflows/", ".circleci/", ".gitlab-ci"];

/// Files that say nothing about the code, so a tree of only these is empty.
fn is_meta(path: &str) -> bool {
    let lower = path.to_ascii_lowercase();
    if [".dibber/", ".agents/", ".github/", "docs/", ".vscode/", ".idea/"].iter().any(|d| lower.starts_with(d)) {
        return true;
    }
    if lower.contains('/') {
        return false;
    }
    let stem = lower.split('.').next().unwrap_or("");
    lower.starts_with('.')
        || matches!(
            stem,
            "readme"
                | "license"
                | "licence"
                | "copying"
                | "notice"
                | "changelog"
                | "contributing"
                | "code_of_conduct"
                | "security"
                | "authors"
                | "agents"
                | "claude"
        )
}

/// How one tree entry counts: by path, by content, or not at all.
fn setup_line(path: &str, blob: &str) -> Option<String> {
    let name = path.rsplit('/').next().unwrap_or(path);
    let lock = name.ends_with(".lock") || name.contains("-lock.") || name.ends_with(".lockb") || name == "go.sum";
    let manifest = SETUP_NAMES.contains(&name)
        || lock
        || name.ends_with(".csproj")
        || name.ends_with(".fsproj")
        || name.ends_with(".sln")
        || name.ends_with(".cabal")
        || (!path.contains('/') && name.starts_with("requirements") && name.ends_with(".txt"));
    let by_content =
        (!path.contains('/') && SETUP_CONTENT.contains(&name)) || SETUP_DIRS.iter().any(|d| path.starts_with(d));
    if by_content {
        Some(format!("{path} {blob}"))
    } else if manifest && !path.split('/').any(|p| p == "node_modules" || p == "vendor") {
        Some(path.to_string())
    } else {
        None
    }
}

/// FNV-1a, 64 bit: stable across Rust versions and platforms (std's hasher isn't).
fn stable_hash(text: &str) -> String {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for b in text.bytes() {
        h ^= u64::from(b);
        h = h.wrapping_mul(0x0100_0000_01b3);
    }
    format!("{h:016x}")
}

/// The fingerprint of a tree given as (path, blob id) pairs.
pub fn fingerprint_of<'a>(entries: impl IntoIterator<Item = (&'a str, &'a str)>) -> Fingerprint {
    let mut lines = vec![];
    let mut empty = true;
    for (path, blob) in entries {
        empty &= is_meta(path);
        lines.extend(setup_line(path, blob));
    }
    lines.sort();
    Fingerprint { hash: stable_hash(&lines.join("\n")), empty }
}

/// The fingerprint of `rev` (the base branch). A branch with no commits yet is empty.
pub fn fingerprint(repo: &Path, rev: &str) -> Fingerprint {
    let Ok((true, out, _)) = crate::git::git_raw(repo, &["ls-tree", "-r", "-z", rev]) else {
        return Fingerprint { hash: stable_hash(""), empty: true };
    };
    // `<mode> <type> <blob>\t<path>`, NUL-separated.
    let entries = out.split('\0').filter_map(|e| {
        let (head, path) = e.split_once('\t')?;
        Some((path, head.split(' ').nth(2)?))
    });
    fingerprint_of(entries)
}

/// Why the setup run starts.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Why {
    /// Nobody has set the project up.
    New,
    /// The base branch's setup files changed since the last run.
    Changed,
    /// You asked for it.
    Asked,
    /// The base branch's checks fail because a tool or dependency is missing.
    Broken,
}

/// Does a failing check report look like the environment, not the code: a
/// program or module that isn't installed? Then setup, not a code fix, is
/// the likely cure. Errs towards "no" (a real failure goes to a ticket anyway).
pub fn missing_tool(report: &str) -> bool {
    const SIGNS: &[&str] = &[
        "command not found",
        "is not recognized as an internal or external command",
        "is not recognized as the name of a cmdlet",
        "exit code 127",
        "exit status 127",
        "no such file or directory: '",
        "cannot find module",
        "modulenotfounderror",
        "no module named",
        "could not find a version that satisfies",
        "error: could not find `cargo",
        "go: command not found",
        "executable file not found in $path",
        "unable to locate executable",
        "node_modules missing",
        "did you run `npm install`",
        "run `npm install`",
        "run `bundle install`",
        "run `pip install",
    ];
    let lower = report.to_lowercase();
    SIGNS.iter().any(|s| lower.contains(s))
}

/// Whether the setup run is due, and why.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Due {
    No,
    Run(Why),
    /// You set the project up by hand before setup had fingerprints: take
    /// today's base as the starting point instead of running.
    Baseline,
}

/// Does the project need the setup run, judging by its config and its base branch?
pub fn due(p: &ProjectConfig, now: &Fingerprint) -> Due {
    if now.empty {
        return Due::No; // nothing to set up yet: the walking skeleton brings it
    }
    let seen = p.onboarding.fingerprint.trim();
    if seen == now.hash {
        return Due::No;
    }
    if !seen.is_empty() {
        return Due::Run(Why::Changed);
    }
    let configured = !p.checks.is_empty() || p.preview.configured() || !p.preview.setup.trim().is_empty();
    if configured { Due::Baseline } else { Due::Run(Why::New) }
}

/// How many times a failing setup run is tried before it becomes a ticket.
pub const TRIES: u32 = 3;
/// At most this many setup-fix tickets are filed, ever: after that, setup
/// waits for its files to change.
pub const MAX_FIXES: usize = 2;

/// After `failures` failed runs in a row: wait this long, or None = stop
/// retrying and file a setup-fix ticket.
pub fn retry_after(failures: u32) -> Option<std::time::Duration> {
    use std::time::Duration;
    match failures {
        0 => Some(Duration::ZERO),
        1 => Some(Duration::from_secs(2 * 60)),
        2 => Some(Duration::from_secs(10 * 60)),
        _ => None,
    }
}

/// The setup run kept failing: what to do about it.
#[derive(Clone, PartialEq, Eq, Debug)]
pub enum Fix {
    /// File a setup-fix ticket for this fingerprint.
    File,
    /// One is already open: it holds the setup run.
    Open(String),
    /// Already tried for this tree, or too many tries overall: wait for the
    /// setup files to change.
    GiveUp,
}

/// Decide from the board's setup-fix tickets (fingerprint, open?, id).
pub fn fix_for<'a>(hash: &str, fixes: impl IntoIterator<Item = (&'a str, bool, &'a str)>) -> Fix {
    let fixes: Vec<_> = fixes.into_iter().collect();
    if let Some((_, _, id)) = fixes.iter().find(|(_, open, _)| *open) {
        return Fix::Open(id.to_string());
    }
    if fixes.iter().any(|(h, _, _)| *h == hash) || fixes.len() >= MAX_FIXES {
        return Fix::GiveUp;
    }
    Fix::File
}

/// The ticket that hands a setup that keeps failing to the agents: make the
/// project's build, test and run commands discoverable and working. Its
/// merge changes AGENTS.md, which runs setup again.
pub fn fix_ticket(id: String, hash: &str, errors: &[String]) -> Ticket {
    let mut t = Ticket::new(id, "Make this project's setup work", Kind::Task, Status::Todo);
    t.meta.setup_fix = Some(hash.to_string());
    t.meta.size = Some(Size::S);
    t.meta.priority = Some(Priority { value: 4, risk: 2, confidence: 0.8, rank_override: None, class: None });
    t.set_section(
        sections::GOAL,
        format!(
            "Dibber's setup run couldn't work out how to build, test and run this project ({} tries). Make it \
             discoverable: `AGENTS.md` at the root gives the commands to install dependencies, run the tests and \
             start the app, and each one works in a fresh clone. Fix what stops them working; don't invent checks \
             that prove nothing.",
            errors.len()
        ),
    );
    t.set_section(
        sections::ACCEPTANCE,
        "- GIVEN a fresh clone of the base branch WHEN the install and test commands in `AGENTS.md` run THEN they \
         succeed\n- GIVEN the app has something to look at WHEN its start command in `AGENTS.md` runs THEN it serves \
         on a port given by `$PORT`",
    );
    let list: Vec<String> = errors.iter().enumerate().map(|(i, e)| format!("{}. {}", i + 1, e.trim())).collect();
    t.set_section(
        sections::CONTEXT,
        format!(
            "How the setup runs ended:\n\n{}\n\nWhen this merges, Dibber runs setup again, reading your AGENTS.md.",
            list.join("\n")
        ),
    );
    t
}

/// Setup still fails after the agents' fix merged: the same fix ticket, but
/// it waits for your decision instead of going straight back to the agents.
pub fn fix_decision(id: String, hash: &str, errors: &[String]) -> Ticket {
    use crate::escalation::{Choice, Escalation};
    let mut t = fix_ticket(id, hash, errors);
    let e = Escalation::system(
        "The project's setup still fails after the agents worked on it once.",
        "Let the agents try again, or set it up yourself?",
        vec![
            Choice::new(
                "Agents try again on the strong tier",
                "Uses the stronger model. Setup runs again when the fix merges",
                Some(Status::Todo),
            ),
            Choice::new(
                "I'll fix the setup myself",
                "Dibber runs setup again when AGENTS.md, a manifest or the dev container changes",
                Some(Status::Dismissed),
            ),
        ],
    );
    t.append_section(sections::ESCALATIONS, &e.to_markdown());
    t.meta.escalation = Some(e);
    t.meta.resume_status = Some(Status::Todo);
    t.meta.status = Status::NeedsHuman;
    t
}

/// A rerun (the setup files changed) that would change nothing isn't worth
/// your attention: nothing to write, no draft, nothing failed.
pub fn worth_a_card(repo: &Path, project: &ProjectConfig, draft: &SetupDraft, ran: &[Ran]) -> bool {
    let (snippet, _) = plan(project, draft);
    !snippet.as_table().is_empty()
        || (!draft.agents_md.is_empty() && !has_agents_md(repo))
        || (!draft.product_md.is_empty() && !crate::product::path(repo).exists())
        || (!draft.devcontainer.is_empty() && !has_devcontainer(repo))
        || ran.iter().any(|r| r.verdict != Verdict::Passed)
}

/// A setup run on a project that was set up before found only agent tooling
/// to add (code diagnostics), which changes nothing that runs, and every
/// command passed: it is applied without a card.
pub fn only_agent_tooling(repo: &Path, project: &ProjectConfig, draft: &SetupDraft, ran: &[Ran]) -> bool {
    let (snippet, _) = plan(project, draft);
    let keys: Vec<&str> = snippet.as_table().iter().map(|(k, _)| k).collect();
    !keys.is_empty()
        && keys.iter().all(|k| *k == "lsp")
        && new_files(repo, draft).is_empty()
        && ran.iter().all(|r| r.verdict == Verdict::Passed)
}

/// The files a setup card would add, in plain words.
fn new_files(repo: &Path, draft: &SetupDraft) -> Vec<&'static str> {
    let mut out = vec![];
    if !draft.agents_md.is_empty() && !has_agents_md(repo) {
        out.push("AGENTS.md");
    }
    if !draft.devcontainer.is_empty() && !has_devcontainer(repo) {
        out.push("a dev container");
    }
    if !draft.product_md.is_empty() && !crate::product::path(repo).exists() {
        out.push("product goals");
    }
    out
}

/// The card's title: on a project that was set up before, what it would change.
fn card_title(repo: &Path, project: &ProjectConfig, draft: &SetupDraft) -> String {
    let set_up_before = !project.checks.is_empty() || project.preview.configured();
    if !set_up_before {
        return TITLE.to_string();
    }
    let (snippet, _) = plan(project, draft);
    let mut what: Vec<&str> = snippet
        .as_table()
        .iter()
        .map(|(k, _)| match k {
            "checks" => "checks",
            "format" => "formatting",
            "preview" => "the Run button",
            "services" => "services",
            "lsp" => "code diagnostics",
            _ => "settings",
        })
        .collect();
    what.extend(new_files(repo, draft));
    what.dedup();
    match what.split_last() {
        None => "Check the project setup".to_string(),
        Some((one, [])) => format!("Update the project setup: {one}"),
        Some((last, rest)) => format!("Update the project setup: {} and {last}", rest.join(", ")),
    }
}

/// Does the repo already have the instructions file agents read?
fn has_agents_md(repo: &Path) -> bool {
    repo.join("AGENTS.md").is_file()
}

/// Does the repo already define a dev container?
fn has_devcontainer(repo: &Path) -> bool {
    crate::devcontainer::find(repo).is_some()
}

/// The run's task: where to look, and what is already set (which is kept).
pub fn brief(repo: &Path, project: &ProjectConfig) -> String {
    let checks = if project.checks.is_empty() {
        "none".to_string()
    } else {
        project.checks.iter().map(|c| format!("`{c}`")).collect::<Vec<_>>().join(", ")
    };
    let p = &project.preview;
    let preview = if p.configured() || !p.setup.trim().is_empty() {
        format!("setup `{}`, start `{}`, url `{}`", p.setup, p.start, p.url)
    } else {
        "none".to_string()
    };
    let services = if project.services.is_empty() {
        "none".to_string()
    } else {
        project.services.keys().map(|n| format!("`{n}`")).collect::<Vec<_>>().join(", ")
    };
    let agents = if has_agents_md(repo) { "exists (propose no draft)" } else { "missing (propose a draft)" };
    let container = if has_devcontainer(repo) {
        "exists (propose no devcontainer)"
    } else {
        "missing (propose a devcontainer draft)"
    };
    let missing = !crate::product::path(repo).exists();
    let product = if missing { "missing (propose a draft)" } else { "exists (propose no draft)" };
    let requests = if missing { approved_requests(repo) } else { String::new() };
    format!(
        "Set up this project: find out how it is built, tested and run, then call `propose_setup`.\n\n\
         Already set in .dibber/project.toml (kept as it is):\n\
         - checks: {checks}\n- [preview]: {preview}\n- [services]: {services}\n\
         - AGENTS.md: {agents}\n- .dibber/product.md: {product}\n\
         - .devcontainer/devcontainer.json: {container}{requests}"
    )
}

/// The user stories the PM approved, for the product.md draft: a new
/// project's README says little, but its first request says what it is for.
fn approved_requests(repo: &Path) -> String {
    let Ok(board) = crate::board::Board::load(repo) else { return String::new() };
    let stories: Vec<String> = board
        .all()
        .filter(|t| {
            t.meta.kind == Kind::Request
                && matches!(t.meta.status, Status::FannedOut | Status::Acceptance | Status::Done)
        })
        .filter_map(|t| t.section(sections::USER_STORY).map(|s| format!("- {}: {}", t.meta.title, s.trim())))
        .take(5)
        .collect();
    if stories.is_empty() {
        return String::new();
    }
    format!(
        "\n\nRequests the product manager approved. They state what the product is for: \
         draft product.md's goals from them, and describe the product as it will be.\n{}",
        stories.join("\n")
    )
}

// ---------------------------------------------------------------------------
// propose_setup: the gate
// ---------------------------------------------------------------------------

const FIELDS: [&str; 9] =
    ["checks", "format", "preview", "services", "lsp", "agents_md", "product_md", "devcontainer", "notes"];
const SERVICE_FIELDS: [&str; 9] =
    ["image", "port", "env", "ready", "expose", "scope", "args", "command", "ready_timeout_secs"];

/// The onboarder's terminal tool: checks the shape of the proposal, so the
/// model fixes mistakes itself instead of the manager meeting them.
pub struct ProposeSetup {
    repo: std::path::PathBuf,
}

impl ProposeSetup {
    /// A tool that checks setup proposals against the repo at `repo`.
    pub fn new(repo: &Path) -> Self {
        Self { repo: repo.to_path_buf() }
    }
}

impl Tool for ProposeSetup {
    fn name(&self) -> &str {
        "propose_setup"
    }
    fn description(&self) -> &str {
        "Finish: propose this project's checks, preview (how to run the app), services, AGENTS.md and product.md drafts as one \
         card for the product manager. Dibber runs the setup command and every check before the card is shown. \
         Ends this run. A malformed proposal is refused with the reason, so you can fix it."
    }
    fn parameters(&self) -> Value {
        json!({"type":"object","properties":{
            "checks":{"type":"array","items":{"type":"string"},
                "description":format!("Commands that prove the code works (tests, type check, build, lint): fast, deterministic, non-interactive; one command line each; at most {MAX_CHECKS}. Prefer the project's own scripts and what its CI runs")},
            "format":{"type":"array","items":{"type":"string"},
                "description":"The project's formatter, one command line each (e.g. `ruff format .`, `npx biome format --write .`, `cargo fmt`), only when the project already uses one. Dibber runs it after the coder's edits and before the checks, so it is never a check"},
            "preview":{"type":"object","properties":{
                "setup":{"type":"string","description":"Idempotent command run first in a fresh checkout, e.g. installing dependencies"},
                "start":{"type":"string","description":"Starts the dev server on the port Dibber picks: it must use {port} or $PORT"},
                "url":{"type":"string","description":"Where the app answers, normally http://localhost:{port}/"}
            },"description":"How to run the app. Leave it out for a library or CLI with nothing to look at"},
            "services":{"type":"object","additionalProperties":{"type":"object","properties":{
                "image":{"type":"string","description":"Docker image with a pinned tag whose version you looked up, e.g. postgres:<version>"},
                "port":{"type":"integer","description":"The port the service listens on inside the container"},
                "env":{"type":"object","additionalProperties":{"type":"string"},"description":"Container environment"},
                "ready":{"type":"string","description":"Command run inside the container that succeeds once it is ready"},
                "expose":{"type":"object","additionalProperties":{"type":"string"},"description":"Env vars for the app and checks, e.g. DATABASE_URL = postgres://...@127.0.0.1:{port}/app"},
                "scope":{"type":"string","enum":["ticket","project"]},
                "args":{"type":"array","items":{"type":"string"}},
                "command":{"type":"array","items":{"type":"string"}},
                "ready_timeout_secs":{"type":"integer"}
            },"required":["image"]},"description":"Only backing services the app cannot run without, by name"},
            "lsp":{"type":"array","items":{"type":"object","properties":{
                "command":{"type":"array","items":{"type":"string"},"description":"Starts the language server on stdin/stdout, e.g. [\"typescript-language-server\", \"--stdio\"]"},
                "files":{"type":"array","items":{"type":"string"},"description":"Globs of the files it covers, e.g. [\"*.ts\", \"*.tsx\"]"},
                "language":{"type":"string","description":"The LSP languageId, when it isn't the file extension (e.g. typescript)"}
            },"required":["command","files"]},"description":"Language servers whose errors the coder sees after every edit: the project's usual one per language, only for languages it really uses"},
            "agents_md":{"type":"string","description":format!("A short AGENTS.md (under {MAX_AGENTS_MD} characters): build/test/run commands, layout, conventions you saw. Only when the repo has none")},
            "product_md":{"type":"string","description":format!("A draft of .dibber/product.md (under {MAX_PRODUCT_MD} characters) with the sections `## Vision`, `## Users`, `## Goals`, `## Non-goals`, `## Constitution`. Fill Vision and Users from the README. Write goals (`- G1: ...`, in priority order) ONLY if the README, the docs or the approved requests in your brief clearly state them; otherwise leave `## Goals` with a placeholder comment for the product manager. Only when .dibber/product.md doesn't exist")},
            "devcontainer":{"type":"string","description":format!("A .devcontainer/devcontainer.json (JSON, under {MAX_DEVCONTAINER} characters) so commands run in a container, only when the repo has none. Image-based: `image` with a pinned tag whose current version you looked up on the web (cite the source in `notes`; never from memory), plus `postCreateCommand` for installing dependencies if needed. No `features`, no `build`, no Compose. Dibber parses it and runs your setup and checks inside it when Docker is available")},
            "notes":{"type":"string","description":"What you looked at, what you could not settle, and why checks are empty if they are"}
        },"required":["notes"]})
    }
    fn is_terminal(&self) -> bool {
        true
    }
    fn run(&self, args: Value, _ctx: &ToolCtx) -> Result<ToolResult> {
        Ok(ToolResult::Finish(Outcome::ProposeSetup(Box::new(parse_args(&self.repo, &args)?))))
    }
}

/// A string field (missing or null = empty), trimmed.
fn text(obj: &Map<String, Value>, key: &str, what: &str) -> Result<String> {
    match obj.get(key) {
        None | Some(Value::Null) => Ok(String::new()),
        Some(Value::String(s)) => Ok(s.trim().to_string()),
        Some(_) => bail!("{what}`{key}` must be text"),
    }
}

fn only_keys(obj: &Map<String, Value>, allowed: &[&str], what: &str) -> Result<()> {
    match obj.keys().find(|k| !allowed.contains(&k.as_str())) {
        Some(k) => bail!("unknown field `{k}` in {what}; its fields are: {}", allowed.join(", ")),
        None => Ok(()),
    }
}

/// An image needs a pinned tag: `postgres:<version>`, not `postgres` or `:latest`.
fn pinned(image: &str) -> bool {
    let name = image.rsplit('/').next().unwrap_or(image);
    match name.split_once(':') {
        Some((_, tag)) => !tag.is_empty() && tag != "latest",
        None => image.contains("@sha256:"),
    }
}

/// Check a `propose_setup` call and turn it into a draft. Errors say what to fix.
pub fn parse_args(repo: &Path, args: &Value) -> Result<SetupDraft> {
    let obj = args.as_object().context("arguments must be a JSON object")?;
    only_keys(obj, &FIELDS, "propose_setup")?;
    let notes = text(obj, "notes", "")?;

    let mut checks: Vec<String> = vec![];
    if let Some(v) = obj.get("checks").filter(|v| !v.is_null()) {
        let list = v.as_array().context("`checks` must be a list of command strings")?;
        for c in list {
            let c = c.as_str().context("each check must be a command string")?.trim();
            if c.is_empty() {
                bail!("a check is empty");
            }
            if c.contains('\n') {
                bail!(
                    "check `{}...`: one command line per check (chain steps with `&&`, or call a script)",
                    c.lines().next().unwrap_or("")
                );
            }
            if !checks.iter().any(|x| x == c) {
                checks.push(c.to_string());
            }
        }
        if checks.len() > MAX_CHECKS {
            bail!("at most {MAX_CHECKS} checks: keep the ones that prove the most, fastest first");
        }
    }
    let mut format: Vec<String> = vec![];
    if let Some(v) = obj.get("format").filter(|v| !v.is_null()) {
        for c in v.as_array().context("`format` must be a list of command strings")? {
            let c = c.as_str().context("each formatter must be a command string")?.trim();
            if c.is_empty() || c.contains('\n') {
                bail!("a formatter must be one non-empty command line");
            }
            if !format.iter().any(|x| x == c) {
                format.push(c.to_string());
            }
        }
    }
    if checks.is_empty() && notes.is_empty() {
        bail!(
            "`checks` is empty: propose the commands that prove the code works, or say in `notes` why this \
             project has none and what you looked at"
        );
    }

    let preview = match obj.get("preview").filter(|v| !v.is_null()) {
        None => None,
        Some(v) => {
            let p = v.as_object().context("`preview` must be an object with setup, start and url")?;
            only_keys(p, &["setup", "start", "url"], "`preview`")?;
            let draft = PreviewDraft {
                setup: text(p, "setup", "`preview.")?,
                start: text(p, "start", "`preview.")?,
                url: text(p, "url", "`preview.")?,
            };
            if draft == PreviewDraft::default() {
                bail!("`preview` is empty: give `start` (and `setup`), or leave `preview` out");
            }
            if !draft.start.is_empty() && !draft.start.contains("{port}") && !draft.start.contains("PORT") {
                bail!(
                    "`preview.start` must serve on the port Dibber picks (so agents can run copies side by side): \
                     use `{{port}}` or `$PORT` in it, e.g. `npm run dev -- --port {{port}}`"
                );
            }
            if draft.start.is_empty() && draft.url.contains("{port}") {
                bail!("`preview.url` uses {{port}} but there is no `preview.start` to give it a port");
            }
            Some(draft)
        }
    };

    let mut services = BTreeMap::new();
    if let Some(v) = obj.get("services").filter(|v| !v.is_null()) {
        let all = v.as_object().context("`services` must be an object: {\"db\": {\"image\": ...}}")?;
        for (name, s) in all {
            if name.is_empty()
                || !name.chars().all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-' || c == '_')
            {
                bail!("service name `{name}`: use lowercase letters, digits, dashes and underscores");
            }
            let what = format!("service `{name}`");
            let so = s.as_object().with_context(|| format!("{what} must be an object"))?;
            only_keys(so, &SERVICE_FIELDS, &what)?;
            let cfg: ServiceConfig = serde_json::from_value(s.clone()).with_context(|| {
                format!(
                    "{what}: wrong shape (`port` is a number; `env` and `expose` map names to text; `scope` is \
                     ticket or project; `args` and `command` are lists of text)"
                )
            })?;
            if cfg.image.trim().is_empty() {
                bail!("{what}: `image` is required");
            }
            if !pinned(cfg.image.trim()) {
                bail!(
                    "{what}: image `{}` needs a pinned tag (e.g. `postgres:<version>`). Look the current version up; \
                     don't use `latest`",
                    cfg.image
                );
            }
            if cfg.port.is_none() && cfg.expose.values().any(|v| v.contains("{port}")) {
                bail!("{what}: `expose` uses {{port}}, so give the container's `port`");
            }
            services.insert(name.clone(), cfg);
        }
    }

    let mut lsp: Vec<LspServer> = vec![];
    if let Some(v) = obj.get("lsp").filter(|v| !v.is_null()) {
        for s in v.as_array().context("`lsp` must be a list of {command, files}")? {
            let so = s.as_object().context("each `lsp` entry must be an object")?;
            only_keys(so, &["command", "files", "language"], "`lsp` entry")?;
            let server: LspServer = serde_json::from_value(s.clone())
                .context("`lsp` entry: `command` and `files` are lists of text, `language` is text")?;
            if server.command.is_empty() || server.command[0].trim().is_empty() {
                bail!("`lsp` entry: `command` is empty");
            }
            if server.files.is_empty() {
                bail!("`lsp` entry `{}`: list the `files` it covers, e.g. [\"*.ts\"]", server.command[0]);
            }
            lsp.push(server);
        }
    }

    let agents_md = text(obj, "agents_md", "")?;
    if !agents_md.is_empty() {
        if has_agents_md(repo) {
            bail!("this repository already has an AGENTS.md: leave `agents_md` out, and note any gaps in `notes`");
        }
        if agents_md.len() > MAX_AGENTS_MD {
            bail!(
                "`agents_md` is {} characters; keep it under {MAX_AGENTS_MD} (commands, layout, conventions only)",
                agents_md.len()
            );
        }
    }
    let product_md = text(obj, "product_md", "")?;
    if !product_md.is_empty() {
        if crate::product::path(repo).exists() {
            bail!("this project already has a .dibber/product.md: leave `product_md` out");
        }
        if product_md.len() > MAX_PRODUCT_MD {
            bail!(
                "`product_md` is {} characters; keep it under {MAX_PRODUCT_MD}: vision, users, goals only if stated",
                product_md.len()
            );
        }
    }
    let devcontainer = text(obj, "devcontainer", "")?;
    if !devcontainer.is_empty() {
        check_devcontainer(repo, &devcontainer)?;
    }
    Ok(SetupDraft { checks, format, preview, services, lsp, agents_md, product_md, devcontainer, notes })
}

/// Refuse a dev container draft Dibber couldn't run: it is parsed by the same
/// code that reads the file once it is merged.
fn check_devcontainer(repo: &Path, draft: &str) -> Result<()> {
    use crate::devcontainer::Image;
    if has_devcontainer(repo) {
        bail!("this repository already has a devcontainer.json: leave `devcontainer` out");
    }
    if draft.len() > MAX_DEVCONTAINER {
        bail!("`devcontainer` is {} characters; keep it under {MAX_DEVCONTAINER}", draft.len());
    }
    static NEXT: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
    let dir = std::env::temp_dir().join(format!(
        "dibber-devcontainer-draft-{}-{}",
        std::process::id(),
        NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
    ));
    std::fs::create_dir_all(&dir)?;
    let file = dir.join("devcontainer.json");
    let parsed = std::fs::write(&file, draft)
        .map_err(anyhow::Error::from)
        .and_then(|()| crate::devcontainer::parse(&file, repo, &|_| None));
    let _ = std::fs::remove_dir_all(&dir);
    let dc = parsed.map_err(|e| anyhow::anyhow!("`devcontainer` refused: {e:#}"))?;
    if !dc.features.is_empty() {
        bail!("`devcontainer` must not use `features`: keep it image-based");
    }
    match dc.image {
        Image::Compose(_) => bail!("`devcontainer` must use `image`, not Docker Compose"),
        Image::Pull(image) if pinned(image.trim()) => Ok(()),
        Image::Pull(image) => bail!(
            "`devcontainer` image `{image}` needs a pinned tag. Look the current version up on the web; don't use \
             `latest`"
        ),
        Image::Build { .. } => {
            bail!("`devcontainer` must use `image`, not `build`: a Dockerfile can't be verified here")
        }
    }
}

// ---------------------------------------------------------------------------
// Verifying: Dibber runs the commands
// ---------------------------------------------------------------------------

/// How one setup step turned out.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Verdict {
    Passed,
    Failed,
    /// Not run: an earlier step failed, or the run was stopped.
    NotRun,
}

/// One proposed command, run once.
#[derive(Clone, PartialEq, Debug)]
pub struct Ran {
    pub command: String,
    /// "setup" or "check".
    pub what: &'static str,
    pub verdict: Verdict,
    /// The end of its output (or why it didn't run).
    pub tail: String,
}

/// The last lines of `output`, short enough for a card.
fn tail(output: &str) -> String {
    let lines: Vec<&str> = output.lines().collect();
    let text = lines[lines.len().saturating_sub(TAIL_LINES)..].join("\n");
    if text.chars().count() <= TAIL_CHARS {
        return text;
    }
    let cut: String = text.chars().rev().take(TAIL_CHARS).collect::<Vec<_>>().into_iter().rev().collect();
    format!("...{cut}")
}

/// Every proposed command as not run, with the reason (no clean copy to run them in).
pub fn not_verified(draft: &SetupDraft, why: &str) -> Vec<Ran> {
    let setup = draft.preview.as_ref().map(|p| p.setup.trim()).filter(|s| !s.is_empty());
    let make = |command: &str, what| Ran {
        command: command.to_string(),
        what,
        verdict: Verdict::NotRun,
        tail: why.to_string(),
    };
    setup.map(|s| make(s, "setup")).into_iter().chain(draft.checks.iter().map(|c| make(c, "check"))).collect()
}

/// Put the proposed dev container into the clean copy at `tree` (which is
/// thrown away), so the toolchain code finds it like any repo's. Returns
/// whether it did; call before `ToolCtx::find_toolchain`.
pub fn stage_devcontainer(draft: &SetupDraft, tree: &Path) -> bool {
    if draft.devcontainer.is_empty() || has_devcontainer(tree) {
        return false;
    }
    let dir = tree.join(".devcontainer");
    std::fs::create_dir_all(&dir).is_ok() && std::fs::write(dir.join("devcontainer.json"), &draft.devcontainer).is_ok()
}

/// The row for the proposed dev container itself, after `start_services`
/// tried to bring it up in `ctx`. Its tail says where the checks ran.
fn container_row(ctx: &ToolCtx) -> Ran {
    let (verdict, tail) = if ctx.toolchain.is_some() {
        (Verdict::Passed, "The image came up and the setup and checks below ran inside it.".to_string())
    } else if let Err(issue) = crate::services::docker_status() {
        (
            Verdict::NotRun,
            format!(
                "{} The setup and checks below ran on this machine, so the container is untested.",
                issue.problem()
            ),
        )
    } else {
        (
            Verdict::Failed,
            format!(
                "It didn't come up: {}. The setup and checks below ran on this machine.",
                ctx.not_isolated.as_deref().unwrap_or("unknown reason")
            ),
        )
    };
    Ran { command: "devcontainer.json".into(), what: "container", verdict, tail }
}

/// Run the proposed setup command, then each check, in `ctx`'s folder (a
/// clean worktree of the base branch). A failed setup means the checks
/// couldn't have passed: they are marked not run. Slow (it is the project's
/// real build and tests): call it from a helper thread. With a proposed dev
/// container (`stage_devcontainer`), the first row says whether it came up.
pub fn verify(draft: &SetupDraft, ctx: &ToolCtx) -> Vec<Ran> {
    let ran = |c: &agent::Check, what| Ran {
        command: c.command.clone(),
        what,
        verdict: if c.passed { Verdict::Passed } else { Verdict::Failed },
        tail: tail(&c.output),
    };
    let not_run = |command: &str, what, why: &str| Ran {
        command: command.to_string(),
        what,
        verdict: Verdict::NotRun,
        tail: why.to_string(),
    };
    let mut out = vec![];
    if !draft.devcontainer.is_empty() && ctx.toolchain_plan.is_some() {
        out.push(container_row(ctx));
    }
    let setup = draft.preview.as_ref().map(|p| p.setup.trim().to_string()).filter(|s| !s.is_empty());
    let mut setup_ok = true;
    if let Some(cmd) = &setup {
        match agent::run_checks(std::slice::from_ref(cmd), ctx, &mut |_| {}).first() {
            Some(c) => {
                setup_ok = c.passed;
                out.push(ran(c, "setup"));
            }
            None => {
                setup_ok = false;
                out.push(not_run(cmd, "setup", "stopped before it ran"));
            }
        }
    }
    let done = if setup_ok { agent::run_checks(&draft.checks, ctx, &mut |_| {}) } else { vec![] };
    for (i, command) in draft.checks.iter().enumerate() {
        out.push(match done.get(i) {
            Some(c) => ran(c, "check"),
            None if !setup_ok => not_run(command, "check", "not run: the setup command failed"),
            None => not_run(command, "check", "stopped before it ran"),
        });
    }
    out
}

// ---------------------------------------------------------------------------
// What gets written
// ---------------------------------------------------------------------------

/// The TOML that approving writes, and what is kept because it is already set.
/// Nothing you set is overwritten: a non-empty `checks`, a `[preview]` field
/// with a value other than the default, or a service of the same name wins.
fn plan(project: &ProjectConfig, draft: &SetupDraft) -> (DocumentMut, Vec<String>) {
    let mut doc = DocumentMut::new();
    let mut kept = vec![];

    if !draft.checks.is_empty() {
        if project.checks.is_empty() {
            let list: toml_edit::Array = draft.checks.iter().map(String::as_str).collect();
            doc["checks"] = value(list);
        } else {
            kept.push(format!("`checks`: you have {} already", project.checks.len()));
        }
    }

    if !draft.format.is_empty() {
        if project.format.is_empty() {
            let list: toml_edit::Array = draft.format.iter().map(String::as_str).collect();
            doc["format"] = value(list);
        } else {
            kept.push(format!("`format`: you have {} already", project.format.len()));
        }
    }

    if let Some(p) = &draft.preview {
        let (now, default) = (&project.preview, Preview::default());
        let mut table = Table::new();
        let fields = [
            ("setup", &p.setup, &now.setup, ""),
            ("start", &p.start, &now.start, ""),
            ("url", &p.url, &now.url, default.url.as_str()),
        ];
        for (key, new, current, unset) in fields {
            // Nothing to say, or it is that value already (the default url, a repeat approval).
            if new.trim().is_empty() || new.trim() == current.trim() {
                continue;
            }
            if !current.trim().is_empty() && current != unset {
                kept.push(format!("`[preview] {key}`: yours is `{current}`"));
            } else {
                table[key] = value(new.trim());
            }
        }
        if !table.is_empty() {
            doc["preview"] = Item::Table(table);
        }
    }

    let mut services = Table::new();
    services.set_implicit(true);
    for (name, s) in &draft.services {
        if project.services.contains_key(name) {
            kept.push(format!("`[services.{name}]`: you have one already"));
        } else {
            services.insert(name, Item::Table(service_table(s)));
        }
    }
    if !services.is_empty() {
        doc["services"] = Item::Table(services);
    }

    if !draft.lsp.is_empty() {
        if project.lsp.is_empty() {
            let mut all = toml_edit::ArrayOfTables::new();
            for s in &draft.lsp {
                let list = |v: &[String]| -> toml_edit::Array { v.iter().map(String::as_str).collect() };
                let mut t = Table::new();
                t["command"] = value(list(&s.command));
                t["files"] = value(list(&s.files));
                if !s.language.trim().is_empty() {
                    t["language"] = value(s.language.trim());
                }
                all.push(t);
            }
            doc["lsp"] = Item::ArrayOfTables(all);
        } else {
            kept.push(format!("`[[lsp]]`: you have {} already", project.lsp.len()));
        }
    }
    (doc, kept)
}

/// `[services.<name>]` with only the fields that differ from the defaults.
fn service_table(s: &ServiceConfig) -> Table {
    let list = |v: &[String]| -> toml_edit::Array { v.iter().map(String::as_str).collect() };
    let map = |m: &BTreeMap<String, String>| {
        let mut t = Table::new();
        for (k, v) in m {
            t[k.as_str()] = value(v.as_str());
        }
        t
    };
    let mut t = Table::new();
    t["image"] = value(s.image.trim());
    if let Some(port) = s.port {
        t["port"] = value(i64::from(port));
    }
    if !s.ready.trim().is_empty() {
        t["ready"] = value(s.ready.trim());
    }
    if s.scope == ServiceScope::Project {
        t["scope"] = value("project");
    }
    if !s.args.is_empty() {
        t["args"] = value(list(&s.args));
    }
    if !s.command.is_empty() {
        t["command"] = value(list(&s.command));
    }
    if s.ready_timeout_secs != ServiceConfig::default().ready_timeout_secs {
        t["ready_timeout_secs"] = value(i64::try_from(s.ready_timeout_secs).unwrap_or(90));
    }
    if !s.env.is_empty() {
        t["env"] = Item::Table(map(&s.env));
    }
    if !s.expose.is_empty() {
        t["expose"] = Item::Table(map(&s.expose));
    }
    t
}

/// Write the draft's settings into `<repo>/.dibber/project.toml`, keeping its
/// comments, layout and everything you set. Returns a line for the ticket:
/// what was written and what was kept. The only code that does this.
pub fn apply(repo: &Path, draft: &SetupDraft) -> Result<String> {
    let current = ProjectConfig::load(repo)?;
    let (snippet, kept) = plan(&current, draft);
    let path = ProjectConfig::path(repo);
    let text = std::fs::read_to_string(&path).with_context(|| format!("reading {}", path.display()))?;
    let mut doc: DocumentMut = text.parse().with_context(|| format!("parsing {}", path.display()))?;
    let mut wrote = vec![];
    for (key, item) in snippet.iter() {
        match (key, item.as_table()) {
            ("preview", Some(fields)) => {
                if !doc.contains_table("preview") {
                    doc["preview"] = toml_edit::table();
                }
                for (k, v) in fields.iter() {
                    doc["preview"][k] = v.clone();
                    wrote.push(format!("`[preview] {k}`"));
                }
            }
            ("services", Some(all)) => {
                if !doc.contains_table("services") {
                    let mut parent = Table::new();
                    parent.set_implicit(true);
                    doc["services"] = Item::Table(parent);
                }
                for (name, table) in all.iter() {
                    doc["services"][name] = table.clone();
                    wrote.push(format!("`[services.{name}]`"));
                }
            }
            _ => {
                doc[key] = item.clone();
                wrote.push(format!("`{key}`"));
            }
        }
    }
    let fresh = doc.to_string();
    toml::from_str::<ProjectConfig>(&fresh).context("the proposed settings don't make a valid project.toml")?;
    if !wrote.is_empty() {
        std::fs::write(&path, fresh)?;
    }
    let mut line = if wrote.is_empty() {
        "Nothing new to write. Everything proposed was already in .dibber/project.toml.".to_string()
    } else {
        format!("Wrote {} to .dibber/project.toml.", wrote.join(", "))
    };
    // Dibber's own state, so written directly; an existing file is never touched.
    if !draft.product_md.is_empty() {
        if crate::product::write_new(repo, &draft.product_md)? {
            line.push_str(" Wrote .dibber/product.md: edit it with \"Product goals\".");
        } else {
            line.push_str(" Kept your .dibber/product.md.");
        }
    }
    if !kept.is_empty() {
        line.push_str(&format!(" Kept what you had set: {}.", kept.join("; ")));
    }
    Ok(line)
}

/// Remember that the setup run has looked at the base with this fingerprint,
/// so it starts again only when the setup files change.
pub fn mark_done(repo: &Path, hash: &str) -> Result<()> {
    ProjectConfig::set_in_table(
        repo,
        "onboarding",
        "done",
        chrono::Local::now().format("%Y-%m-%d").to_string().as_str(),
    )?;
    ProjectConfig::set_in_table(repo, "onboarding", "fingerprint", hash)
}

// ---------------------------------------------------------------------------
// The card and the AGENTS.md chore
// ---------------------------------------------------------------------------

/// Four spaces in front of every line, so the text can't open a `## ` heading in the ticket.
fn indented(text: &str) -> String {
    text.lines().map(|l| format!("    {l}")).collect::<Vec<_>>().join("\n")
}

/// The one backlog card: results, the exact TOML, what is kept, the draft, the notes.
pub fn card(repo: &Path, id: String, project: &ProjectConfig, draft: &SetupDraft, ran: &[Ran]) -> Ticket {
    let (snippet, kept) = plan(project, draft);
    let mut t = Ticket::new(id, card_title(repo, project, draft), Kind::Proposal, Status::Backlog);
    t.meta.size = Some(Size::XS);
    t.meta.priority = Some(Priority { value: 4, risk: 0, confidence: 0.8, rank_override: None, class: None });
    t.meta.setup = Some(draft.clone());

    let files_chore = !draft.agents_md.is_empty() && !has_agents_md(repo);
    let container_chore = !draft.devcontainer.is_empty() && !has_devcontainer(repo);
    let chores = match (files_chore, container_chore) {
        (true, true) => " and files chores to add AGENTS.md and a dev container",
        (true, false) => " and files a chore to add AGENTS.md",
        (false, true) => " and files a chore to add a dev container",
        (false, false) => "",
    };
    t.set_section(
        sections::GOAL,
        format!(
            "Approving writes the settings below to `.dibber/project.toml`{chores}. Dismiss it to keep \
             project.toml as it is."
        ),
    );

    let mut body = vec![];
    if !ran.is_empty() {
        let mut lines = vec![format!(
            "**Run by Dibber in a clean copy of `{}`** (✓ passed, ✗ failed, - not run):",
            project.base_branch
        )];
        for r in ran {
            let mark = match r.verdict {
                Verdict::Passed => "✓",
                Verdict::Failed => "✗",
                Verdict::NotRun => "-",
            };
            let label = match r.what {
                "setup" => " (preview setup)",
                "container" => " (proposed dev container)",
                _ => "",
            };
            lines.push(format!("- {mark} `{}`{label}", r.command));
            if (r.verdict != Verdict::Passed || r.what == "container") && !r.tail.trim().is_empty() {
                lines.push(String::new());
                lines.push(indented(&r.tail));
                lines.push(String::new());
            }
        }
        if ran.iter().any(|r| r.verdict == Verdict::Failed) {
            lines.push(String::new());
            lines.push(
                "A failed command is still yours to approve: it may need something this copy doesn't have. \
                 Approve only what you want agents to run."
                    .to_string(),
            );
        }
        body.push(lines.join("\n"));
    }
    if !draft.services.is_empty() {
        body.push(
            "**Services were not started for this check**, so anything that needs them is not verified.".to_string(),
        );
    }
    if snippet.as_table().is_empty() {
        body.push("**Nothing to write:** everything proposed is already set in project.toml.".to_string());
    } else {
        body.push(format!(
            "**Will be written to `.dibber/project.toml`:**\n\n```toml\n{}\n```",
            snippet.to_string().trim()
        ));
    }
    if !kept.is_empty() {
        let list: Vec<String> = kept.iter().map(|k| format!("- {k}")).collect();
        body.push(format!("**Kept, because you already set it:**\n{}", list.join("\n")));
    }
    t.set_section(sections::SETUP, body.join("\n\n"));

    if files_chore {
        t.set_section(
            sections::AGENTS_DRAFT,
            format!(
                "Approving files the chore \"{AGENTS_TITLE}\" with this draft. Agents write the file on a branch, \
                 and it merges like any other change.\n\n{}",
                indented(&draft.agents_md)
            ),
        );
    }
    if container_chore {
        t.set_section(
            sections::DEVCONTAINER_DRAFT,
            format!(
                "Approving files the chore \"{DEVCONTAINER_TITLE}\" with this draft. The project's commands then run \
                 in a container instead of on your machine. Agents add the file on a branch, and it merges like any \
                 other change.\n\n{}",
                indented(&draft.devcontainer)
            ),
        );
    }
    if !draft.product_md.is_empty() && !crate::product::path(repo).exists() {
        t.set_section(
            sections::PRODUCT_DRAFT,
            format!(
                "Approving writes this to `.dibber/product.md`. It tells agents what the product is for. Edit the \
                 goals yourself any time.\n\n{}",
                indented(&draft.product_md)
            ),
        );
    }
    let mut context = vec![];
    if !draft.notes.is_empty() {
        context.push(format!("Notes from the setup run:\n\n{}", indented(&draft.notes)));
    }
    context.push(format!("Proposed by the onboarding run on {}.", Utc::now().format("%Y-%m-%d")));
    t.set_section(sections::CONTEXT, context.join("\n\n"));
    t
}

/// The chore approving the card files, for the AGENTS.md draft. A normal
/// ticket: agents add the file on a branch, it is reviewed and merged.
pub fn agents_chore(id: String, draft: &SetupDraft) -> Ticket {
    let mut t = Ticket::new(id, AGENTS_TITLE, Kind::Chore, Status::Todo);
    t.meta.size = Some(Size::XS);
    t.set_section(
        sections::GOAL,
        "Add `AGENTS.md` at the repository root (the open standard every coding agent reads) from the draft below. \
         Check each line against the repository first: fix or drop anything that isn't true. Keep it short.",
    );
    t.set_section(
        sections::ACCEPTANCE,
        "- GIVEN any agent tool opens the repo WHEN it looks for instructions THEN `AGENTS.md` at the root says how to \
         build, test and run the project, and every command in it works",
    );
    t.set_section(
        sections::CONTEXT,
        format!(
            "Draft from the onboarding run, indented four spaces (leave the indent out of the file):\n\n{}",
            indented(&draft.agents_md)
        ),
    );
    t
}

/// The chore approving the card files, for the dev container draft.
pub fn devcontainer_chore(id: String, draft: &SetupDraft) -> Ticket {
    let mut t = Ticket::new(id, DEVCONTAINER_TITLE, Kind::Chore, Status::Todo);
    t.meta.size = Some(Size::XS);
    t.set_section(
        sections::GOAL,
        "Add `.devcontainer/devcontainer.json` (the open dev container standard) from the draft below, so the \
         project's build, test and run commands run in a container. Keep it image-based, without `features`. If the \
         image tag is not the current stable release, look the current one up and use that.",
    );
    t.set_section(
        sections::ACCEPTANCE,
        "- GIVEN Docker is available WHEN the project's checks run THEN they run inside the dev container and pass",
    );
    t.set_section(
        sections::CONTEXT,
        format!(
            "Draft from the onboarding run, indented four spaces (leave the indent out of the file):\n\n{}",
            indented(&draft.devcontainer)
        ),
    );
    t
}

/// Does the dev container chore still need filing (a draft, no file, none open)?
pub fn wants_devcontainer_chore<'a>(
    repo: &Path,
    draft: &SetupDraft,
    board: impl IntoIterator<Item = &'a Ticket>,
) -> bool {
    !draft.devcontainer.is_empty()
        && !has_devcontainer(repo)
        && !board.into_iter().any(|t| {
            t.meta.kind == Kind::Chore
                && t.meta.title == DEVCONTAINER_TITLE
                && !matches!(t.meta.status, Status::Done | Status::Dismissed)
        })
}

/// Does the AGENTS.md chore still need filing (a draft, no file, none open)?
pub fn wants_agents_chore<'a>(repo: &Path, draft: &SetupDraft, board: impl IntoIterator<Item = &'a Ticket>) -> bool {
    !draft.agents_md.is_empty()
        && !has_agents_md(repo)
        && !board.into_iter().any(|t| {
            t.meta.kind == Kind::Chore
                && t.meta.title == AGENTS_TITLE
                && !matches!(t.meta.status, Status::Done | Status::Dismissed)
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn repo(tag: &str) -> std::path::PathBuf {
        let repo = std::env::temp_dir().join(format!("dibber-onboarding-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&repo);
        crate::config::init_project(&repo).unwrap();
        repo
    }

    /// The coffee store's second setup card was titled "Set up this project"
    /// and said the repo was already set up: all it added was a TypeScript
    /// language server. That applies without a card now.
    #[test]
    fn a_rerun_that_only_adds_code_diagnostics_needs_no_card() {
        let repo = repo("tooling");
        let project = ProjectConfig {
            checks: vec!["npm test".into()],
            format: vec!["npm run format".into()],
            ..Default::default()
        };
        let lsp = vec![LspServer { command: vec!["typescript-language-server".into()], ..Default::default() }];
        // Proposes what you have (kept) plus diagnostics.
        let draft = SetupDraft {
            checks: vec!["npm test".into()],
            format: vec!["npm run format".into()],
            lsp,
            ..Default::default()
        };
        assert!(only_agent_tooling(&repo, &project, &draft, &[]));
        assert_eq!(card_title(&repo, &project, &draft), "Update the project setup: code diagnostics");
        let failed = Ran { what: "check", command: "npm test".into(), verdict: Verdict::Failed, tail: String::new() };
        assert!(!only_agent_tooling(&repo, &project, &draft, &[failed]), "a failure is worth a look");

        // Anything that changes what runs still asks, and the title says what.
        let with_run = SetupDraft {
            preview: Some(PreviewDraft { start: "npm run dev".into(), ..Default::default() }),
            ..draft.clone()
        };
        assert!(!only_agent_tooling(&repo, &project, &with_run, &[]));
        assert_eq!(
            card_title(&repo, &project, &with_run),
            "Update the project setup: the Run button and code diagnostics"
        );
        // A project nobody set up gets the first-time title.
        assert_eq!(card_title(&repo, &ProjectConfig::default(), &draft), TITLE);
        let _ = std::fs::remove_dir_all(&repo);
    }

    /// The coffee store's product.md had empty goals and said "not built
    /// yet", though R-001's spec was approved. The brief now carries it.
    #[test]
    fn the_brief_carries_approved_requests_while_product_md_is_missing() {
        let repo = repo("brief");
        let mut board = crate::board::Board::load(&repo).unwrap();
        let mut r = Ticket::new("R-001", "Coffee store", Kind::Request, Status::FannedOut);
        r.append_section(sections::USER_STORY, "As a shopper, I want to buy beans online.");
        board.save(r).unwrap();
        board.save(Ticket::new("R-002", "Still talking", Kind::Request, Status::Refining)).unwrap();
        let b = brief(&repo, &ProjectConfig::default());
        assert!(b.contains("- Coffee store: As a shopper, I want to buy beans online."), "{b}");
        assert!(!b.contains("Still talking"), "only approved ones");
        crate::product::write_new(&repo, "## Goals\n- G1: mine").unwrap();
        assert!(!brief(&repo, &ProjectConfig::default()).contains("Coffee store"), "not once product.md exists");
        let _ = std::fs::remove_dir_all(&repo);
    }

    fn err(repo: &Path, args: Value) -> String {
        format!("{:#}", parse_args(repo, &args).unwrap_err())
    }

    #[test]
    fn a_good_proposal_is_accepted_and_a_bad_shape_says_what_to_fix() {
        let repo = repo("gate");
        let good = json!({
            "checks": ["npm test", "npm run lint", "npm test"],
            "preview": {"setup": "npm ci", "start": "npm run dev -- --port {port}", "url": "http://localhost:{port}/"},
            "services": {"db": {"image": "postgres:17.2", "port": 5432,
                "env": {"POSTGRES_PASSWORD": "pw"}, "expose": {"DATABASE_URL": "postgres://postgres:pw@127.0.0.1:{port}/app"}}},
            "agents_md": "# AGENTS.md\n\nRun `npm test`.",
            "notes": "package.json scripts and the CI workflow agree."
        });
        let d = parse_args(&repo, &good).unwrap();
        assert_eq!(d.checks, ["npm test", "npm run lint"], "duplicates are dropped");
        assert_eq!(d.preview.as_ref().unwrap().setup, "npm ci");
        assert_eq!(d.services["db"].port, Some(5432));
        // The draft survives a ticket's frontmatter.
        let t = card(&repo, "T-001".into(), &ProjectConfig::default(), &d, &[]);
        assert_eq!(Ticket::parse(&t.to_markdown()).unwrap(), t);

        assert!(err(&repo, json!({"checks": ["x"], "notes": "", "flavor": 1})).contains("unknown field `flavor`"));
        assert!(err(&repo, json!({"checks": [], "notes": ""})).contains("`checks` is empty"));
        assert!(
            parse_args(&repo, &json!({"checks": [], "notes": "A static site: nothing to run."})).is_ok(),
            "an explained empty list is fine"
        );
        assert!(err(&repo, json!({"checks": ["a\nb"], "notes": "x"})).contains("one command line per check"));
        assert!(err(&repo, json!({"checks": "npm test", "notes": "x"})).contains("list of command strings"));
        assert!(
            err(&repo, json!({"checks": ["x"], "preview": {"start": "npm run dev"}})).contains("`{port}` or `$PORT`")
        );
        assert!(
            err(&repo, json!({"checks": ["x"], "preview": {"stat": "x"}}))
                .contains("unknown field `stat` in `preview`")
        );
        assert!(err(&repo, json!({"checks": ["x"], "preview": {}})).contains("`preview` is empty"));
        assert!(err(&repo, json!({"checks": ["x"], "services": {"db": {"image": "postgres"}}})).contains("pinned tag"));
        assert!(
            err(&repo, json!({"checks": ["x"], "services": {"db": {"image": "redis:latest"}}})).contains("pinned tag")
        );
        assert!(
            err(&repo, json!({"checks": ["x"], "services": {"db": {"image": "redis:7", "volume": "x"}}}))
                .contains("unknown field `volume`")
        );
        assert!(
            err(&repo, json!({"checks": ["x"], "services": {"db": {"image": "redis:7", "port": "no"}}}))
                .contains("wrong shape")
        );
        assert!(
            err(&repo, json!({"checks": ["x"], "services": {"db": {"image": "redis:7", "expose": {"U": "h:{port}"}}}}))
                .contains("give the container's `port`")
        );
        std::fs::write(repo.join("AGENTS.md"), "Exists.").unwrap();
        assert!(err(&repo, json!({"checks": ["x"], "agents_md": "# New"})).contains("already has an AGENTS.md"));
        let _ = std::fs::remove_dir_all(&repo);
    }

    const DC: &str = r#"{
        // researched: hub.docker.com/_/node, current LTS
        "image": "node:22.11.0-bookworm",
        "postCreateCommand": "npm ci"
    }"#;

    #[test]
    fn a_devcontainer_draft_is_parsed_shown_and_filed_as_a_chore() {
        let repo = repo("dc");
        let none = parse_args(&repo, &json!({"checks": ["npm test"], "notes": "x"})).unwrap();
        assert!(none.devcontainer.is_empty());
        let none_card = card(&repo, "T-001".into(), &ProjectConfig::default(), &none, &[]);
        assert!(none_card.section(sections::DEVCONTAINER_DRAFT).is_none());
        assert!(!wants_devcontainer_chore(&repo, &none, []));

        let d = parse_args(&repo, &json!({"checks": ["npm test"], "devcontainer": DC, "notes": "node page"})).unwrap();
        assert!(d.devcontainer.contains("node:22.11.0-bookworm"));
        let ran = [
            Ran {
                command: "devcontainer.json".into(),
                what: "container",
                verdict: Verdict::Passed,
                tail: "The image came up and the setup and checks below ran inside it.".into(),
            },
            Ran { command: "npm test".into(), what: "check", verdict: Verdict::Passed, tail: String::new() },
        ];
        let t = card(&repo, "T-001".into(), &ProjectConfig::default(), &d, &ran);
        let draft = t.section(sections::DEVCONTAINER_DRAFT).unwrap();
        assert!(draft.contains("    \"image\": \"node:22.11.0-bookworm\"") && draft.contains(DEVCONTAINER_TITLE));
        let shown = t.section(sections::SETUP).unwrap();
        assert!(shown.contains("✓ `devcontainer.json` (proposed dev container)"), "{shown}");
        assert!(shown.contains("ran inside it"), "{shown}");
        assert!(t.section(sections::GOAL).unwrap().contains("files a chore to add a dev container"));
        assert_eq!(Ticket::parse(&t.to_markdown()).unwrap(), t, "the draft survives the frontmatter");

        assert!(wants_devcontainer_chore(&repo, &d, []));
        let chore = devcontainer_chore("T-002".into(), &d);
        assert_eq!((chore.meta.kind, chore.meta.status), (Kind::Chore, Status::Todo));
        assert!(chore.section(sections::CONTEXT).unwrap().contains("    \"image\""));
        assert!(!wants_devcontainer_chore(&repo, &d, [&chore]), "one open chore is enough");

        // Staged into the clean copy for the verify run, never over a real file.
        let tree = repo.join("tree");
        assert!(stage_devcontainer(&d, &tree));
        assert!(crate::devcontainer::find(&tree).is_some());
        assert!(!stage_devcontainer(&d, &tree), "already there");

        // Once the repo has one, a new proposal can't carry another.
        std::fs::create_dir_all(repo.join(".devcontainer")).unwrap();
        std::fs::write(repo.join(".devcontainer/devcontainer.json"), DC).unwrap();
        assert!(err(&repo, json!({"checks": ["x"], "devcontainer": DC})).contains("already has a devcontainer.json"));
        assert!(!wants_devcontainer_chore(&repo, &d, []));
        let _ = std::fs::remove_dir_all(&repo);
    }

    #[test]
    fn an_invalid_devcontainer_draft_is_refused_with_the_reason() {
        let repo = repo("dcbad");
        let bad = |dc: &str| err(&repo, json!({"checks": ["x"], "devcontainer": dc}));
        assert!(bad("not json").contains("isn't valid JSON"));
        assert!(bad(r#"{"name": "x"}"#).contains("needs `image`"));
        assert!(
            bad(r#"{"image": "node:22", "features": {"ghcr.io/devcontainers/features/git:1": {}}}"#)
                .contains("features")
        );
        assert!(bad(r#"{"dockerComposeFile": "c.yml", "service": "app"}"#).contains("Compose"));
        assert!(bad(r#"{"image": "node"}"#).contains("pinned tag"));
        assert!(bad(r#"{"image": "node:latest"}"#).contains("pinned tag"));
        assert!(bad(r#"{"build": {"dockerfile": "Dockerfile"}}"#).contains("must use `image`"));
        assert!(
            bad(&format!(r#"{{"image": "node:22", "name": "{}"}}"#, "x".repeat(MAX_DEVCONTAINER)))
                .contains("keep it under")
        );
        let _ = std::fs::remove_dir_all(&repo);
    }

    #[test]
    fn what_you_set_is_kept_and_comments_survive() {
        let repo = repo("apply");
        let path = ProjectConfig::path(&repo);
        let mut text = std::fs::read_to_string(&path).unwrap();
        text = text.replace("checks = []", "# my own checks\nchecks = [\"make test\"]");
        std::fs::write(&path, text).unwrap();
        ProjectConfig::set_in_table(&repo, "preview", "setup", "make deps").unwrap();

        let draft = SetupDraft {
            checks: vec!["npm test".into()],
            preview: Some(PreviewDraft {
                setup: "npm ci".into(),
                start: "npm run dev -- --port {port}".into(),
                url: "http://localhost:{port}/".into(),
            }),
            services: [(
                "db".to_string(),
                ServiceConfig { image: "postgres:17".into(), port: Some(5432), ..ServiceConfig::default() },
            )]
            .into(),
            ..SetupDraft::default()
        };
        let project = ProjectConfig::load(&repo).unwrap();
        let card = card(&repo, "T-001".into(), &project, &draft, &[]);
        let shown = card.section(sections::SETUP).unwrap();
        assert!(shown.contains("```toml\n[preview]\nstart = \"npm run dev -- --port {port}\"\n\n[services.db]\nimage = \"postgres:17\"\nport = 5432\n```"), "{shown}");
        assert!(
            shown.contains("`checks`: you have 1 already") && shown.contains("`[preview] setup`: yours is `make deps`"),
            "{shown}"
        );

        let said = apply(&repo, &draft).unwrap();
        assert!(
            said.contains("`[preview] start`") && said.contains("`[services.db]`") && !said.contains("Wrote `checks`"),
            "{said}"
        );
        let after = std::fs::read_to_string(&path).unwrap();
        assert!(after.contains("# my own checks\nchecks = [\"make test\"]"), "comments and values stay:\n{after}");
        let p = ProjectConfig::load(&repo).unwrap();
        assert_eq!(
            (p.checks.clone(), p.preview.setup.as_str(), p.preview.start.as_str()),
            (vec!["make test".to_string()], "make deps", "npm run dev -- --port {port}")
        );
        assert_eq!(p.services["db"].image, "postgres:17");
        // A second approval changes nothing.
        assert!(apply(&repo, &draft).unwrap().starts_with("Nothing new to write"));
        let _ = std::fs::remove_dir_all(&repo);
    }

    #[test]
    fn lsp_servers_are_proposed_and_written_once() {
        let repo = repo("lsp");
        assert!(err(&repo, json!({"checks": ["x"], "lsp": [{"command": [], "files": ["*.ts"]}]})).contains("empty"));
        assert!(err(&repo, json!({"checks": ["x"], "lsp": [{"command": ["tsls"]}]})).contains("`files`"));
        assert!(
            err(&repo, json!({"checks": ["x"], "lsp": [{"command": ["a"], "files": ["*"], "port": 1}]}))
                .contains("port")
        );
        let draft = parse_args(
            &repo,
            &json!({"checks": ["x"], "lsp": [{"command": ["typescript-language-server", "--stdio"],
                "files": ["*.ts", "*.tsx"], "language": "typescript"}]}),
        )
        .unwrap();
        let said = apply(&repo, &draft).unwrap();
        assert!(said.contains("`lsp`"), "{said}");
        let p = ProjectConfig::load(&repo).unwrap();
        assert_eq!(p.lsp.len(), 1);
        assert_eq!(p.lsp[0].command, ["typescript-language-server", "--stdio"]);
        assert_eq!((p.lsp[0].language.as_str(), p.lsp[0].wait_ms), ("typescript", 5000));
        assert!(apply(&repo, &draft).unwrap().contains("`[[lsp]]`: you have 1 already"));
        let _ = std::fs::remove_dir_all(&repo);
    }

    #[test]
    fn product_md_is_written_on_approval_only_when_absent() {
        let repo = repo("product");
        let draft = parse_args(
            &repo,
            &json!({"checks": ["x"], "product_md": "## Vision\nA game.\n\n## Goals\n<!-- yours -->"}),
        )
        .unwrap();
        assert!(draft.product_md.starts_with("## Vision"));
        let first = card(&repo, "T-001".into(), &ProjectConfig::default(), &draft, &[]);
        assert!(first.section(sections::PRODUCT_DRAFT).unwrap().contains("    ## Vision"), "shown on the card");
        assert!(!crate::product::path(&repo).exists(), "nothing written before approval");

        let said = apply(&repo, &draft).unwrap();
        assert!(said.contains("Wrote .dibber/product.md"), "{said}");
        assert!(std::fs::read_to_string(crate::product::path(&repo)).unwrap().contains("A game."));

        // Now there is one: it is refused in a new proposal, and an old draft never overwrites it.
        std::fs::write(crate::product::path(&repo), "## Goals\n- G1: mine\n").unwrap();
        assert!(
            err(&repo, json!({"checks": ["x"], "product_md": "# other"})).contains("already has a .dibber/product.md")
        );
        assert!(apply(&repo, &draft).unwrap().contains("Kept your .dibber/product.md"));
        assert_eq!(std::fs::read_to_string(crate::product::path(&repo)).unwrap(), "## Goals\n- G1: mine\n");
        let again = card(&repo, "T-002".into(), &ProjectConfig::default(), &draft, &[]);
        assert!(again.section(sections::PRODUCT_DRAFT).is_none());
        let _ = std::fs::remove_dir_all(&repo);
    }

    fn fp(entries: &[(&str, &str)]) -> Fingerprint {
        fingerprint_of(entries.iter().copied())
    }

    #[test]
    fn the_fingerprint_follows_the_toolchain_not_every_edit() {
        let base = [("README.md", "a"), ("src/main.js", "b"), ("package.json", "c"), ("package-lock.json", "d")];
        let before = fp(&base);
        assert!(!before.empty);
        // Code and dependency bumps: the same toolchain, no new setup run.
        let edited = fp(&[("README.md", "z"), ("src/main.js", "y"), ("package.json", "x"), ("package-lock.json", "w")]);
        assert_eq!(before, edited);
        assert_eq!(before, fp(&[base[3], base[2], base[1], base[0]]), "order doesn't matter");
        // A new manifest, a changed CI workflow, dev container or AGENTS.md: setup runs again.
        let more = |extra: (&'static str, &'static str)| fp(&[base[0], base[1], base[2], base[3], extra]);
        for extra in [
            ("pyproject.toml", "e"),
            (".github/workflows/ci.yml", "f"),
            (".devcontainer/devcontainer.json", "g"),
            ("AGENTS.md", "h"),
            ("packages/api/Cargo.toml", "i"),
        ] {
            assert_ne!(more(extra).hash, before.hash, "{extra:?}");
        }
        assert_ne!(more(("AGENTS.md", "h")).hash, more(("AGENTS.md", "h2")).hash, "AGENTS.md counts by content");
        assert_eq!(more(("node_modules/x/package.json", "j")).hash, before.hash, "vendored manifests don't count");
        // Only meta files: nothing to set up yet. One source file (even with no manifest) is enough.
        let meta = [("README.md", "a"), ("LICENSE", "b"), (".gitignore", "c"), (".dibber/project.toml", "d")];
        assert!(fp(&meta).empty);
        assert!(fp(&[("docs/plan.md", "a"), ("AGENTS.md", "b"), (".github/workflows/ci.yml", "c")]).empty);
        assert!(!fp(&[meta[0], ("index.html", "e")]).empty);
        assert!(fp(&[]).empty);
    }

    #[test]
    fn setup_is_due_for_new_code_and_changed_setup_files() {
        let code = fp(&[("index.html", "a")]);
        let mut p = ProjectConfig::default();
        assert_eq!(due(&p, &fp(&[("README.md", "a")])), Due::No, "an empty repo waits for its walking skeleton");
        assert_eq!(due(&p, &code), Due::Run(Why::New));
        // Offered on an empty repo before fingerprints existed: still new.
        p.onboarding.done = "2026-12-07".into();
        assert_eq!(due(&p, &code), Due::Run(Why::New));
        p.onboarding.fingerprint = code.hash.clone();
        assert_eq!(due(&p, &code), Due::No, "once per tree");
        let grown = fp(&[("index.html", "a"), ("package.json", "b")]);
        assert_eq!(due(&p, &grown), Due::Run(Why::Changed));
        assert!(missing_tool("$ pytest\nbash: pytest: command not found\n(exit code 127)"));
        assert!(missing_tool("Error: Cannot find module 'vite'"));
        assert!(missing_tool("'npm' is not recognized as an internal or external command"));
        assert!(!missing_tool("FAILED tests/test_cart.py::test_total - assert 3 == 4"));
        // Set up by hand, no fingerprint yet: today's base is the starting point.
        let by_hand = ProjectConfig { checks: vec!["make test".into()], ..ProjectConfig::default() };
        assert_eq!(due(&by_hand, &code), Due::Baseline);
        let preview = Preview { start: "npm run dev".into(), ..Preview::default() };
        assert_eq!(due(&ProjectConfig { preview, ..ProjectConfig::default() }, &code), Due::Baseline);
    }

    #[test]
    fn failures_back_off_then_file_exactly_one_fix() {
        use std::time::Duration;
        assert_eq!(retry_after(1), Some(Duration::from_secs(120)));
        assert_eq!(retry_after(2), Some(Duration::from_secs(600)));
        assert_eq!(retry_after(TRIES), None, "the third failure becomes a ticket");
        assert_eq!(fix_for("h1", []), Fix::File);
        assert_eq!(fix_for("h1", [("h0", true, "T-004")]), Fix::Open("T-004".into()), "one at a time");
        assert_eq!(fix_for("h1", [("h1", false, "T-004")]), Fix::GiveUp, "never twice for the same tree");
        assert_eq!(fix_for("h2", [("h1", false, "T-004")]), Fix::File, "the fix changed the tree: one more try");
        assert_eq!(fix_for("h3", [("h1", false, "T-004"), ("h2", false, "T-009")]), Fix::GiveUp, "at most two");

        let t = fix_ticket("T-010".into(), "h1", &["out of turns".into(), "no proposal".into()]);
        assert_eq!((t.meta.kind, t.meta.status, t.meta.setup_fix.as_deref()), (Kind::Task, Status::Todo, Some("h1")));
        assert!(t.section(sections::CONTEXT).unwrap().contains("1. out of turns\n2. no proposal"));
        assert_eq!(Ticket::parse(&t.to_markdown()).unwrap(), t, "survives the frontmatter");

        let d = fix_decision("T-011".into(), "h2", &["still failing".into()]);
        assert_eq!((d.meta.status, d.meta.resume_status), (Status::NeedsHuman, Some(Status::Todo)));
        let options = &d.meta.escalation.as_ref().unwrap().options;
        assert_eq!(options.iter().map(|c| c.resume).collect::<Vec<_>>(), [Some(Status::Todo), Some(Status::Dismissed)]);
        assert_eq!(Ticket::parse(&d.to_markdown()).unwrap(), d, "survives the frontmatter");
    }

    #[test]
    fn a_rerun_that_changes_nothing_makes_no_card() {
        let repo = repo("noop");
        std::fs::write(repo.join("AGENTS.md"), "x").unwrap();
        let project = ProjectConfig { checks: vec!["npm test".into()], ..ProjectConfig::default() };
        let draft = SetupDraft { checks: vec!["npm test".into()], ..SetupDraft::default() };
        let passed = Ran { command: "npm test".into(), what: "check", verdict: Verdict::Passed, tail: String::new() };
        assert!(!worth_a_card(&repo, &project, &draft, std::slice::from_ref(&passed)));
        let failed = Ran { verdict: Verdict::Failed, ..passed.clone() };
        assert!(worth_a_card(&repo, &project, &draft, &[failed]), "a failure is news");
        let more = SetupDraft { checks: vec!["npm test".into(), "npm run lint".into()], ..SetupDraft::default() };
        assert!(worth_a_card(&repo, &ProjectConfig::default(), &more, &[passed]), "something to write");
        let _ = std::fs::remove_dir_all(&repo);
    }

    #[test]
    fn tails_keep_the_end_of_the_output() {
        let long: String = (1..=40).map(|i| format!("line {i}\n")).collect();
        let t = tail(&long);
        assert!(t.starts_with("line 29") && t.ends_with("line 40"), "{t}");
        assert!(tail(&"x".repeat(5000)).chars().count() <= TAIL_CHARS + 3);
    }
}
