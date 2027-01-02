//! `run_command` and `wait_command`: run command lines in the project root
//! (the ticket's worktree) without letting one that never ends stall the run.
//!
//! A command runs until it ends or until its check-in time: about 3x how long
//! the same command took before in this project (`command_times`), else the
//! project's `command_check_in_secs`. If it is still going then, the agent gets
//! the output so far and what the command looks like it is doing (busy on CPU
//! and silent: probably a loop; idle and silent: a server or a prompt; printing:
//! working), plus an id. It then decides: `wait_command` to keep waiting, or to
//! stop it. Nothing outlives the run, and no command lives past
//! `command_timeout`.

use std::io::Read;
use std::process::{Child, Command, ExitStatus, Stdio};
use std::sync::{Arc, Mutex, mpsc};
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use serde_json::{Value, json};

use super::{Tool, ToolCtx, ToolResult, arg_opt_u64, arg_str, collapse_redraws, truncate};
use crate::command_times::normalize;
use crate::config::DIBBER_DIR;

/// Most commands one run may have going at once.
const MAX_RUNNING: usize = 3;
/// `wait_command`'s wait when the agent doesn't say.
const DEFAULT_WAIT: Duration = Duration::from_secs(30);
/// Output within this long counts as "still printing".
const PRINTING: Duration = Duration::from_secs(3);
/// At or above this many cores, a command counts as busy.
const BUSY_CORES: f64 = 0.5;

/// The `run_command` tool: run a shell command with a timeout.
pub struct RunCommand {
    description: String,
}

impl RunCommand {
    /// `shell` is the configured prefix, e.g. `bash -c`, named in the description
    /// so the model writes commands for the right shell.
    pub fn new(shell: &[String]) -> Self {
        let name = shell
            .first()
            .map(|p| p.rsplit(['/', '\\']).next().unwrap_or(p).trim_end_matches(".exe").to_string())
            .unwrap_or_default();
        Self {
            description: format!(
                "Run a `{name}` command in the project root and return exit code + output. \
                 Use it to build, run tests and inspect the project. Non-interactive only. \
                 If it hasn't ended after `wait_secs` (default: a little over how long it took before \
                 in this project, else 15s) you get the output so far, what it looks like it is doing, \
                 and an id: then use wait_command to keep waiting or to stop it. \
                 Everything the command starts is stopped when it ends, so don't start servers \
                 here: check_page opens project files ('index.html') and starts the app itself."
            ),
        }
    }
}

impl Tool for RunCommand {
    fn name(&self) -> &str {
        "run_command"
    }
    fn description(&self) -> &str {
        &self.description
    }
    fn parameters(&self) -> Value {
        json!({"type":"object","properties":{
            "command":{"type":"string"},
            "wait_secs":{"type":"integer","description":"how long to wait before checking in; set it near how long you expect the command to take (max 600)"}
        },"required":["command"]})
    }
    fn run(&self, args: Value, ctx: &ToolCtx) -> Result<ToolResult> {
        let command = arg_str(&args, "command")?;
        if let Some(refusal) = preflight(&command, ctx) {
            return Ok(ToolResult::Output(refusal));
        }
        let id = format!("c{}", ctx.next_command.fetch_add(1, std::sync::atomic::Ordering::Relaxed) + 1);
        let running = Running::start(&command, ctx, id, ctx.command_timeout)?;
        Ok(ToolResult::Output(settle(running, check_in(&args, &command, ctx), ctx)))
    }
    fn time_limit(&self, args: &Value, ctx: &ToolCtx) -> Duration {
        // Its wait, plus time to stop what it started and collect output.
        let command = args.get("command").and_then(Value::as_str).unwrap_or("");
        check_in(args, command, ctx) + Duration::from_secs(30)
    }
}

/// Check on, or stop, a command `run_command` left running.
pub struct WaitCommand;

impl Tool for WaitCommand {
    fn name(&self) -> &str {
        "wait_command"
    }
    fn description(&self) -> &str {
        "Check on a command that run_command left running (it gave you its id): wait up to `secs` \
         more for it to end (default 30), or stop it with `stop: true`. If it should have finished \
         by now, stop it and find out why instead of waiting longer."
    }
    fn parameters(&self) -> Value {
        json!({"type":"object","properties":{
            "id":{"type":"string"},
            "secs":{"type":"integer","description":"how much longer to wait (default 30)"},
            "stop":{"type":"boolean"}
        },"required":["id"]})
    }
    fn run(&self, args: Value, ctx: &ToolCtx) -> Result<ToolResult> {
        let id = arg_str(&args, "id")?;
        let taken = {
            let mut list = ctx.commands.lock().unwrap_or_else(|e| e.into_inner());
            match list.iter().position(|r| r.id == id) {
                Some(i) => Ok(list.remove(i)),
                None => Err(list.iter().map(|r| format!("{} (`{}`)", r.id, r.command)).collect::<Vec<_>>()),
            }
        };
        let mut running = match taken {
            Ok(r) => r,
            Err(ids) => {
                let others = if ids.is_empty() { "none".to_string() } else { ids.join(", ") };
                return Ok(ToolResult::Output(format!(
                    "error: no command '{id}' is running (it may have ended or been stopped). Running: {others}"
                )));
            }
        };
        if args.get("stop").and_then(Value::as_bool).unwrap_or(false) {
            let out = running.stop();
            remember_stopped(&running.command, ctx);
            return Ok(ToolResult::Output(out));
        }
        Ok(ToolResult::Output(settle(running, wait(&args, ctx), ctx)))
    }
    fn time_limit(&self, args: &Value, ctx: &ToolCtx) -> Duration {
        wait(args, ctx) + Duration::from_secs(30)
    }
}

fn wait(args: &Value, ctx: &ToolCtx) -> Duration {
    arg_opt_u64(args, "secs")
        .map_or(DEFAULT_WAIT, Duration::from_secs)
        .clamp(Duration::from_secs(1), ctx.command_timeout)
}

/// How long `run_command` waits before checking in: what the agent asked for,
/// else learned from this command's history, else the project's default.
/// `timeout_secs` is the old name for `wait_secs`.
fn check_in(args: &Value, command: &str, ctx: &ToolCtx) -> Duration {
    let asked = arg_opt_u64(args, "wait_secs").or_else(|| arg_opt_u64(args, "timeout_secs"));
    asked
        .map(Duration::from_secs)
        .or_else(|| ctx.command_times.typical(command).map(learned_check_in))
        .unwrap_or(ctx.command_check_in)
        .clamp(Duration::from_secs(1), ctx.command_timeout)
}

/// A command that usually takes `typical` seconds gets 3x that before Dibber
/// checks in, within 5..30s: a hung 2s test costs 6s, not minutes.
pub fn learned_check_in(typical: f64) -> Duration {
    Duration::from_secs_f64((typical * 3.0).clamp(5.0, 30.0))
}

/// Wait up to `wait` for `running`; keep it if it's still going.
fn settle(mut running: Running, wait: Duration, ctx: &ToolCtx) -> String {
    let (state, out) = running.step(wait, ctx);
    match state {
        State::Pending => ctx.commands.lock().unwrap_or_else(|e| e.into_inner()).push(running),
        State::Stopped => remember_stopped(&running.command, ctx),
        State::Finished => {}
    }
    out
}

fn remember_stopped(command: &str, ctx: &ToolCtx) {
    ctx.stopped_commands.lock().unwrap_or_else(|e| e.into_inner()).insert(normalize(command));
}

/// Reasons not to run a command at all, as the error the agent sees.
fn preflight(command: &str, ctx: &ToolCtx) -> Option<String> {
    let key = normalize(command);
    {
        let list = ctx.commands.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(r) = list.iter().find(|r| normalize(&r.command) == key) {
            return Some(format!(
                "error: that command is already running as {id}. Use wait_command {{\"id\":\"{id}\"}} to see how \
                 it's doing, or stop it first.",
                id = r.id
            ));
        }
        if list.len() >= MAX_RUNNING {
            let ids: Vec<&str> = list.iter().map(|r| r.id.as_str()).collect();
            return Some(format!(
                "error: {} commands are already running ({}). Stop or finish one with wait_command first.",
                list.len(),
                ids.join(", ")
            ));
        }
    }
    if ctx.stopped_commands.lock().unwrap_or_else(|e| e.into_inner()).contains(&key) {
        return Some(
            "error: not run: this exact command didn't end last time and was stopped, and no file has \
             changed since. It would hang the same way. Change the code or the command first (for \
             example give the test runner a per-test time limit, or run a single test)."
                .into(),
        );
    }
    if starts_preview(&key, &ctx.preview.start) {
        return Some(
            "error: not run: that starts the app server, which run_command can't keep running. Use \
             check_page: it starts the app ([preview] start) for you."
                .into(),
        );
    }
    if let Some(refusal) = changes_the_machine(command, ctx) {
        return Some(refusal);
    }
    syntax_error(command, ctx).map(|e| {
        format!(
            "error: not run: the shell can't read this command as written:\n{e}\nFix the quoting. For \
             a multi-line script, write it to a file with write_file and run that."
        )
    })
}

/// The refusal for a command that would change more than the project, unless
/// it runs in a container. For every tool that runs what a model wrote.
pub(super) fn changes_the_machine(command: &str, ctx: &ToolCtx) -> Option<String> {
    let part = if ctx.toolchain.is_none() { super::machine::machine_change(command)? } else { return None };
    Some(format!(
        "error: not run: `{part}` changes the whole computer, and other work there depends on it. Use what \
         is installed if it fits, or a version that belongs to this project, such as a dev dependency. If \
         only this will do, don't look for a way around it: escalate if you can, or say in your summary \
         which command the product manager has to run and why."
    ))
}

/// For POSIX shells: `sh -n` reads the command without running it. Catches
/// broken quoting and unterminated here-documents, which otherwise run as
/// something else entirely (and can hang).
fn syntax_error(command: &str, ctx: &ToolCtx) -> Option<String> {
    let (prog, prefix) = ctx.shell.split_first()?;
    let name = prog.rsplit(['/', '\\']).next().unwrap_or(prog).trim_end_matches(".exe");
    if !matches!(name, "bash" | "sh" | "dash" | "zsh") {
        return None;
    }
    // dash and macOS sh accept an unterminated here-document silently under
    // `-n`, so don't rely on the shell to warn about it.
    if let Some(word) = unterminated_heredoc(command) {
        return Some(format!("here-document delimited by end of command (wanted `{word}`)"));
    }
    let mut cmd = crate::proc::command(prog);
    cmd.arg("-n").args(prefix).arg(command).current_dir(&ctx.root).stdin(Stdio::null());
    ctx.set_env(&mut cmd); // reads only, but keep one rule for every spawn
    let out = cmd.output().ok()?;
    let stderr = String::from_utf8_lossy(&out.stderr).trim().to_string();
    (!out.status.success() || stderr.contains("here-document")).then_some(stderr)
}

/// The delimiter of the first here-document (`<<EOF`, `<<-'EOF'`) that no later
/// line closes. `<<<` here-strings and `1<<2` shifts (delimiter must start with
/// a letter, `_` or a quote) are not here-documents.
fn unterminated_heredoc(command: &str) -> Option<String> {
    let lines: Vec<&str> = command.lines().collect();
    for (i, line) in lines.iter().enumerate() {
        let mut rest = *line;
        while let Some(at) = rest.find("<<") {
            let (before, after) = (&rest[..at], &rest[at + 2..]);
            rest = after;
            if before.ends_with('<') || after.starts_with('<') {
                continue; // `<<<` here-string
            }
            let (strip_tabs, after) = after.strip_prefix('-').map_or((false, after), |a| (true, a));
            let word = after.trim_start().trim_start_matches(['\'', '"', '\\']);
            if !word.starts_with(|c: char| c.is_ascii_alphabetic() || c == '_') {
                continue;
            }
            let end = word.find(|c: char| !(c.is_ascii_alphanumeric() || c == '_')).unwrap_or(word.len());
            let word = &word[..end];
            let closed = lines[i + 1..].iter().any(|l| {
                let l = if strip_tabs { l.trim_start_matches('\t') } else { l };
                l == word
            });
            if !closed {
                return Some(word.to_string());
            }
        }
    }
    None
}

/// Does any part of `command` (split at `;`, `&`, `|`) start the project's
/// `[preview] start`? `{port}` matches any one word, or nothing.
fn starts_preview(command: &str, start: &str) -> bool {
    let pattern = normalize(start);
    if pattern.is_empty() {
        return false;
    }
    command
        .split([';', '&', '|'])
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .any(|seg| wildcard(seg, &pattern) || wildcard(seg, &pattern.replace(" {port}", "")))
}

fn wildcard(text: &str, pattern: &str) -> bool {
    match pattern.split_once("{port}") {
        None => text == pattern,
        Some((head, rest)) => text.strip_prefix(head).is_some_and(|t| {
            let word = t.find(' ').unwrap_or(t.len());
            (0..=word).any(|n| t.is_char_boundary(n) && wildcard(&t[n..], rest))
        }),
    }
}

/// Run `command` to the end (or `timeout`). Used by the orchestrator for
/// `checks`. Everything the command starts is stopped when it returns, so a
/// background process (`server &`) can't leak or hang it.
pub fn run_shell(command: &str, ctx: &ToolCtx, timeout: Duration) -> Result<String> {
    let mut running = Running::start(command, ctx, String::new(), timeout)?;
    Ok(running.step(timeout, ctx).1)
}

enum State {
    Finished,
    /// Still going; the caller keeps it.
    Pending,
    /// Killed: timed out, cancelled, or stopped.
    Stopped,
}

/// A command that is running, with its output collected as it arrives.
/// Dropping it stops the command and everything it started.
pub struct Running {
    pub id: String,
    pub command: String,
    /// Where long output is saved (the run's project root).
    root: std::path::PathBuf,
    proc: Contained,
    stdout: Drain,
    stderr: Drain,
    started: Instant,
    /// It is killed at `started + lifetime`, however often it is waited on.
    lifetime: Duration,
    /// How long it usually takes in this project, if known.
    typical: Option<f64>,
    done: bool,
    /// Run in the toolchain container: stopping it also kills its process
    /// group in there (killing the `docker exec` client alone doesn't).
    inside: Option<(std::sync::Arc<crate::toolchain::Toolchain>, String)>,
}

impl Running {
    fn start(command: &str, ctx: &ToolCtx, id: String, lifetime: Duration) -> Result<Self> {
        let (mut cmd, inside) = match &ctx.toolchain {
            // `docker exec` in the ticket's container. The client keeps Dibber's own
            // environment (it talks to Docker); the command gets only what the container sets.
            Some(tc) => {
                tc.before().context("copying the worktree into the container")?;
                let exec = crate::toolchain::exec_id();
                (tc.command(&exec, command, &ctx.env), Some((tc.clone(), exec)))
            }
            None => {
                let (prog, prefix) = ctx.shell.split_first().context("no shell configured")?;
                let mut cmd = crate::proc::command(prog);
                cmd.args(prefix).arg(command).current_dir(&ctx.root);
                ctx.set_env(&mut cmd);
                (cmd, None)
            }
        };
        cmd.stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped());
        let mut proc = Contained::spawn(&mut cmd).with_context(|| format!("starting {:?}", cmd.get_program()))?;
        // Drain both pipes on threads so a chatty process can't deadlock on a full pipe.
        let stdout = Drain::new(proc.child.stdout.take().unwrap());
        let stderr = Drain::new(proc.child.stderr.take().unwrap());
        Ok(Self {
            id,
            command: command.to_string(),
            root: ctx.root.clone(),
            proc,
            stdout,
            stderr,
            started: Instant::now(),
            lifetime,
            typical: ctx.command_times.typical(command),
            done: false,
            inside,
        })
    }

    /// Stop the command and everything it started, here and in its container.
    fn kill(&mut self) -> Stopped {
        if let Some((tc, exec)) = &self.inside {
            tc.stop(exec);
        }
        self.proc.kill_all()
    }

    /// Wait up to `wait` for the command to end.
    fn step(&mut self, wait: Duration, ctx: &ToolCtx) -> (State, String) {
        let hard = self.started + self.lifetime;
        let deadline = (Instant::now() + wait).min(hard);
        let cpu_before = (Instant::now(), self.proc.cpu_time());
        let status = loop {
            match self.proc.child.try_wait() {
                Ok(Some(s)) => break Some(s),
                Ok(None) => {}
                Err(e) => return (State::Stopped, self.wrap_up(None, format!("error: {e}"), None)),
            }
            self.proc.track();
            if ctx.cancelled() || Instant::now() >= deadline {
                break None;
            }
            std::thread::sleep(Duration::from_millis(100));
        };
        if let Some(s) = status {
            let code = s.code().map_or("signal".into(), |c| c.to_string());
            let head = format!("exit code: {code} (took {:.1}s)", self.started.elapsed().as_secs_f64());
            return (State::Finished, self.wrap_up(Some(s), head, None));
        }
        if ctx.cancelled() {
            return (State::Stopped, self.wrap_up(None, "cancelled".into(), None));
        }
        let doing = self.doing(cores(cpu_before, self.proc.cpu_time()));
        if Instant::now() >= hard {
            let head = format!("timed out after {}s (killed): {}", self.lifetime.as_secs(), doing.status);
            return (State::Stopped, self.wrap_up(None, head, Some(TIMEOUT_NOTE)));
        }
        (State::Pending, self.check_in_report(&doing))
    }

    /// Stop it now (`wait_command` with `stop`).
    fn stop(&mut self) -> String {
        let head = format!("stopped after {:.0}s", self.started.elapsed().as_secs_f64());
        self.wrap_up(None, head, Some(STOPPED_NOTE))
    }

    /// What it looks like it is doing, from its output and CPU use.
    fn doing(&self, cores: Option<f64>) -> Doing {
        let last = [self.stdout.last_output(), self.stderr.last_output()].into_iter().flatten().max();
        let quiet = last.unwrap_or(self.started).elapsed();
        let busy = cores.map(|c| c >= BUSY_CORES);
        let cpu = match cores {
            Some(c) if c >= BUSY_CORES => format!(", CPU busy (~{c:.1} cores)"),
            Some(_) => ", CPU idle".into(),
            None => String::new(),
        };
        if quiet < PRINTING {
            return Doing { status: format!("still printing output{cpu}"), hint: PRINTING_HINT };
        }
        let status = format!("no output for {}s{cpu}", quiet.as_secs());
        let hint = match busy {
            Some(true) => BUSY_HINT,
            Some(false) => IDLE_HINT,
            None => QUIET_HINT,
        };
        Doing { status, hint }
    }

    fn check_in_report(&self, doing: &Doing) -> String {
        let mut out =
            format!("still running after {}s (id {}): {}", self.started.elapsed().as_secs(), self.id, doing.status);
        if let Some(t) = self.typical {
            out.push_str(&format!("\n`{}` usually finishes in {t:.1}s in this project.", self.command.trim()));
        }
        for (label, drain) in [("stdout", &self.stdout), ("stderr", &self.stderr)] {
            let text = drain.text();
            if !text.trim().is_empty() {
                out.push_str(&format!("\n--- {label} so far ---\n{}", tail(text.trim_end(), CHECK_IN_TAIL)));
            }
        }
        out.push_str(&format!(
            "\n\n{} wait_command {{\"id\":\"{id}\"}} keeps waiting (`secs`, default 30); \
             {{\"id\":\"{id}\",\"stop\":true}} stops it. It is stopped anyway after {}s or when your run ends.",
            doing.hint,
            self.lifetime.as_secs(),
            id = self.id
        ));
        out
    }

    /// Stop everything it started, collect the output, and format the result.
    fn wrap_up(&mut self, status: Option<ExitStatus>, head: String, note: Option<&str>) -> String {
        // The output ends when everything holding the pipes is gone, not when the
        // shell is: a process left in the background (`node server.js &`) keeps them
        // open forever. Give stragglers a moment, then stop everything it started.
        let grace = Instant::now() + Duration::from_secs(if status.is_some() { 2 } else { 0 });
        let lingered = !(self.stdout.wait(grace) & self.stderr.wait(grace));
        let stopped = self.kill();
        self.done = true;
        let after_kill = Instant::now() + Duration::from_secs(5);
        self.stdout.wait(after_kill);
        self.stderr.wait(after_kill);
        let stdout = collapse_redraws(&self.stdout.text());
        let stderr = collapse_redraws(&self.stderr.text());

        let mut out = head;
        if !stdout.trim().is_empty() {
            out.push_str(&format!("\n--- stdout ---\n{}", stdout.trim_end()));
        }
        if !stderr.trim().is_empty() {
            out.push_str(&format!("\n--- stderr ---\n{}", stderr.trim_end()));
        }
        // What the command changed in a volume-backed container goes back to the worktree.
        if let Some((tc, _)) = &self.inside
            && let Err(e) = tc.after()
        {
            out.push_str(&format!("\n\nDibber couldn't copy the command's file changes back to the worktree: {e:#}"));
        }
        // Hosts the egress proxy refused meanwhile, so the coder knows why a fetch failed.
        if let Some((tc, _)) = &self.inside {
            let blocked = tc.new_blocked();
            if !blocked.is_empty() {
                out.push_str(&format!("\n\n{}", crate::egress::blocked_note(&blocked)));
            }
        }
        // Only say Dibber stopped it when it did; never claim it on a guess.
        if !stopped.survivors.is_empty() {
            out.push_str(&format!("\n\n{}", survivors_note(&stopped.survivors)));
        } else if status.is_some() && (lingered || !stopped.background.is_empty()) {
            let what = if stopped.background.is_empty() {
                "a process".to_string()
            } else {
                format!("`{}`", stopped.background.join("`, `"))
            };
            out.push_str(&format!("\n\nnote: the command left {what} running in the background; {BACKGROUND_NOTE}"));
        }
        if let Some(note) = note {
            out.push_str(&format!("\n\n{note}"));
        }
        if out.len() <= MAX_OUTPUT {
            return out;
        }
        // Too long to show whole: keep everything in a file the model can read
        // (git-ignored with the rest of `.dibber/runs/`).
        let rel = format!("{DIBBER_DIR}/runs/output/{}.log", chrono::Utc::now().format("%Y%m%d-%H%M%S%3f"));
        let saved = self.root.join(&rel);
        let note =
            match saved.parent().map(std::fs::create_dir_all).transpose().and_then(|_| std::fs::write(&saved, &out)) {
                Ok(()) => format!(
                    "\n\n[output shortened; all {} lines are in {rel}: use read_file with offset]",
                    out.lines().count()
                ),
                Err(_) => String::new(),
            };
        truncate(&out, MAX_OUTPUT) + &note
    }
}

impl Drop for Running {
    fn drop(&mut self) {
        if !self.done {
            self.kill();
        }
    }
}

struct Doing {
    status: String,
    hint: &'static str,
}

/// CPU cores used between two samples, if both could be read.
fn cores(before: (Instant, Option<Duration>), after: Option<Duration>) -> Option<f64> {
    let wall = before.0.elapsed().as_secs_f64();
    let used = after?.checked_sub(before.1?)?.as_secs_f64();
    (wall >= 0.5).then(|| used / wall)
}

/// The end of `s`, at most `max` bytes.
fn tail(s: &str, max: usize) -> String {
    if s.len() <= max {
        return s.to_string();
    }
    let mut start = s.len() - max;
    while !s.is_char_boundary(start) {
        start += 1;
    }
    format!("[... {start} bytes before ...]\n{}", &s[start..])
}

/// Processes Dibber started for this command and could not stop.
fn survivors_note(names: &[String]) -> String {
    format!(
        "warning: the command left `{}` running in the background and Dibber could not stop it. It may keep \
         files in this folder open. Don't start servers or background processes with run_command: use \
         check_page to look at the app.",
        names.join("`, `")
    )
}

/// Longer output is shortened (start and end kept) and saved in full.
const MAX_OUTPUT: usize = 20_000;
/// How much of each stream a check-in shows.
const CHECK_IN_TAIL: usize = 3_000;

const BUSY_HINT: &str = "It is using CPU but printing nothing: often an infinite loop. If it should have \
     finished by now, stop it and look at the code it runs.";
const IDLE_HINT: &str = "It is idle and printing nothing: probably waiting (a server, a prompt for input, \
     the network). run_command can't keep a server running; stop it.";
const QUIET_HINT: &str = "It is printing nothing. If it should have finished by now, stop it and find out why.";
const PRINTING_HINT: &str = "It is still printing, so it is probably making progress.";

const BACKGROUND_NOTE: &str = "Dibber stopped it. run_command stops everything a command starts when it returns, so it \
     can't keep a server running. To look at the app use check_page: it serves project files over http \
     ('index.html') and starts the app configured in [preview].";

const TIMEOUT_NOTE: &str = "note: a command that doesn't end is usually a server or watcher (run_command can't \
     keep one running; use check_page to look at the app), an infinite loop in the code or test it ran, or a \
     test runner with no per-test time limit (give it one). Change something before running it again.";

const STOPPED_NOTE: &str = "note: running this exact command again is refused until a file changes. Find out \
     why it didn't end (a loop in the code or test, a server, a prompt for input), or make the command smaller.";

/// Collects one output pipe on its own thread, so the caller can stop waiting.
struct Drain {
    buf: Arc<Mutex<Vec<u8>>>,
    last: Arc<Mutex<Option<Instant>>>,
    done: mpsc::Receiver<()>,
    finished: bool,
}

impl Drain {
    fn new(mut pipe: impl Read + Send + 'static) -> Self {
        let buf = Arc::new(Mutex::new(Vec::new()));
        let last = Arc::new(Mutex::new(None));
        let (tx, done) = mpsc::channel();
        let (sink, stamp) = (buf.clone(), last.clone());
        std::thread::spawn(move || {
            let mut chunk = [0u8; 8192];
            while let Ok(n @ 1..) = pipe.read(&mut chunk) {
                sink.lock().unwrap_or_else(|e| e.into_inner()).extend_from_slice(&chunk[..n]);
                *stamp.lock().unwrap_or_else(|e| e.into_inner()) = Some(Instant::now());
            }
            let _ = tx.send(());
        });
        Self { buf, last, done, finished: false }
    }

    /// Wait until the pipe closes or `deadline` passes; true if it closed.
    fn wait(&mut self, deadline: Instant) -> bool {
        if !self.finished {
            let left = deadline.saturating_duration_since(Instant::now());
            self.finished = !matches!(self.done.recv_timeout(left), Err(mpsc::RecvTimeoutError::Timeout));
        }
        self.finished
    }

    /// What has arrived so far.
    fn text(&self) -> String {
        String::from_utf8_lossy(&self.buf.lock().unwrap_or_else(|e| e.into_inner())).into_owned()
    }

    /// When output last arrived, if any has.
    fn last_output(&self) -> Option<Instant> {
        *self.last.lock().unwrap_or_else(|e| e.into_inner())
    }
}

/// A child process plus everything it starts, so all of it can be stopped,
/// including descendants whose parent has already exited. Unix: a process
/// group. Windows: a job object (`taskkill /T` can't find orphans), plus the
/// Store-app processes that never join it (see `winjob`).
pub struct Contained {
    pub child: Child,
    #[cfg(windows)]
    job: Option<super::winjob::Job>,
}

/// What `Contained::kill_all` stopped.
#[derive(Debug, Default)]
pub struct Stopped {
    /// Processes it had started that were still running besides itself.
    pub background: Vec<String>,
    /// Processes that were still running afterwards: it could not stop them.
    pub survivors: Vec<String>,
}

impl Contained {
    /// Spawn the command so that it and its children can be stopped together.
    pub fn spawn(cmd: &mut Command) -> std::io::Result<Self> {
        #[cfg(unix)]
        {
            use std::os::unix::process::CommandExt;
            cmd.process_group(0);
        }
        let child = cmd.spawn()?;
        #[cfg(windows)]
        let job = super::winjob::Job::new().and_then(|mut j| j.assign(&child).then_some(j));
        Ok(Self {
            child,
            #[cfg(windows)]
            job,
        })
    }

    /// Note what it has started so far, so `kill_all` can find it later.
    /// Cheap; call it while waiting.
    pub fn track(&mut self) {
        #[cfg(windows)]
        if let Some(job) = &mut self.job {
            job.track();
        }
    }

    /// Stop the process and everything it started, and say what that was.
    /// Safe to call more than once.
    pub fn kill_all(&mut self) -> Stopped {
        let root = self.child.id();
        let mut stopped = Stopped::default();
        #[cfg(windows)]
        {
            if let Some(job) = &mut self.job {
                (stopped.background, stopped.survivors) = job.stop(root);
            }
            // Also catches anything started before the job was assigned.
            let _ = crate::proc::command("taskkill")
                .args(["/PID", &root.to_string(), "/T", "/F"])
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status();
        }
        #[cfg(unix)]
        {
            stopped.background = group_members(root).into_iter().filter(|(pid, _)| *pid != root).map(|m| m.1).collect();
            let _ = crate::proc::command("kill").args(["-KILL", &format!("-{root}")]).stderr(Stdio::null()).status();
        }
        let _ = self.child.kill();
        let _ = self.child.wait();
        #[cfg(unix)]
        {
            let deadline = Instant::now() + Duration::from_secs(2);
            loop {
                let left = group_members(root);
                if left.is_empty() || Instant::now() >= deadline {
                    stopped.survivors = left.into_iter().map(|m| m.1).collect();
                    break;
                }
                std::thread::sleep(Duration::from_millis(50));
            }
        }
        stopped
    }

    /// CPU time used so far by the process and everything it started, if the
    /// OS will say.
    pub fn cpu_time(&self) -> Option<Duration> {
        #[cfg(windows)]
        return self.job.as_ref()?.cpu_time();
        #[cfg(unix)]
        {
            let out =
                crate::proc::command("ps").args(["-A", "-o", "pgid=,time="]).stderr(Stdio::null()).output().ok()?;
            let group = self.child.id().to_string();
            let mut secs = 0.0;
            for line in String::from_utf8_lossy(&out.stdout).lines() {
                let mut cols = line.split_whitespace();
                if cols.next() == Some(group.as_str()) {
                    secs += cols.next().and_then(ps_time).unwrap_or(0.0);
                }
            }
            return Some(Duration::from_secs_f64(secs));
        }
        #[allow(unreachable_code)]
        None
    }
}

/// Live (not zombie) processes in group `pgid`: pid and command name.
#[cfg(unix)]
fn group_members(pgid: u32) -> Vec<(u32, String)> {
    let Ok(out) =
        crate::proc::command("ps").args(["-A", "-o", "pgid=,pid=,stat=,comm="]).stderr(Stdio::null()).output()
    else {
        return Vec::new();
    };
    let group = pgid.to_string();
    String::from_utf8_lossy(&out.stdout)
        .lines()
        .filter_map(|line| {
            let mut cols = line.split_whitespace();
            (cols.next()? == group).then_some(())?;
            let pid = cols.next()?.parse().ok()?;
            (!cols.next()?.starts_with('Z')).then_some(())?;
            Some((pid, cols.collect::<Vec<_>>().join(" ")))
        })
        .collect()
}

/// `ps` CPU time: `[[dd-]hh:]mm:ss[.ss]`.
#[cfg(any(unix, test))]
fn ps_time(t: &str) -> Option<f64> {
    let (days, rest) = match t.split_once('-') {
        Some((d, r)) => (d.parse::<f64>().ok()?, r),
        None => (0.0, t),
    };
    let mut secs = 0.0;
    for part in rest.split(':') {
        secs = secs * 60.0 + part.parse::<f64>().ok()?;
    }
    Some(days * 86_400.0 + secs)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::ProjectConfig;

    fn ctx_in(dir: &std::path::Path) -> ToolCtx {
        ToolCtx::new(dir, ProjectConfig::default().shell_prefix())
    }

    fn is_cmd(ctx: &ToolCtx) -> bool {
        ctx.shell[0] == "cmd"
    }

    fn run(tool: &dyn Tool, args: Value, ctx: &ToolCtx) -> String {
        match tool.run(args, ctx).unwrap() {
            ToolResult::Output(s) => s,
            _ => panic!("expected output"),
        }
    }

    #[test]
    fn runs_with_exit_code_and_output() {
        let ctx = ctx_in(&std::env::temp_dir());
        let out = run_shell("echo hello", &ctx, Duration::from_secs(30)).unwrap();
        assert!(out.starts_with("exit code: 0 (took "), "{out}");
        assert!(out.contains("hello"));
        let out = run_shell("exit 3", &ctx, Duration::from_secs(30)).unwrap();
        assert!(out.starts_with("exit code: 3"), "{out}");
    }

    #[test]
    fn long_output_is_saved_in_full() {
        let dir = std::env::temp_dir().join(format!("dibber-shell-long-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let ctx = ctx_in(&dir);
        let cmd = if is_cmd(&ctx) {
            "for /L %i in (1,1,5000) do @echo line %i"
        } else {
            "for i in $(seq 1 5000); do echo line $i; done"
        };
        let out = run_shell(cmd, &ctx, Duration::from_secs(60)).unwrap();
        assert!(out.contains("bytes omitted"), "{out}");
        let rel = out.rsplit_once(" are in ").unwrap().1.split(':').next().unwrap();
        let full = std::fs::read_to_string(dir.join(rel)).unwrap();
        assert!(full.contains("line 2500") && full.contains("line 5000"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A pipeline whose children outlive the shell must not outlive the timeout.
    #[test]
    fn timeout_kills_the_whole_pipeline() {
        let ctx = ctx_in(&std::env::temp_dir());
        let cmd = if cfg!(windows) { "ping -n 30 127.0.0.1 | findstr x" } else { "sleep 30 | cat" };
        let start = Instant::now();
        let out = run_shell(cmd, &ctx, Duration::from_secs(1)).unwrap();
        assert!(out.starts_with("timed out"), "{out}");
        assert!(out.contains("doesn't end"), "{out}");
        assert!(start.elapsed() < Duration::from_secs(15), "took {:?}", start.elapsed());
    }

    /// A process left in the background (`server &`) holds the output pipes
    /// after the shell exits; that must not hang the run (a reviewer once
    /// waited forever on `node -e "...listen(8931)" &`).
    #[test]
    fn background_process_does_not_hang() {
        let ctx = ctx_in(&std::env::temp_dir());
        let cmd = if is_cmd(&ctx) { "start /b ping -n 60 127.0.0.1 & echo hi" } else { "sleep 60 & echo hi" };
        let start = Instant::now();
        let out = run_shell(cmd, &ctx, Duration::from_secs(120)).unwrap();
        assert!(start.elapsed() < Duration::from_secs(20), "took {:?}", start.elapsed());
        assert!(out.starts_with("exit code: 0") && out.contains("hi"), "{out}");
        assert!(out.contains("Dibber stopped it"), "{out}");
    }

    /// The T-008 case: a loop that never ends checks in quickly, looks busy,
    /// and stops on request. Running it again unchanged is refused until a
    /// file changes.
    #[test]
    fn busy_loop_checks_in_and_stops() {
        let ctx = ctx_in(&std::env::temp_dir());
        let cmd = if is_cmd(&ctx) { "for /L %i in (0,0,1) do @rem" } else { "while :; do :; done" };
        let start = Instant::now();
        let out = run(&RunCommand::new(&ctx.shell), json!({"command": cmd, "wait_secs": 2}), &ctx);
        assert!(start.elapsed() < Duration::from_secs(10), "took {:?}", start.elapsed());
        assert!(out.starts_with("still running after") && out.contains("(id c1)"), "{out}");
        if cfg!(windows) {
            assert!(out.contains("CPU busy"), "{out}");
        }
        assert_eq!(ctx.commands.lock().unwrap().len(), 1);

        let out = run(&RunCommand::new(&ctx.shell), json!({"command": cmd}), &ctx);
        assert!(out.contains("already running as c1"), "{out}");

        let out = run(&WaitCommand, json!({"id": "c1", "stop": true}), &ctx);
        assert!(out.starts_with("stopped after"), "{out}");
        assert!(ctx.commands.lock().unwrap().is_empty());

        let out = run(&RunCommand::new(&ctx.shell), json!({"command": cmd, "wait_secs": 1}), &ctx);
        assert!(out.contains("didn't end last time"), "{out}");
        ctx.note_edit();
        let out = run(&RunCommand::new(&ctx.shell), json!({"command": cmd, "wait_secs": 1}), &ctx);
        assert!(out.starts_with("still running"), "{out}");
        ctx.close();
        assert!(ctx.commands.lock().unwrap().is_empty());
    }

    /// A command that is waiting (a server, a prompt) looks idle; waiting on it
    /// again lets it finish.
    #[test]
    fn idle_command_checks_in_then_finishes() {
        let ctx = ctx_in(&std::env::temp_dir());
        let cmd = if is_cmd(&ctx) { "ping -n 4 127.0.0.1 >nul" } else { "sleep 3" };
        let out = run(&RunCommand::new(&ctx.shell), json!({"command": cmd, "wait_secs": 1}), &ctx);
        assert!(out.starts_with("still running"), "{out}");
        if cfg!(windows) {
            assert!(out.contains("CPU idle"), "{out}");
        }
        let out = run(&WaitCommand, json!({"id": "c1", "secs": 20}), &ctx);
        assert!(out.starts_with("exit code: 0 (took "), "{out}");
        let out = run(&WaitCommand, json!({"id": "c1"}), &ctx);
        assert!(out.contains("no command 'c1' is running"), "{out}");
    }

    /// The T-014 case: an unterminated here-document is refused, not run.
    #[test]
    fn broken_shell_syntax_is_refused() {
        let ctx = ctx_in(&std::env::temp_dir());
        if is_cmd(&ctx) {
            return;
        }
        let out = run(&RunCommand::new(&ctx.shell), json!({"command": "cat - <<'EOF'\nhello"}), &ctx);
        assert!(out.contains("not run") && out.contains("here-document"), "{out}");
        let out = run(&RunCommand::new(&ctx.shell), json!({"command": "echo 'open"}), &ctx);
        assert!(out.contains("not run"), "{out}");
        let out = run(&RunCommand::new(&ctx.shell), json!({"command": "echo fine | cat; echo EXIT=$?"}), &ctx);
        assert!(out.starts_with("exit code: 0"), "{out}");
    }

    #[test]
    fn finds_unterminated_heredocs_without_a_shell() {
        let bad = |c: &str| unterminated_heredoc(c);
        assert_eq!(bad("cat - <<'EOF'\nhello").as_deref(), Some("EOF"));
        assert_eq!(bad("cat <<EOF\nhello\nEOF\n"), None);
        assert_eq!(bad("cat <<\"END\"\nx\nEND"), None);
        assert_eq!(bad("cat <<-EOF\n\tx\n\tEOF"), None);
        assert_eq!(bad("cat <<-EOF\n\tx\n  EOF").as_deref(), Some("EOF"));
        assert_eq!(bad("cat <<A <<B\nx\nA\n").as_deref(), Some("B"));
        assert_eq!(bad("cat <<<hello"), None);
        assert_eq!(bad("echo $((1<<2))"), None);
    }

    #[test]
    fn a_machine_wide_install_is_refused_without_a_container() {
        let ctx = ctx_in(&std::env::temp_dir());
        let out = run(&RunCommand::new(&ctx.shell), json!({"command": "volta install node@24"}), &ctx);
        assert!(out.starts_with("error: not run: `volta install node@24` changes the whole computer"), "{out}");
    }

    #[test]
    fn preview_server_is_refused() {
        let start = "node server.js {port}";
        assert!(starts_preview("node server.js", start));
        assert!(starts_preview("node server.js 8123 &", start));
        assert!(starts_preview("cd x && node server.js 8000", start));
        assert!(!starts_preview("node server.test.js", start));
        assert!(!starts_preview("node --test", start));
        assert!(!starts_preview("node server.js", ""));
        assert!(starts_preview("python -m http.server 8000", "python -m http.server {port}"));
    }

    #[test]
    fn check_in_is_asked_learned_or_default() {
        let mut ctx = ToolCtx::new(std::env::temp_dir(), vec![]);
        ctx.command_check_in = Duration::from_secs(15);
        ctx.command_times = Arc::new(crate::command_times::CommandTimes::from_samples([("npm test", 2.0)]));
        assert_eq!(check_in(&json!({}), "make", &ctx), Duration::from_secs(15));
        assert_eq!(check_in(&json!({}), "npm  test", &ctx), Duration::from_secs(6));
        assert_eq!(check_in(&json!({"wait_secs": 400}), "npm test", &ctx), Duration::from_secs(400));
        assert_eq!(check_in(&json!({"timeout_secs": 90}), "make", &ctx), Duration::from_secs(90));
        assert_eq!(check_in(&json!({"wait_secs": 5000}), "make", &ctx), Duration::from_secs(600));
        assert_eq!(learned_check_in(0.1), Duration::from_secs(5));
        assert_eq!(learned_check_in(100.0), Duration::from_secs(30));
    }

    /// Commands run with the scrubbed environment: a secret in the base env
    /// never reaches them, a `[env] pass` one does, and the shell still works
    /// (PATH, SystemRoot... survive). The base is fed in, not set on the real
    /// process env, because tests run in parallel.
    #[test]
    fn commands_do_not_see_secrets() {
        use crate::envscrub::{EnvPolicy, current, scrubbed};
        let mut ctx = ctx_in(&std::env::temp_dir());
        let fake = [
            ("DIBBER_FAKE_SECRET_API_KEY".to_string(), "hunter2".to_string()),
            ("DIBBER_FAKE_PASSED_TOKEN".to_string(), "ok".to_string()),
            ("DIBBER_FAKE_PLAIN".to_string(), "plain".to_string()),
        ];
        let policy = EnvPolicy::new(&Default::default(), &["DIBBER_FAKE_PASSED_TOKEN".to_string()]);
        ctx.base_env = Arc::new(scrubbed(current().chain(fake), &policy));
        let probe = |ctx: &ToolCtx, name: &str| {
            let cmd = if is_cmd(ctx) {
                format!("if defined {name} (echo PRESENT) else (echo ABSENT)")
            } else {
                format!("if [ -n \"${name}\" ]; then echo PRESENT; else echo ABSENT; fi")
            };
            run_shell(&cmd, ctx, Duration::from_secs(30)).unwrap()
        };
        let out = probe(&ctx, "DIBBER_FAKE_SECRET_API_KEY");
        assert!(out.starts_with("exit code: 0") && out.contains("ABSENT"), "{out}");
        let out = probe(&ctx, "DIBBER_FAKE_PASSED_TOKEN");
        assert!(out.starts_with("exit code: 0") && out.contains("PRESENT"), "{out}");
        // DIBBER_* is dropped by name even without the secret-looking suffix.
        assert!(probe(&ctx, "DIBBER_FAKE_PLAIN").contains("ABSENT"));
        // Dibber's own additions (service exposes) come after scrubbing.
        ctx.env = vec![("DIBBER_FAKE_API_KEY".to_string(), "exposed".to_string())];
        assert!(probe(&ctx, "DIBBER_FAKE_API_KEY").contains("PRESENT"));
    }

    /// Start `script` through the shell, let the shell itself finish, then
    /// stop everything it left behind.
    fn leave_behind(script: &str, dir: &std::path::Path) -> Stopped {
        let ctx = ctx_in(dir);
        let mut cmd = crate::proc::command(&ctx.shell[0]);
        cmd.args(&ctx.shell[1..]).arg(script).current_dir(dir).stdout(Stdio::null()).stderr(Stdio::null());
        let mut proc = Contained::spawn(&mut cmd).unwrap();
        let _ = proc.child.wait();
        proc.track();
        proc.kill_all()
    }

    fn temp_dir(name: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!("dibber-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    /// A background child outlives its shell; kill_all names it and stops it.
    #[test]
    fn kill_all_stops_and_names_a_background_child() {
        let dir = temp_dir("bg");
        let script = if is_cmd(&ctx_in(&dir)) { "start /b ping -n 60 127.0.0.1" } else { "sleep 60 & sleep 1" };
        let stopped = leave_behind(script, &dir);
        let name = if is_cmd(&ctx_in(&dir)) { "ping" } else { "sleep" };
        assert!(stopped.background.iter().any(|n| n.contains(name)), "{stopped:?}");
        assert!(stopped.survivors.is_empty(), "{stopped:?}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The case that broke a real run: the Microsoft Store `python3` (an app
    /// execution alias) is created outside the job, so terminating the job
    /// alone left it running. Skipped where that alias isn't a real install
    /// (no Store Python, or only the "get it from the Store" stub).
    #[cfg(windows)]
    #[test]
    fn store_app_alias_does_not_escape() {
        let Ok(apps) = std::env::var("LOCALAPPDATA") else { return };
        let alias = std::path::Path::new(&apps).join(r"Microsoft\WindowsApps\python3.exe");
        if !alias.exists() || is_cmd(&ctx_in(&std::env::temp_dir())) {
            return;
        }
        let dir = temp_dir("store-alias");
        let script = format!(
            "'{}' -c \"import os,time; open('pid.txt','w').write(str(os.getpid())); time.sleep(60)\" & sleep 3",
            alias.display().to_string().replace('\\', "/")
        );
        let stopped = leave_behind(&script, &dir);
        let Ok(pid) = std::fs::read_to_string(dir.join("pid.txt")) else { return };
        let listed = crate::proc::command("tasklist").args(["/FI", &format!("PID eq {pid}"), "/NH"]).output().unwrap();
        let listed = String::from_utf8_lossy(&listed.stdout);
        assert!(!listed.contains(&format!(" {pid} ")), "still running: {listed}\n{stopped:?}");
        assert!(stopped.background.iter().any(|n| n.starts_with("python")), "{stopped:?}");
        assert!(stopped.survivors.is_empty(), "{stopped:?}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn ps_time_formats() {
        assert_eq!(ps_time("00:01"), Some(1.0));
        assert_eq!(ps_time("01:02:03"), Some(3723.0));
        assert_eq!(ps_time("1-00:00:01"), Some(86_401.0));
        assert_eq!(ps_time("0:01.50"), Some(1.5));
    }
}
