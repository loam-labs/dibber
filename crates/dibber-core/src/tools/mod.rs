//! Tools an agent can call.
//!
//! Two kinds:
//! - **work tools** (read files, run commands) return text to the model;
//! - **terminal tools** (`submit_for_review`, `approve`, ...) end the run and
//!   produce the `Outcome` the rails act on.
//!
//! Adding a tool = one struct implementing `Tool` + registering it in `roles.rs`.

pub mod browser;
pub mod finish;
pub mod fs;
pub mod git;
pub mod hashline;
pub mod lsp;
pub mod machine;
pub mod service;
pub mod shell;
pub mod skill;
pub mod web;
#[cfg(windows)]
mod winjob;

use std::collections::HashSet;
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Mutex, mpsc};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use serde_json::Value;

use crate::command_times::CommandTimes;
use crate::config::Preview;
use crate::llm::{ToolCall, ToolSpec};
use crate::workflow::Outcome;

/// What a tool may touch. One per agent run; nothing shared between runs.
#[derive(Clone)]
pub struct ToolCtx {
    /// All paths are confined to this directory (the ticket's worktree, or the repo).
    pub root: PathBuf,
    /// Shell prefix for `run_command`, e.g. `["cmd", "/C"]`.
    pub shell: Vec<String>,
    /// The longest any command may live (`run_command` however often it's
    /// waited on; `checks` whose usual time isn't known).
    pub command_timeout: Duration,
    /// When `run_command` checks in on a command it has no history for.
    pub command_check_in: Duration,
    /// How long commands usually take in this project (from past runs).
    pub command_times: Arc<CommandTimes>,
    /// Commands still running after their check-in, waiting on `wait_command`.
    pub commands: Arc<Mutex<Vec<shell::Running>>>,
    /// Numbers the running commands' ids (`c1`, `c2`...).
    pub next_command: Arc<AtomicU32>,
    /// Commands (normalized) that were stopped without ending; refused again
    /// until a file changes.
    pub stopped_commands: Arc<Mutex<HashSet<String>>>,
    /// Set by the orchestrator to stop the run (checked between turns and in long commands).
    pub cancel: Arc<AtomicBool>,
    /// How to run the app for `check_page`.
    pub preview: Preview,
    /// Where `check_page` saves screenshots (None = don't keep them).
    pub shots_dir: Option<PathBuf>,
    /// Coder runs: how to take the before/after screenshots when it submits
    /// (`requests`, `env` and `toolchain` are filled in then).
    pub shots: Option<Arc<crate::shots::Plan>>,
    /// The run's browser, started on first `check_page` and closed with the run.
    pub browser: Arc<Mutex<Option<crate::browser::Session>>>,
    /// `web_search` / `fetch_url`: the run's budget, cache and pages read.
    pub web: Arc<crate::web::WebRun>,
    /// The ticket's Docker services (`[services]`), if the project has any.
    pub services: Option<Arc<crate::services::Plan>>,
    /// Extra environment for every command, check and app server: what the
    /// services expose (e.g. `DATABASE_URL`). Filled by `start_services`.
    pub env: Vec<(String, String)>,
    /// Dibber's environment with secrets removed (`envscrub.rs`): everything an
    /// agent-controlled command starts from. `env` is added on top.
    pub base_env: Arc<Vec<(String, String)>>,
    /// The goal ids in `.dibber/product.md` (`G1`...). Empty = none to check against.
    pub goals: Vec<String>,
    /// Proposals must cite one of `goals` (bugs and security fixes excepted).
    pub goal_required: bool,
    /// A walkthrough run: the request's scenarios, which `submit_walkthrough` must all answer.
    pub walkthrough_scenarios: Vec<String>,
    /// What `start_services` brings up as the toolchain container, when the
    /// repo has a devcontainer.json (see `toolchain.rs`).
    pub toolchain_plan: Option<Arc<crate::toolchain::Plan>>,
    /// The container commands run in; None = on this machine.
    pub toolchain: Option<Arc<crate::toolchain::Toolchain>>,
    /// Why commands run on this machine although the repo has a dev
    /// container (no Docker, a definition Dibber can't run): for the health light.
    pub not_isolated: Option<String>,
    /// `[egress]` when enabled: the extra allowed hosts. None = open network.
    pub egress: Option<Vec<String>>,
    /// `[toolchain] mount` resolved: the container works on a synced volume.
    pub volume: bool,
    /// The project's language servers (`[[lsp]]`), started on first use.
    pub lsp: Arc<lsp::Lsp>,
}

impl ToolCtx {
    /// A context rooted at `root`, running commands with `shell`.
    pub fn new(root: impl Into<PathBuf>, shell: Vec<String>) -> Self {
        Self {
            root: root.into(),
            shell,
            command_timeout: Duration::from_secs(600),
            command_check_in: Duration::from_secs(15),
            command_times: Arc::new(CommandTimes::default()),
            commands: Arc::new(Mutex::new(Vec::new())),
            next_command: Arc::new(AtomicU32::new(0)),
            stopped_commands: Arc::new(Mutex::new(HashSet::new())),
            cancel: Arc::new(AtomicBool::new(false)),
            preview: Preview::default(),
            shots_dir: None,
            shots: None,
            browser: Arc::new(Mutex::new(None)),
            web: Arc::new(crate::web::WebRun::default()),
            services: None,
            env: vec![],
            base_env: Arc::new(crate::envscrub::scrubbed(crate::envscrub::current(), &Default::default())),
            goals: vec![],
            goal_required: false,
            walkthrough_scenarios: vec![],
            toolchain_plan: None,
            toolchain: None,
            not_isolated: None,
            egress: None,
            volume: false,
            lsp: Arc::new(lsp::Lsp::new(&[])),
        }
    }

    /// Give `cmd` the scrubbed environment plus what the services expose,
    /// instead of Dibber's own. Every command an agent controls starts this way.
    pub fn set_env(&self, cmd: &mut std::process::Command) {
        cmd.env_clear().envs(self.base_env.iter().map(|(k, v)| (k, v))).envs(self.env.iter().map(|(k, v)| (k, v)));
    }

    /// Start (or reuse) the ticket's services and put what they expose into
    /// `env`. Nothing to do without `[services]`.
    /// Plan the toolchain container if the tree at `root` has a
    /// devcontainer.json (call again once a tree that didn't exist is checked out).
    pub fn find_toolchain(&mut self, project: &str, owner: &str) {
        self.toolchain_plan = crate::devcontainer::find(&self.root).map(|_| {
            Arc::new(crate::toolchain::Plan {
                repo: self.root.clone(),
                project: project.to_string(),
                owner: owner.to_string(),
                worktree: self.root.clone(),
                egress: self.egress.clone(),
                volume: self.volume,
            })
        });
    }

    /// Then the toolchain container, when the repo defines one: if it can't
    /// come up, commands run on this machine and `not_isolated` says why.
    pub fn start_services(&mut self) -> Result<Vec<crate::services::Running>> {
        let up = match self.services.clone() {
            Some(plan) => plan.up(&self.cancel)?,
            None => vec![],
        };
        self.env = up.iter().flat_map(|s| s.env.clone()).collect();
        if let Some(plan) = self.toolchain_plan.clone()
            && self.toolchain.is_none()
        {
            match crate::toolchain::up(&plan, &up, &self.cancel) {
                Ok(tc) => self.toolchain = tc.map(Arc::new),
                Err(e) => self.not_isolated = Some(format!("{e:#}")),
            }
        }
        Ok(up)
    }

    /// Close the browser and stop the app server, if this run started them.
    pub fn close_browser(&self) {
        let session = self.browser.lock().map(|mut b| b.take());
        drop(session);
    }

    /// End of the run: stop every command still running, and the browser.
    pub fn close(&self) {
        let running = std::mem::take(&mut *self.commands.lock().unwrap_or_else(|e| e.into_inner()));
        drop(running); // dropping a `Running` stops it
        self.close_browser();
        self.web.close();
        self.lsp.close();
    }

    /// A file changed, so commands that hung before may behave differently now.
    pub fn note_edit(&self) {
        self.stopped_commands.lock().unwrap_or_else(|e| e.into_inner()).clear();
    }

    /// An edit tool changed `path`: its reply, plus the language server's
    /// diagnostics for the file when a `[[lsp]]` server covers it.
    pub fn after_edit(&self, path: &Path, reply: String) -> ToolResult {
        self.note_edit();
        let env: Vec<(String, String)> = self.base_env.iter().chain(&self.env).cloned().collect();
        ToolResult::Output(match self.lsp.after_edit(&self.root, path, &env) {
            Some(note) => format!("{reply}\n\n{note}"),
            None => reply,
        })
    }

    /// How long a project check may run: 10x its usual time (at least a
    /// minute), or the full command timeout when it has no history.
    pub fn check_timeout(&self, command: &str) -> Duration {
        self.command_times.typical(command).map_or(self.command_timeout, |t| {
            Duration::from_secs_f64(t * 10.0).clamp(Duration::from_secs(60), self.command_timeout)
        })
    }

    /// Has the run been told to stop?
    pub fn cancelled(&self) -> bool {
        self.cancel.load(Ordering::Relaxed)
    }

    /// Resolve a model-supplied relative path, refusing anything outside `root`.
    pub fn resolve(&self, rel: &str) -> Result<PathBuf> {
        let rel = Path::new(rel.trim());
        if rel.is_absolute() || rel.has_root() {
            bail!("use a path relative to the project root, not {}", rel.display());
        }
        let mut out = self.root.clone();
        let mut depth = 0usize;
        for c in rel.components() {
            match c {
                Component::Normal(p) => {
                    out.push(p);
                    depth += 1;
                }
                Component::CurDir => {}
                Component::ParentDir => {
                    if depth == 0 {
                        bail!("path escapes the project root: {}", rel.display());
                    }
                    out.pop();
                    depth -= 1;
                }
                _ => bail!("unsupported path: {}", rel.display()),
            }
        }
        Ok(out)
    }
}

/// What a tool returns: text, text with a screenshot, or a request to finish.
pub enum ToolResult {
    /// Text shown back to the model.
    Output(String),
    /// Text plus a PNG screenshot (shown to models that can read images).
    Image { text: String, png: Vec<u8> },
    /// Ends the run with this outcome.
    Finish(Outcome),
}

/// Something an agent can call.
pub trait Tool: Send + Sync {
    /// The name the model calls the tool by.
    fn name(&self) -> &str;
    /// What the tool is for, shown to the model.
    fn description(&self) -> &str;
    /// JSON Schema of the arguments object.
    fn parameters(&self) -> Value;
    /// Run the tool with the model's arguments.
    fn run(&self, args: Value, ctx: &ToolCtx) -> Result<ToolResult>;
    /// Whether calling it ends the run (`submit_for_review`, `escalate`, ...).
    fn is_terminal(&self) -> bool {
        false
    }
    /// How long a call may take before the loop stops waiting for it. Tools
    /// with their own timeout should allow that plus a little.
    fn time_limit(&self, _args: &Value, _ctx: &ToolCtx) -> Duration {
        DEFAULT_TIME_LIMIT
    }
}

/// Time limit for tools that don't set their own (file reads, grep, finishing).
pub const DEFAULT_TIME_LIMIT: Duration = Duration::from_secs(120);
/// After asking an overrunning tool to stop, how long to wait before giving up on it.
const STOP_GRACE: Duration = Duration::from_secs(5);

/// The set of tools one role may use.
#[derive(Default)]
pub struct Toolbox {
    tools: Vec<Arc<dyn Tool>>,
}

impl Toolbox {
    /// Add a tool to the set.
    pub fn with(mut self, tool: impl Tool + 'static) -> Self {
        self.tools.push(Arc::new(tool));
        self
    }

    /// The names of the tools in the set.
    pub fn names(&self) -> Vec<&str> {
        self.tools.iter().map(|t| t.name()).collect()
    }

    /// The tools as specs to hand to the model.
    pub fn specs(&self) -> Vec<ToolSpec> {
        self.specs_where(|_| true)
    }

    /// Only the tools that end the run: offered on the last turn.
    pub fn terminal_specs(&self) -> Vec<ToolSpec> {
        self.specs_where(|t| t.is_terminal())
    }

    fn specs_where(&self, keep: impl Fn(&dyn Tool) -> bool) -> Vec<ToolSpec> {
        self.tools
            .iter()
            .filter(|t| keep(t.as_ref()))
            .map(|t| ToolSpec {
                name: t.name().to_string(),
                description: t.description().to_string(),
                parameters: t.parameters(),
            })
            .collect()
    }

    /// Run a call. Errors become text for the model, so it can correct itself.
    ///
    /// The tool runs on its own thread with a time limit, so one that hangs
    /// (a command left holding its output open, a browser that never answers)
    /// costs the run a turn, not the whole run. Past the limit the tool is asked
    /// to stop (its own cancel flag); if it still doesn't return, it is left
    /// behind and the model is told.
    pub fn run(&self, call: &ToolCall, ctx: &ToolCtx) -> ToolResult {
        let Some(tool) = self.tools.iter().find(|t| t.name() == call.name) else {
            return ToolResult::Output(format!(
                "error: unknown tool '{}'. Available: {}",
                call.name,
                self.names().join(", ")
            ));
        };
        let args: Value = if call.arguments.trim().is_empty() {
            Value::Object(Default::default())
        } else {
            match serde_json::from_str(&call.arguments) {
                Ok(v) => v,
                Err(e) => return ToolResult::Output(format!("error: arguments are not valid JSON: {e}")),
            }
        };
        let limit = tool.time_limit(&args, ctx);

        // The call gets its own cancel flag: set when the run is cancelled or
        // the limit passes, without cancelling the run for an overrun.
        let mut call_ctx = ctx.clone();
        let stop = Arc::new(AtomicBool::new(false));
        call_ctx.cancel = stop.clone();
        let (tx, rx) = mpsc::channel();
        let worker = tool.clone();
        let spawned = std::thread::Builder::new().name(format!("tool-{}", call.name)).spawn(move || {
            let _ = tx.send(worker.run(args, &call_ctx));
        });
        if let Err(e) = spawned {
            return ToolResult::Output(format!("error: couldn't start the tool: {e}"));
        }

        let deadline = Instant::now() + limit;
        let result = loop {
            match rx.recv_timeout(Duration::from_millis(100)) {
                Ok(r) => break Some(r),
                Err(mpsc::RecvTimeoutError::Disconnected) => break None, // it panicked
                Err(mpsc::RecvTimeoutError::Timeout) => {}
            }
            if ctx.cancelled() || Instant::now() >= deadline {
                stop.store(true, Ordering::Relaxed);
                break rx.recv_timeout(STOP_GRACE).ok();
            }
        };
        match result {
            Some(Ok(r)) => r,
            Some(Err(e)) => ToolResult::Output(format!("error: {e:#}")),
            None if ctx.cancelled() => ToolResult::Output("error: stopped: the run was cancelled".into()),
            None if Instant::now() >= deadline => ToolResult::Output(format!(
                "error: {} didn't finish within {}s, so Dibber stopped waiting for it. Don't repeat the \
                 same call; try something smaller or different, or note that you couldn't verify this.",
                call.name,
                limit.as_secs()
            )),
            None => ToolResult::Output(format!("error: {} crashed", call.name)),
        }
    }
}

// ---- small helpers for tool implementations ----

/// A required string argument.
pub fn arg_str(args: &Value, key: &str) -> Result<String> {
    args.get(key)
        .and_then(Value::as_str)
        .map(str::to_string)
        .with_context(|| format!("missing string argument '{key}'"))
}

/// An optional unsigned number argument.
pub fn arg_opt_u64(args: &Value, key: &str) -> Option<u64> {
    args.get(key).and_then(Value::as_u64)
}

/// Keep the start and end of long output; models rarely need the middle.
/// The end gets two thirds: the last error sits in the tail about twice as
/// often as the first one sits in the head (Oppi's trajectory analysis).
/// Cuts land on line breaks when one is near, so no line is left half shown.
pub fn truncate(s: &str, max: usize) -> String {
    if s.len() <= max {
        return s.to_string();
    }
    let mut head_end = max / 3;
    while !s.is_char_boundary(head_end) {
        head_end -= 1;
    }
    let mut tail_start = s.len() - (max - max / 3);
    while !s.is_char_boundary(tail_start) {
        tail_start += 1;
    }
    // Snap to a line break within the last or first quarter of each part.
    let slack = max / 12;
    if let Some(i) = s[..head_end].rfind('\n').filter(|&i| head_end - i <= slack) {
        head_end = i + 1;
    }
    if let Some(i) = s[tail_start..].find('\n').filter(|&i| i < slack) {
        tail_start += i + 1;
    }
    format!("{}\n... [{} bytes omitted] ...\n\n{}", &s[..head_end], tail_start - head_end, &s[tail_start..])
}

/// Terminal output with progress bars redraws a line with `\r`; only the last
/// frame of each line is what a person would see.
pub fn collapse_redraws(s: &str) -> String {
    if !s.contains('\r') {
        return s.to_string();
    }
    s.split('\n')
        .map(|line| {
            let line = line.strip_suffix('\r').unwrap_or(line);
            line.rsplit('\r').next().unwrap_or(line)
        })
        .collect::<Vec<_>>()
        .join("\n")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn paths_are_confined_to_root() {
        let ctx = ToolCtx::new("/repo", vec![]);
        assert_eq!(ctx.resolve("src/a.rs").unwrap(), PathBuf::from("/repo/src/a.rs"));
        assert_eq!(ctx.resolve("src/../b.rs").unwrap(), PathBuf::from("/repo/b.rs"));
        assert!(ctx.resolve("../etc/passwd").is_err());
        assert!(ctx.resolve("src/../../x").is_err());
        assert!(ctx.resolve("/etc/passwd").is_err());
        #[cfg(windows)]
        assert!(ctx.resolve("C:\\Windows").is_err());
    }

    /// Sleeps; `obeys` = stops early when asked (like run_shell does).
    struct Sleepy {
        obeys: bool,
    }
    impl Tool for Sleepy {
        fn name(&self) -> &str {
            "sleepy"
        }
        fn description(&self) -> &str {
            ""
        }
        fn parameters(&self) -> Value {
            serde_json::json!({})
        }
        fn run(&self, _: Value, ctx: &ToolCtx) -> Result<ToolResult> {
            for _ in 0..600 {
                if self.obeys && ctx.cancelled() {
                    return Ok(ToolResult::Output("stopped early".into()));
                }
                std::thread::sleep(Duration::from_millis(100));
            }
            Ok(ToolResult::Output("done".into()))
        }
        fn time_limit(&self, _: &Value, _: &ToolCtx) -> Duration {
            Duration::from_millis(300)
        }
    }

    /// A tool that overruns its limit costs one call, not the run.
    #[test]
    fn tools_have_a_time_limit() {
        let ctx = ToolCtx::new(std::env::temp_dir(), vec![]);
        let call = ToolCall { id: "1".into(), name: "sleepy".into(), arguments: "{}".into() };

        let start = Instant::now();
        let ToolResult::Output(out) = Toolbox::default().with(Sleepy { obeys: true }).run(&call, &ctx) else {
            panic!()
        };
        assert_eq!(out, "stopped early");
        assert!(start.elapsed() < Duration::from_secs(3), "{:?}", start.elapsed());
        assert!(!ctx.cancelled(), "an overrun doesn't cancel the run");

        let start = Instant::now();
        let ToolResult::Output(out) = Toolbox::default().with(Sleepy { obeys: false }).run(&call, &ctx) else {
            panic!()
        };
        assert!(out.contains("didn't finish within"), "{out}");
        assert!(start.elapsed() < STOP_GRACE + Duration::from_secs(3), "{:?}", start.elapsed());
    }

    #[test]
    fn truncate_keeps_both_ends() {
        let s = "a".repeat(50) + &"b".repeat(50);
        let t = truncate(&s, 30);
        assert!(t.starts_with(&"a".repeat(10)) && t.ends_with(&"b".repeat(20)));
        assert!(t.contains("70 bytes omitted"), "{t}");
    }

    #[test]
    fn truncate_cuts_on_line_breaks() {
        let s: String = (0..200).map(|i| format!("line {i:03}\n")).collect();
        let t = truncate(&s, 300);
        let (head, tail) = t.split_once("\n... [").unwrap();
        assert!(head.ends_with('\n') && head.lines().all(|l| l.len() == 8), "{head}");
        let tail = tail.split_once("\n\n").unwrap().1;
        assert!(tail.starts_with("line ") && tail.ends_with("line 199\n"), "{tail}");
    }

    #[test]
    fn collapse_redraws_keeps_last_frame() {
        assert_eq!(collapse_redraws("10%\r50%\r100%\ndone\r\n"), "100%\ndone\n");
        assert_eq!(collapse_redraws("plain"), "plain");
    }
}
