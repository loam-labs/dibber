//! A headless browser for agents: open a page, do a few steps, report what a
//! user would see.
//!
//! Drives the Chrome / Edge / Chromium already installed, over the DevTools
//! protocol (`headless_chrome`, synchronous: no async runtime). Two pieces:
//!
//! - `Preview`: the project's dev server (`[preview] start` in project.toml),
//!   started on a free port in a given checkout and stopped on drop.
//! - `Session`: one browser + one tab. `check` navigates, runs `Step`s, and
//!   returns a `PageReport`: status, title, console errors, failed requests,
//!   clickable controls, visible text and optionally a PNG. The report is
//!   plain text so models without vision can check their work too.
//!
//! Console errors and failed requests are collected by a small script injected
//! into every page (see `INSTRUMENT`), so everything here is plain JS
//! evaluation plus a handful of DevTools calls.

use std::cell::Cell;
use std::collections::VecDeque;
use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, PoisonError, mpsc};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use base64::Engine;
use headless_chrome::browser::tab::point::Point;
use headless_chrome::protocol::cdp::types::Event;
use headless_chrome::protocol::cdp::{Emulation, Input, Page, Runtime};
use headless_chrome::{Browser, LaunchOptions, Tab};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::config::Preview as PreviewConfig;
use crate::files_server::FilesServer;
use crate::tools::shell::Contained;
use crate::tools::truncate;

/// One thing to do on a page. The model writes these as JSON objects, e.g.
/// `{"action":"click","text":"Save"}`.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
#[serde(tag = "action", rename_all = "snake_case")]
pub enum Step {
    /// Click an element, found by CSS `selector` or by its visible `text`, or
    /// a point. A canvas (a game, a map, a chart) has no elements to find.
    Click {
        #[serde(default)]
        selector: Option<String>,
        #[serde(default)]
        text: Option<String>,
        #[serde(default)]
        x: Option<f64>,
        #[serde(default)]
        y: Option<f64>,
    },
    /// Move the mouse to a point without clicking.
    Hover { x: f64, y: f64 },
    /// Press the mouse at a point, move it to another and let go.
    Drag { x: f64, y: f64, to_x: f64, to_y: f64 },
    /// Run JavaScript in the page and report what it returns.
    Js { script: String },
    /// Click into a field and type.
    Type { selector: String, text: String },
    /// Press a key, e.g. "Enter", "Tab", "Escape".
    Press { key: String },
    /// Choose an option in a `<select>` by value or label.
    Select { selector: String, value: String },
    /// Wait until an element (or text) appears. Up to 10 s.
    WaitFor {
        #[serde(default)]
        selector: Option<String>,
        #[serde(default)]
        text: Option<String>,
    },
    /// Wait a fixed time (animations, debounces). At most 10 s.
    WaitMs { ms: u64 },
    /// Scroll an element into view.
    ScrollTo { selector: String },
    /// How to answer the next dialog the page opens (`confirm`, `prompt`...).
    /// Comes before the step that opens it; without one the answer is OK.
    Dialog {
        accept: bool,
        #[serde(default)]
        text: Option<String>,
    },
}

/// Whether and how `check` takes a screenshot.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Capture {
    None,
    /// What fits in the viewport.
    Viewport,
    /// The whole page, top to bottom (capped at `MAX_PAGE_HEIGHT`).
    FullPage,
}

/// Full-page screenshots stop here; taller pages are cut off.
const MAX_PAGE_HEIGHT: u32 = 8000;

/// Named viewports for `check_page`, so models don't have to know device sizes.
/// (name, width, height, mobile)
pub const VIEWPORTS: &[(&str, u32, u32, bool)] =
    &[("desktop", 1280, 800, false), ("tablet", 820, 1180, true), ("mobile", 390, 844, true)];

/// What a page looks like to a user, plus a screenshot if asked for.
#[derive(Debug, Default)]
pub struct PageReport {
    pub url: String,
    /// The viewport the page was looked at in, `[width, height]`.
    pub viewport: [u32; 2],
    /// Full page height in CSS pixels.
    pub page_height: u32,
    /// Page width when it is wider than the viewport (sideways scrolling).
    pub overflow_width: Option<u32>,
    /// Elements that don't fit: clipped content, off screen, or sticking out
    /// of their container. Catches a broken layout the page width hides. Also
    /// text the window's edge cuts, and text too faint to read.
    pub layout: Vec<String>,
    pub status: Option<u64>,
    pub title: String,
    pub console: Vec<String>,
    /// console.log/info/debug output, last few lines.
    pub logs: Vec<String>,
    pub failed_requests: Vec<String>,
    pub controls: Vec<String>,
    pub text: String,
    /// What the `js` steps returned.
    pub answers: Vec<String>,
    /// The dialogs the page opened, and how they were answered.
    pub dialogs: Vec<String>,
    /// Steps that couldn't be done (the rest still ran).
    pub step_errors: Vec<String>,
    pub png: Option<Vec<u8>>,
}

impl PageReport {
    /// Compact text for the model.
    pub fn to_text(&self) -> String {
        let status = self.status.filter(|s| *s > 0).map(|s| format!(" (HTTP {s})")).unwrap_or_default();
        let list = |items: &[String]| {
            if items.is_empty() { " none".to_string() } else { items.iter().map(|i| format!("\n- {i}")).collect() }
        };
        let mut out = format!("url: {}{status}\ntitle: {}\n", self.url, self.title);
        let [w, h] = self.viewport;
        if w > 0 {
            out.push_str(&format!("viewport: {w}x{h}, page height {}px\n", self.page_height));
        }
        if let Some(ow) = self.overflow_width {
            out.push_str(&format!(
                "horizontal overflow: the page is {ow}px wide in a {w}px viewport (users must scroll sideways)\n"
            ));
        }
        if !self.layout.is_empty() {
            out.push_str(&format!("layout problems, likely visible to users:{}\n", list(&self.layout)));
        }
        if !self.step_errors.is_empty() {
            out.push_str(&format!("step problems:{}\n", list(&self.step_errors)));
        }
        if !self.answers.is_empty() {
            out.push_str(&format!("js returned:{}\n", list(&self.answers)));
        }
        if !self.dialogs.is_empty() {
            out.push_str(&format!("dialogs the page opened:{}\n", list(&self.dialogs)));
        }
        out.push_str(&format!("console errors/warnings:{}\n", list(&self.console)));
        if !self.logs.is_empty() {
            out.push_str(&format!("console.log (last {}):{}\n", self.logs.len(), list(&self.logs)));
        }
        out.push_str(&format!("failed requests:{}\n", list(&self.failed_requests)));
        out.push_str(&format!(
            "controls (use in steps as {{\"action\":\"click\",\"selector\":...}} or {{\"action\":\"click\",\"text\":...}}):{}\n",
            list(&self.controls)
        ));
        out.push_str(&format!("visible text:\n{}", if self.text.trim().is_empty() { "(none)" } else { &self.text }));
        out
    }
}

/// Find a Chromium-based browser: the configured path, `$CHROME`, then the
/// usual install locations (on Windows, Edge is always there).
pub fn find_browser(configured: &str) -> Result<PathBuf> {
    if !configured.trim().is_empty() {
        let p = PathBuf::from(configured.trim());
        if p.exists() {
            return Ok(p);
        }
        bail!("[preview] browser = {configured:?} doesn't exist");
    }
    headless_chrome::browser::default_executable().map_err(|_| {
        anyhow::anyhow!(
            "no Chrome, Edge or Chromium found. Install one, or set [preview] browser in .dibber/project.toml"
        )
    })
}

// ---------------------------------------------------------------------------
// The project's dev server
// ---------------------------------------------------------------------------

/// A running dev server. Stopped (with its child processes) on drop.
pub struct Preview {
    child: Option<Contained>,
    pub url: String,
    log: PathBuf,
    /// Started in a toolchain container: stopping also kills it in there.
    inside: Option<(std::sync::Arc<crate::toolchain::Toolchain>, String)>,
    /// The configured URL, when the server answered somewhere else (it
    /// printed its own address, e.g. it ignored `{port}`).
    pub moved_from: Option<String>,
}

/// `url`, then the same with `localhost` spelled `127.0.0.1` and `[::1]`
/// (a server may listen on only one of IPv4 and IPv6).
fn loopback_variants(url: &str) -> Vec<String> {
    let mut out = vec![url.to_string()];
    if url.contains("://localhost") {
        out.push(url.replacen("://localhost", "://127.0.0.1", 1));
        out.push(url.replacen("://localhost", "://[::1]", 1));
    }
    out
}

/// Local addresses a dev server printed in its output ("Local:
/// http://localhost:5173/"), newest last, color codes removed. `0.0.0.0`
/// (all interfaces) is read as `localhost`.
fn announced_urls(log: &str) -> Vec<String> {
    static ANSI: std::sync::OnceLock<regex::Regex> = std::sync::OnceLock::new();
    static LOCAL: std::sync::OnceLock<regex::Regex> = std::sync::OnceLock::new();
    let ansi = ANSI.get_or_init(|| regex::Regex::new(r"\x1b\[[0-9;?]*[A-Za-z]").unwrap());
    let local = LOCAL.get_or_init(|| {
        regex::Regex::new(r"https?://(?:localhost|127\.0\.0\.1|\[::1\]|0\.0\.0\.0):\d{2,5}(?:/[^\s'\x22<>]*)?").unwrap()
    });
    let clean = ansi.replace_all(log, "");
    let mut out: Vec<String> = vec![];
    for m in local.find_iter(&clean) {
        let mut u = m.as_str().trim_end_matches(['.', ',', ')']).replacen("://0.0.0.0", "://localhost", 1);
        if !u[u.find("://").map_or(0, |i| i + 3)..].contains('/') {
            u.push('/');
        }
        out.retain(|x| x != &u);
        out.push(u);
    }
    out
}

impl Preview {
    /// The app to look at in `root`: start `[preview] start` there on a free
    /// port (after `setup`), or use `url` as-is when there's no start command.
    /// `None` when nothing is configured. The commands run with `base_env`
    /// (the scrubbed environment, see `envscrub.rs`) plus `env` (services).
    /// With `toolchain`, both commands run in the ticket's container, on one
    /// of its published ports, with `HOST=0.0.0.0` so the server answers
    /// from outside the container. Without one `HOST` is `127.0.0.1`: only
    /// this computer can open the app.
    pub fn start(
        cfg: &PreviewConfig,
        root: &Path,
        shell: &[String],
        base_env: &[(String, String)],
        env: &[(String, String)],
        toolchain: Option<&std::sync::Arc<crate::toolchain::Toolchain>>,
        cancel: &AtomicBool,
    ) -> Result<Option<Self>> {
        if cfg.start.trim().is_empty() {
            if !cfg.configured() {
                return Ok(None);
            }
            return Ok(Some(Self {
                child: None,
                url: cfg.url.clone(),
                log: PathBuf::new(),
                inside: None,
                moved_from: None,
            }));
        }
        let port = match toolchain {
            Some(tc) => tc.port().context("the dev container has no published port for the app")?,
            None => free_port()?,
        };
        let fill = |s: &str| s.replace("{port}", &port.to_string());
        let (prog, prefix) = shell.split_first().context("no shell configured")?;
        // One command line, on this machine or in the container.
        let command = |line: &str, extra: &[(&str, String)]| -> (Command, Option<String>) {
            match toolchain {
                Some(tc) => {
                    let mut all = env.to_vec();
                    all.extend(extra.iter().map(|(k, v)| (k.to_string(), v.clone())));
                    let id = crate::toolchain::exec_id();
                    (tc.command(&id, line, &all), Some(id))
                }
                None => {
                    let mut cmd = crate::proc::command(prog);
                    cmd.args(prefix)
                        .arg(line)
                        .current_dir(root)
                        .env_clear()
                        .envs(base_env.iter().map(|(k, v)| (k, v)))
                        .envs(env.iter().map(|(k, v)| (k, v)))
                        .envs(extra.iter().map(|(k, v)| (k, v)));
                    (cmd, None)
                }
            }
        };
        let host = if toolchain.is_some() { "0.0.0.0" } else { "127.0.0.1" };
        let extra = [("PORT", port.to_string()), ("HOST", host.to_string())];

        if let Some(tc) = toolchain {
            tc.before().context("copying the worktree into the container")?;
        }
        if !cfg.setup.trim().is_empty() {
            let out = command(&fill(&cfg.setup), &extra)
                .0
                .stdin(Stdio::null())
                .output()
                .with_context(|| format!("running [preview] setup `{}`", cfg.setup))?;
            if let Some(tc) = toolchain {
                tc.after().context("copying the setup's file changes back to the worktree")?;
            }
            if !out.status.success() {
                bail!(
                    "[preview] setup `{}` failed:\n{}",
                    cfg.setup,
                    truncate(&String::from_utf8_lossy(&out.stderr), 3000)
                );
            }
        }

        let log = std::env::temp_dir().join(format!("dibber-preview-{port}.log"));
        let log_file = std::fs::File::create(&log)?;
        let (mut cmd, exec) = command(&fill(&cfg.start), &extra);
        cmd.stdin(Stdio::null()).stdout(log_file.try_clone()?).stderr(log_file);
        // Contained, so drop can stop the whole tree.
        let child = Contained::spawn(&mut cmd).with_context(|| format!("starting [preview] `{}`", cfg.start))?;
        let inside = toolchain.cloned().zip(exec);
        let mut preview = Self { child: Some(child), url: fill(&cfg.url), log, inside, moved_from: None };
        preview.wait_ready(Duration::from_secs(cfg.ready_timeout_secs.max(1)), cancel)?;
        Ok(Some(preview))
    }

    /// Poll until the server answers anything (even a 404). Besides the
    /// configured URL it tries the other loopback spellings of `localhost`
    /// and, on this machine, the address the server itself printed: a dev
    /// server that ignores `{port}` still works. Then `url` is the one that
    /// answered and `moved_from` the configured one.
    fn wait_ready(&mut self, timeout: Duration, cancel: &AtomicBool) -> Result<()> {
        let http = ureq::AgentBuilder::new().timeout(Duration::from_secs(2)).build();
        let start = Instant::now();
        let configured = self.url.clone();
        loop {
            let mut tries = loopback_variants(&configured);
            // A port printed inside a container isn't reachable from here.
            if self.inside.is_none() {
                let log = std::fs::read_to_string(&self.log).unwrap_or_default();
                for u in announced_urls(&log) {
                    if !tries.contains(&u) {
                        tries.push(u);
                    }
                }
            }
            for url in tries {
                if let Ok(_) | Err(ureq::Error::Status(..)) = http.get(&url).call() {
                    if url != configured {
                        self.moved_from = Some(configured);
                    }
                    self.url = url;
                    return Ok(());
                }
            }
            if let Some(proc) = &mut self.child
                && let Ok(Some(status)) = proc.child.try_wait()
            {
                bail!("the preview server exited ({status}) before answering:\n{}", self.log_tail());
            }
            if cancel.load(Ordering::Relaxed) {
                bail!("cancelled");
            }
            if start.elapsed() > timeout {
                bail!(
                    "the preview server didn't answer at {} within {}s:\n{}",
                    self.url,
                    timeout.as_secs(),
                    self.log_tail()
                );
            }
            std::thread::sleep(Duration::from_millis(300));
        }
    }

    fn log_tail(&self) -> String {
        let text = std::fs::read_to_string(&self.log).unwrap_or_default();
        let tail: Vec<&str> = text.lines().rev().take(30).collect();
        tail.into_iter().rev().collect::<Vec<_>>().join("\n")
    }
}

impl Drop for Preview {
    fn drop(&mut self) {
        let Some(mut proc) = self.child.take() else { return };
        // Dev servers spawn children (node, vite...): stop the whole tree.
        if let Some((tc, exec)) = &self.inside {
            tc.stop(exec);
        }
        proc.kill_all();
        let _ = std::fs::remove_file(&self.log);
    }
}

/// Escape one path segment for a URL.
fn url_escape(segment: &str) -> String {
    segment
        .bytes()
        .map(|b| match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'.' | b'_' | b'~' => (b as char).to_string(),
            _ => format!("%{b:02X}"),
        })
        .collect()
}

fn free_port() -> Result<u16> {
    Ok(TcpListener::bind("127.0.0.1:0")?.local_addr()?.port())
}

// ---------------------------------------------------------------------------
// Browser session
// ---------------------------------------------------------------------------

/// One headless browser + tab, plus the app it looks at. Dropping it closes
/// the browser and stops the server.
pub struct Session {
    // Field order = drop order: tab, then browser, then the server.
    tab: Arc<Tab>,
    _browser: Browser,
    preview: Option<Preview>,
    /// Project files resolve against this.
    root: PathBuf,
    /// Serves `root` over http when there is no app (`file://` pages break
    /// ES modules and `fetch`). `None` if it couldn't start: then `file://`.
    files: Option<FilesServer>,
    viewport: Cell<[u32; 2]>,
    /// How long the page may leave a call unanswered (`FROZEN_AFTER`).
    patience: Duration,
    dialogs: Arc<Dialogs>,
    /// The browser had to be closed: this session can't be used any more.
    gone: Arc<AtomicBool>,
}

/// Answers the dialogs a page opens (`alert`, `confirm`, `prompt`, "leave this
/// page?"). While one is open the page answers nothing, so an unanswered one
/// stops everything that needs the browser.
#[derive(Default)]
struct Dialogs {
    /// What the steps asked for, next first: OK or Cancel, and a prompt's text.
    planned: Mutex<VecDeque<(bool, Option<String>)>>,
    seen: Mutex<Vec<String>>,
}

/// A page that keeps asking until it hears "no" gets one after this many.
const MAX_DIALOGS: usize = 20;

impl Dialogs {
    /// Answer every dialog of `tab` from now on.
    fn watch(tab: &Arc<Tab>) -> Result<Arc<Self>> {
        let (dialogs, page) = (Arc::new(Self::default()), Arc::downgrade(tab));
        let on_event = dialogs.clone();
        tab.add_event_listener(Arc::new(move |event: &Event| {
            if let (Event::PageJavascriptDialogOpening(opened), Some(tab)) = (event, page.upgrade()) {
                let (accept, text) = on_event.answer(&opened.params);
                let _ = tab.call_method(Page::HandleJavaScriptDialog { accept, prompt_text: text });
            }
        }))?;
        Ok(dialogs)
    }

    /// The answer to one dialog, noted for the report.
    fn answer(&self, dialog: &Page::events::JavascriptDialogOpeningEventParams) -> (bool, Option<String>) {
        let mut seen = self.seen.lock().unwrap_or_else(PoisonError::into_inner);
        let planned = self.planned.lock().unwrap_or_else(PoisonError::into_inner).pop_front();
        let (accept, text) = planned.unwrap_or((seen.len() < MAX_DIALOGS, None));
        // A prompt left alone gives back what it suggested.
        let text = text.or_else(|| dialog.default_prompt.clone()).filter(|_| accept);
        let kind = match dialog.Type {
            Page::DialogType::Alert => "alert",
            Page::DialogType::Confirm => "confirm",
            Page::DialogType::Prompt => "prompt",
            Page::DialogType::Beforeunload => "leave this page?",
        };
        if seen.len() <= MAX_DIALOGS {
            let typed = text.as_ref().filter(|t| !t.is_empty()).map(|t| format!(" with {t:?}")).unwrap_or_default();
            let button = if accept { "OK" } else { "Cancel" };
            seen.push(format!("{kind} {:?}, answered {button}{typed}", truncate(&dialog.message, 300)));
        }
        (accept, text)
    }

    fn plan(&self, accept: bool, text: Option<String>) {
        self.planned.lock().unwrap_or_else(PoisonError::into_inner).push_back((accept, text));
    }

    /// The dialogs since the last call, and how many planned answers went unused.
    fn take(&self) -> (Vec<String>, usize) {
        let seen = std::mem::take(&mut *self.seen.lock().unwrap_or_else(PoisonError::into_inner));
        let unused = std::mem::take(&mut *self.planned.lock().unwrap_or_else(PoisonError::into_inner)).len();
        (seen, unused)
    }
}

/// A page that doesn't answer for this long is stuck in a script. No step
/// waits longer than 10 s on purpose, and `js` gives up on a promise after 20.
const FROZEN_AFTER: Duration = Duration::from_secs(30);
const FROZEN: &str = "the page froze: a script ran without ever ending, so Dibber stopped it. Look for a loop that \
                      never ends, in the app or in the script you ran. Open the page again before you go on";

/// Close the browser after this many silent waits in a row. Not sooner: an app
/// that builds its first page on demand can be slow to answer.
const GIVE_UP_AFTER: u32 = 3;

/// Stops a script that never ends, and closes the browser if the page stays
/// stuck after that. Without it the call waits an hour, with everything that
/// needs the browser behind it. Ends when dropped.
struct Watch {
    alive: mpsc::Sender<()>,
    froze: Arc<AtomicBool>,
}

impl Watch {
    fn new(session: &Session) -> Self {
        let (alive, news) = mpsc::channel();
        let (tab, froze) = (session.tab.clone(), Arc::new(AtomicBool::new(false)));
        let (pid, patience, gone) = (session._browser.get_process_id(), session.patience, session.gone.clone());
        let flag = froze.clone();
        std::thread::spawn(move || {
            let mut silent = 0;
            loop {
                match news.recv_timeout(patience) {
                    Ok(()) => silent = 0,
                    Err(mpsc::RecvTimeoutError::Timeout) => {
                        silent += 1;
                        flag.store(true, Ordering::Relaxed);
                        if silent == 1 {
                            // Its own thread: a stuck page may not answer this either.
                            let tab = tab.clone();
                            std::thread::spawn(move || tab.call_method(Runtime::TerminateExecution(None)).is_ok());
                        } else if silent == GIVE_UP_AFTER
                            && !gone.swap(true, Ordering::Relaxed)
                            && let Some(pid) = pid
                        {
                            stop_process(pid); // every call still waiting for it fails now
                        }
                    }
                    Err(mpsc::RecvTimeoutError::Disconnected) => break,
                }
            }
        });
        Self { alive, froze }
    }

    /// The page got this far. An error if it was frozen since the last call.
    fn check(&self) -> Result<()> {
        let _ = self.alive.send(());
        if self.froze.swap(false, Ordering::Relaxed) { bail!(FROZEN) } else { Ok(()) }
    }
}

/// Stop the browser with this process id, and its helpers on Windows.
fn stop_process(pid: u32) {
    let pid = pid.to_string();
    let mut cmd = crate::proc::command(if cfg!(windows) { "taskkill" } else { "kill" });
    if cfg!(windows) {
        cmd.args(["/PID", &pid, "/T", "/F"])
    } else {
        cmd.args(["-KILL", &pid])
    };
    let _ = cmd.stdout(Stdio::null()).stderr(Stdio::null()).status();
}

/// Injected into every page before its own scripts: records console errors,
/// uncaught exceptions and failed loads/fetches in `window.__dibber`.
const INSTRUMENT: &str = r#"
(() => {
  if (window.__dibber) return;
  const d = window.__dibber = { console: [], logs: [], failed: [] };
  const fmt = a => a.map(x => { try { return typeof x === 'string' ? x : (x instanceof Error ? x.message : JSON.stringify(x)); } catch { return String(x); } }).join(' ').slice(0, 500);
  for (const level of ['error', 'warn']) {
    const orig = console[level];
    console[level] = function (...a) { d.console.push(level + ': ' + fmt(a)); return orig.apply(this, a); };
  }
  for (const level of ['log', 'info', 'debug']) {
    const orig = console[level];
    console[level] = function (...a) { d.logs.push(fmt(a)); if (d.logs.length > 200) d.logs.shift(); return orig.apply(this, a); };
  }
  window.addEventListener('error', e => {
    const t = e.target;
    if (t && t !== window && (t.src || t.href)) d.failed.push('failed to load ' + (t.src || t.href));
    else d.console.push('uncaught: ' + (e.message || 'error'));
  }, true);
  window.addEventListener('unhandledrejection', e => d.console.push('unhandled rejection: ' + fmt([e.reason])));
  const f = window.fetch;
  if (f) window.fetch = function (...a) {
    const url = String(a[0] && a[0].url || a[0]);
    return f.apply(this, a).then(r => { if (r.status >= 400) d.failed.push(r.status + ' ' + url); return r; },
                                 err => { d.failed.push('failed ' + url + ': ' + err); throw err; });
  };
})();
"#;

/// Gathers the report (everything except the screenshot) as JSON.
const REPORT: &str = r#"
(() => {
  const d = window.__dibber || { console: [], logs: [], failed: [] };
  const nav = performance.getEntriesByType('navigation')[0];
  const failed = d.failed.concat(performance.getEntriesByType('resource')
    .filter(r => r.responseStatus >= 400).map(r => r.responseStatus + ' ' + r.name));
  const visible = el => { const r = el.getBoundingClientRect(); const s = getComputedStyle(el);
    return r.width > 0 && r.height > 0 && s.visibility !== 'hidden' && s.display !== 'none'; };
  const label = el => (el.innerText || el.value || el.getAttribute('aria-label') || el.placeholder || el.title || el.name || '').trim().replace(/\s+/g, ' ').slice(0, 60);
  const sel = el => {
    if (el.id) return '#' + CSS.escape(el.id);
    for (const a of ['data-testid', 'name', 'aria-label']) {
      const v = el.getAttribute(a); if (v) return el.tagName.toLowerCase() + '[' + a + '="' + v.replace(/"/g, '\\"') + '"]';
    }
    return null;
  };
  const controls = [...document.querySelectorAll('a[href],button,input,select,textarea,[role=button],[role=link],[role=tab]')]
    .filter(visible).slice(0, 40).map(el => {
      const tag = el.tagName.toLowerCase() + (el.type && el.tagName !== 'BUTTON' ? '[' + el.type + ']' : '');
      const s = sel(el);
      return tag + ' "' + label(el) + '"' + (s ? ' -> ' + s : '');
    });
  const de = document.documentElement;
  // Layout: the first few elements that don't fit, outermost only.
  const vw = de.clientWidth;
  const name = el => el.tagName.toLowerCase() + (el.id ? '#' + el.id : el.classList[0] ? '.' + el.classList[0] : '');
  const scrolls = el => /auto|scroll/.test(getComputedStyle(el).overflowX);
  const inScroller = el => { for (let a = el.parentElement; a && a !== de; a = a.parentElement) if (scrolls(a)) return true; return false; };
  const layout = [], flagged = [];
  for (const el of document.body ? [...document.body.querySelectorAll('*')].slice(0, 3000) : []) {
    if (layout.length >= 8) break;
    if (flagged.some(a => a.contains(el)) || !visible(el)) continue;
    const s = getComputedStyle(el), r = el.getBoundingClientRect();
    if (/fixed|absolute/.test(s.position) || r.width <= 2 || r.height <= 2) continue;
    let why = null;
    if (/hidden|clip/.test(s.overflowX) && s.textOverflow !== 'ellipsis' && el.scrollWidth > el.clientWidth + 2) {
      why = name(el) + ' cuts off its content: ' + el.scrollWidth + 'px of content in ' + el.clientWidth + 'px';
    } else if ((r.right > vw + 2 || r.left < -2) && !inScroller(el)) {
      why = name(el) + ' is off screen: x ' + Math.round(r.left) + ' to ' + Math.round(r.right) + ' in a ' + vw + 'px viewport';
    } else {
      const p = el.parentElement;
      if (p && p !== document.body && !scrolls(p)) {
        const pr = p.getBoundingClientRect();
        // A 1px box is text for screen readers only.
        if (pr.width > 2 && r.right > pr.right + 4) why = name(el) + ' sticks out of ' + name(p) + ' by ' + Math.round(r.right - pr.right) + 'px';
      }
    }
    if (why) { layout.push(why); flagged.push(el); }
  }
  // Text the window's edge cuts and no scrolling brings back: in something
  // fixed to the window, or on a page that doesn't scroll.
  const vh = window.innerHeight;
  const written = [...document.querySelectorAll('body *')].slice(0, 3000).filter(el =>
    visible(el) && [...el.childNodes].some(n => n.nodeType === 3 && n.data.trim()));
  const still = [de, document.body].some(el => el && /hidden|clip/.test(getComputedStyle(el).overflowY));
  const scrollsDown = el => /auto|scroll/.test(getComputedStyle(el).overflowY);
  const stuck = el => { for (let a = el; a && a !== document.body; a = a.parentElement) {
    if (a !== el && scrollsDown(a)) return false;
    if (getComputedStyle(a).position === 'fixed') return true; } return still; };
  let cut = 0;
  for (const el of written) {
    if (cut >= 3) break;
    if (flagged.some(a => a.contains(el))) continue;
    const r = el.getBoundingClientRect();
    const edge = r.top < vh - 2 && r.bottom > vh + 2 ? 'bottom' : r.top < -2 && r.bottom > 2 ? 'top'
      : r.left < vw - 2 && r.right > vw + 2 ? 'right' : r.left < -2 && r.right > 2 ? 'left' : null;
    if (edge && stuck(el)) { layout.push('"' + label(el) + '" is cut off by the ' + edge + ' edge of the window'); cut++; }
  }
  // Text too faint to read (WCAG 2 AA), where the colours can be worked out:
  // not over a picture or a gradient.
  const paint = document.createElement('canvas').getContext('2d', { willReadFrequently: true });
  const rgba = colour => { paint.clearRect(0, 0, 1, 1); paint.fillStyle = colour; paint.fillRect(0, 0, 1, 1);
    const d = paint.getImageData(0, 0, 1, 1).data; return [d[0], d[1], d[2], d[3] / 255]; };
  const over = (top, under) => top.slice(0, 3).map((v, i) => v * top[3] + under[i] * (1 - top[3]));
  const light = c => { const [r, g, b] = c.map(v => { v /= 255; return v <= 0.04045 ? v / 12.92 : ((v + 0.055) / 1.055) ** 2.4; });
    return 0.2126 * r + 0.7152 * g + 0.0722 * b; };
  const behind = el => {
    const r = el.getBoundingClientRect(), stack = document.elementsFromPoint(r.left + r.width / 2, r.top + r.height / 2);
    const at = stack.indexOf(el);
    if (at < 0 || stack.slice(0, at).some(a => !el.contains(a))) return null; // off screen or covered
    const layers = [];
    for (const a of stack.slice(at)) {
      const s = getComputedStyle(a);
      if (/^(img|video|canvas|svg|iframe|picture)$/i.test(a.tagName) || s.backgroundImage !== 'none') return null;
      if (['::before', '::after'].some(p => { const q = getComputedStyle(a, p);
        return q.content !== 'none' && (q.backgroundImage !== 'none' || rgba(q.backgroundColor)[3] > 0); })) return null;
      const c = rgba(s.backgroundColor);
      if (c[3] > 0) layers.push(c);
      if (c[3] >= 1) break;
    }
    return layers.reverse().reduce((under, top) => over(top, under), [255, 255, 255]);
  };
  const faint = new Set();
  for (const el of written) {
    if (faint.size >= 3) break;
    const s = getComputedStyle(el);
    if (el.closest(':disabled,[aria-disabled=true],[inert]') || s.textShadow !== 'none' || /text/.test(s.webkitBackgroundClip)) continue;
    let clear = false;
    for (let a = el; a; a = a.parentElement) if (getComputedStyle(a).opacity < 1) clear = true;
    if (clear) continue; // fading in or out
    const under = behind(el);
    if (!under) continue;
    const a = light(over(rgba(s.webkitTextFillColor || s.color), under)), b = light(under);
    const ratio = (Math.max(a, b) + 0.05) / (Math.min(a, b) + 0.05);
    const px = parseFloat(s.fontSize), needs = px >= 24 || (px >= 18.66 && s.fontWeight >= 700) ? 3 : 4.5;
    const key = s.color + under;
    if (ratio < needs && !faint.has(key)) {
      faint.add(key);
      layout.push('"' + label(el) + '" is hard to read: its contrast is ' + (Math.floor(ratio * 10) / 10).toFixed(1) + ' to 1, and text this size needs ' + needs + ' to 1');
    }
  }
  return JSON.stringify({
    url: location.href, title: document.title, status: nav ? (nav.responseStatus || null) : null,
    scroll_width: de.scrollWidth, client_width: de.clientWidth, page_height: de.scrollHeight,
    layout, console: d.console.slice(-20), logs: (d.logs || []).slice(-30), failed: [...new Set(failed)].slice(-20), controls,
    text: document.body ? document.body.innerText : ''
  });
})()
"#;

impl Session {
    /// Does it show the project's app, and not only its files?
    pub fn has_app(&self) -> bool {
        self.preview.is_some()
    }

    /// Launch a browser looking at `preview` (if any) with project files under `root`.
    pub fn launch(cfg: &PreviewConfig, preview: Option<Preview>, root: &Path) -> Result<Self> {
        let path = find_browser(&cfg.browser)?;
        let [w, h] = cfg.viewport;
        let options = LaunchOptions::default_builder()
            .path(Some(path.clone()))
            .headless(true)
            .window_size(Some((w, h)))
            // Agents think between calls; don't let the connection idle out.
            .idle_browser_timeout(Duration::from_secs(3600))
            .build()
            .map_err(|e| anyhow::anyhow!("browser options: {e}"))?;
        let browser = Browser::new(options).with_context(|| format!("starting {}", path.display()))?;
        let tab = browser.new_tab().context("opening a browser tab")?;
        tab.set_default_timeout(Duration::from_secs(30));
        tab.call_method(Page::Enable { enable_file_chooser_opened_event: None })?;
        tab.call_method(Page::AddScriptToEvaluateOnNewDocument {
            source: INSTRUMENT.to_string(),
            world_name: None,
            include_command_line_api: None,
            run_immediately: None,
        })?;
        let dialogs = Dialogs::watch(&tab)?;
        let files = if preview.is_none() { FilesServer::start(root).ok() } else { None };
        let s = Self {
            tab,
            _browser: browser,
            preview,
            root: root.to_path_buf(),
            files,
            viewport: Cell::new([w, h]),
            patience: FROZEN_AFTER,
            dialogs,
            gone: Arc::default(),
        };
        // The window size includes browser chrome; pin the page area itself.
        s.set_viewport(w, h, false)?;
        Ok(s)
    }

    /// Was the browser closed because it stopped answering?
    pub fn is_gone(&self) -> bool {
        self.gone.load(Ordering::Relaxed)
    }

    /// Resize the page area, e.g. to check a mobile layout. Stays until changed.
    pub fn set_viewport(&self, width: u32, height: u32, mobile: bool) -> Result<()> {
        self.tab.call_method(Emulation::SetDeviceMetricsOverride {
            width,
            height,
            device_scale_factor: 1.0,
            mobile,
            scale: None,
            screen_width: None,
            screen_height: None,
            position_x: None,
            position_y: None,
            dont_set_visible_size: None,
            screen_orientation: None,
            viewport: None,
            display_feature: None,
            device_posture: None,
        })?;
        self.viewport.set([width, height]);
        Ok(())
    }

    /// Whether a preview is configured for the project.
    pub fn has_preview(&self) -> bool {
        self.preview.is_some()
    }

    /// Turn what the model wrote into a URL: an absolute URL, a path on the
    /// app ("/settings"), or a project file ("docs/index.html").
    pub fn resolve_target(&self, target: &str) -> Result<String> {
        let target = target.trim();
        if ["http://", "https://", "file://", "about:", "data:"].iter().any(|p| target.starts_with(p)) {
            return Ok(target.to_string());
        }
        // "index.html?level=2#top": the file is the part before the query.
        let split = target.find(['?', '#']).unwrap_or(target.len());
        let (path, suffix) = target.split_at(split);
        let mut rel = path.trim_start_matches('/').to_string();
        // Without an app, a folder path means its index.html, as on a static
        // server: models reach for '/' first, and failing that they start servers.
        if self.preview.is_none() && (rel.is_empty() || rel.ends_with('/')) {
            rel.push_str("index.html");
        }
        let rel = rel.as_str();
        let file = self.root.join(rel);
        let is_file = !rel.is_empty() && file.is_file() && !rel.contains("..");
        match &self.preview {
            // On the app, a path is a route, unless it only exists as a file and isn't routed.
            Some(p) if !is_file || target.starts_with('/') => {
                Ok(format!("{}/{}{suffix}", p.url.trim_end_matches('/'), rel))
            }
            _ if is_file && self.files.is_some() => {
                let url = self.files.as_ref().map_or("", |f| f.url.as_str());
                let path: Vec<String> = rel.split(['/', '\\']).map(url_escape).collect();
                Ok(format!("{url}/{}{suffix}", path.join("/")))
            }
            _ if is_file => {
                let abs = file.canonicalize()?.to_string_lossy().replace('\\', "/");
                let abs = abs.trim_start_matches("//?/");
                let url = if abs.starts_with('/') { format!("file://{abs}") } else { format!("file:///{abs}") };
                Ok(url + suffix)
            }
            // Don't point the agent at .dibber/ or at starting a server: both
            // happened, on ticket branches, when this message suggested it.
            _ => bail!(
                "{target:?} isn't a file in the project, and no app is configured for it yet, so \
                 check_page can only open the project's HTML files or a full URL. Don't start a server \
                 or change .dibber/ to make it work. Check the change with tests or a build instead, and \
                 say in your notes that it wasn't checked in a browser"
            ),
        }
    }

    /// Open `target` (or stay on the current page), run `steps`, report.
    pub fn check(&self, target: Option<&str>, steps: &[Step], capture: Capture) -> Result<PageReport> {
        let watch = Watch::new(self);
        self.dialogs.take(); // only what this call does counts
        // Nothing open yet: no target means the home page, not about:blank.
        let target =
            target.filter(|t| !t.trim().is_empty()).or_else(|| (self.tab.get_url() == "about:blank").then_some("/"));
        if let Some(t) = target {
            let url = self.resolve_target(t)?;
            self.tab.navigate_to(&url).with_context(|| format!("opening {url}"))?;
            self.tab.wait_until_navigated().with_context(|| format!("loading {url}"))?;
        }
        self.settle();
        let (mut step_errors, mut answers) = (vec![], vec![]);
        if let Err(e) = watch.check() {
            step_errors.push(format!("opening the page: {e:#}"));
        }
        for (i, step) in steps.iter().enumerate() {
            let done = match step {
                Step::Js { script } => self.js_answer(script).map(|a| answers.push(a)),
                step => self.step(step),
            };
            self.settle();
            // Frozen explains whatever else went wrong.
            if let Err(e) = watch.check().and(done) {
                step_errors.push(format!("step {} {}: {e:#}", i + 1, serde_json::to_string(step).unwrap_or_default()));
                break; // later steps usually depend on this one
            }
        }
        let (dialogs, unused) = self.dialogs.take();
        if unused > 0 {
            step_errors.push(
                "no dialog opened after a dialog step. It has to come before the step that opens the dialog".into(),
            );
        }
        let raw = self.tab.evaluate(REPORT, false)?.value.context("page report was empty")?;
        let v: Value = serde_json::from_str(raw.as_str().unwrap_or("{}"))?;
        let strings = |k: &str| -> Vec<String> {
            v[k].as_array().into_iter().flatten().filter_map(|s| s.as_str().map(str::to_string)).collect()
        };
        let num = |k: &str| v[k].as_u64().unwrap_or(0) as u32;
        let page_height = num("page_height");
        let png = match capture {
            Capture::None => None,
            Capture::Viewport => {
                Some(self.tab.capture_screenshot(Page::CaptureScreenshotFormatOption::Png, None, None, true)?)
            }
            Capture::FullPage => Some(self.full_page_png(page_height)?),
        };
        let [vw, vh] = self.viewport.get();
        Ok(PageReport {
            url: v["url"].as_str().unwrap_or_default().to_string(),
            viewport: [vw, vh],
            page_height,
            overflow_width: (num("scroll_width") > num("client_width") + 1).then(|| num("scroll_width")),
            layout: strings("layout"),
            status: v["status"].as_u64(),
            title: v["title"].as_str().unwrap_or_default().to_string(),
            console: strings("console"),
            logs: strings("logs"),
            failed_requests: strings("failed"),
            controls: strings("controls"),
            text: truncate(v["text"].as_str().unwrap_or_default().trim(), 4000),
            answers,
            dialogs,
            step_errors,
            png,
        })
    }

    /// The whole page in one PNG, without resizing the viewport.
    fn full_page_png(&self, page_height: u32) -> Result<Vec<u8>> {
        let [w, h] = self.viewport.get();
        let height = page_height.clamp(h, MAX_PAGE_HEIGHT);
        let data = self
            .tab
            .call_method(Page::CaptureScreenshot {
                format: Some(Page::CaptureScreenshotFormatOption::Png),
                quality: None,
                clip: Some(Page::Viewport { x: 0.0, y: 0.0, width: w.into(), height: height.into(), scale: 1.0 }),
                from_surface: Some(true),
                capture_beyond_viewport: Some(true),
                optimize_for_speed: None,
            })?
            .data;
        Ok(base64::engine::general_purpose::STANDARD.decode(data)?)
    }

    /// Let the page finish loading and rendering (best effort, max ~3 s).
    /// Open `url` and return the page's HTML after its scripts have run
    /// (`fetch_url` on pages built by scripts).
    pub fn rendered_html(&self, url: &str) -> Result<String> {
        let _watch = Watch::new(self);
        self.tab.navigate_to(url).with_context(|| format!("opening {url}"))?;
        self.tab.wait_until_navigated().with_context(|| format!("loading {url}"))?;
        self.settle();
        let html = self.tab.evaluate("document.documentElement.outerHTML", false)?.value;
        Ok(html.and_then(|v| v.as_str().map(str::to_string)).unwrap_or_default())
    }

    fn settle(&self) {
        let start = Instant::now();
        while start.elapsed() < Duration::from_secs(3) {
            let ready = self
                .tab
                .evaluate("document.readyState", false)
                .ok()
                .and_then(|r| r.value)
                .is_some_and(|v| v == "complete");
            if ready {
                break;
            }
            std::thread::sleep(Duration::from_millis(100));
        }
        std::thread::sleep(Duration::from_millis(300));
    }

    fn step(&self, step: &Step) -> Result<()> {
        match step {
            Step::Click { x: Some(x), y: Some(y), .. } => self.mouse(&[(*x, *y), (*x, *y)])?,
            Step::Hover { x, y } => {
                self.on_screen(*x, *y)?;
                self.tab.move_mouse_to_point(Point { x: *x, y: *y })?;
            }
            Step::Drag { x, y, to_x, to_y } => {
                let at = |t: f64| (x + (to_x - x) * t, y + (to_y - y) * t);
                self.mouse(&[at(0.0), at(0.25), at(0.5), at(0.75), at(1.0)])?;
            }
            Step::Js { script } => {
                self.js_answer(script)?;
            }
            Step::Click { selector, text, .. } => {
                let css = self.mark(selector.as_deref(), text.as_deref())?;
                self.tab.find_element(&css)?.click()?;
            }
            Step::Type { selector, text } => {
                let css = self.mark(Some(selector), None)?;
                self.tab.find_element(&css)?.click()?;
                self.tab.type_str(text)?;
            }
            Step::Press { key } => {
                self.tab.press_key(key)?;
            }
            Step::Select { selector, value } => {
                let js = format!(
                    "(() => {{ const s = document.querySelector({sel}); if (!s) return 'no element matches the selector';
                       const o = [...s.options].find(o => o.value === {val} || o.text.trim() === {val});
                       if (!o) return 'no option ' + {val}; s.value = o.value;
                       s.dispatchEvent(new Event('input', {{bubbles: true}})); s.dispatchEvent(new Event('change', {{bubbles: true}})); return ''; }})()",
                    sel = js_str(selector),
                    val = js_str(value)
                );
                self.js_ok(&js)?;
            }
            Step::WaitFor { selector, text } => {
                let js = match (selector, text) {
                    (Some(s), _) => format!("!!document.querySelector({})", js_str(s)),
                    (None, Some(t)) => format!("document.body && document.body.innerText.includes({})", js_str(t)),
                    (None, None) => bail!("wait_for needs a selector or text"),
                };
                let start = Instant::now();
                loop {
                    if self.tab.evaluate(&js, false)?.value == Some(Value::Bool(true)) {
                        break;
                    }
                    if start.elapsed() > Duration::from_secs(10) {
                        bail!("still not there after 10s");
                    }
                    std::thread::sleep(Duration::from_millis(150));
                }
            }
            Step::WaitMs { ms } => std::thread::sleep(Duration::from_millis((*ms).min(10_000))),
            Step::ScrollTo { selector } => {
                let css = self.mark(Some(selector), None)?;
                self.tab.find_element(&css)?.scroll_into_view()?;
            }
            Step::Dialog { accept, text } => self.dialogs.plan(*accept, text.clone()),
        }
        Ok(())
    }

    fn on_screen(&self, x: f64, y: f64) -> Result<()> {
        let [w, h] = self.viewport.get().map(f64::from);
        if !(0.0..w).contains(&x) || !(0.0..h).contains(&y) {
            bail!("{x},{y} is off the screen, which is {w}x{h}. Count from its top left corner");
        }
        Ok(())
    }

    /// Press at the first point, pass the others and let go at the last. A
    /// game reads the mouse once per frame, so each part gets a few.
    fn mouse(&self, way: &[(f64, f64)]) -> Result<()> {
        use Input::DispatchMouseEventTypeOption::{MouseMoved, MousePressed, MouseReleased};
        for (x, y) in way {
            self.on_screen(*x, *y)?;
        }
        let send = |kind, (x, y): (f64, f64), held| -> Result<()> {
            self.tab.call_method(Input::DispatchMouseEvent {
                Type: kind,
                x,
                y,
                button: Some(if held { Input::MouseButton::Left } else { Input::MouseButton::None }),
                buttons: Some(u32::from(held)),
                click_count: Some(u32::from(held)),
                modifiers: None,
                timestamp: None,
                force: None,
                tangential_pressure: None,
                tilt_x: None,
                tilt_y: None,
                twist: None,
                delta_x: None,
                delta_y: None,
                pointer_Type: None,
            })?;
            std::thread::sleep(Duration::from_millis(50));
            Ok(())
        };
        let (Some(first), Some(last)) = (way.first(), way.last()) else { return Ok(()) };
        send(MouseMoved, *first, false)?;
        send(MousePressed, *first, true)?;
        for at in &way[1..] {
            if at != first {
                send(MouseMoved, *at, true)?;
            }
        }
        // The release names the button that goes up.
        send(MouseReleased, *last, true)
    }

    /// What `script` returns, as text. It may be an expression, or statements
    /// with a `return`, and may wait for promises.
    fn js_answer(&self, script: &str) -> Result<String> {
        let js = format!(
            "(async () => {{ const s = {}; const F = (async () => {{}}).constructor; let f; \
             try {{ f = new F('return (' + s + '\\n)'); }} catch {{ f = new F(s); }} \
             try {{ const late = new Promise(r => setTimeout(() => r('still not finished after 20 s'), 20000)); \
             const v = await Promise.race([f(), late]); return typeof v === 'string' ? v : JSON.stringify(v) ?? 'nothing'; }} \
             catch (e) {{ return 'failed: ' + e; }} }})()",
            js_str(script)
        );
        let answer = self.tab.evaluate(&js, true)?.value;
        Ok(truncate(answer.as_ref().and_then(Value::as_str).unwrap_or("nothing"), 2000))
    }

    /// Find an element by selector or visible text and tag it, so DevTools
    /// can act on it with a real mouse click. Returns the CSS to use.
    fn mark(&self, selector: Option<&str>, text: Option<&str>) -> Result<String> {
        let find = match (selector, text) {
            (Some(s), _) => format!("document.querySelector({})", js_str(s)),
            (None, Some(t)) => format!(
                "(() => {{ const want = {t}.trim().toLowerCase();
                   const all = [...document.querySelectorAll('button,a,[role=button],[role=link],[role=tab],input[type=submit],input[type=button],label,summary,option,li,span,div')];
                   const label = el => (el.innerText || el.value || el.getAttribute('aria-label') || '').trim().replace(/\\s+/g, ' ').toLowerCase();
                   return all.find(el => label(el) === want) || all.find(el => label(el).includes(want)); }})()",
                t = js_str(t)
            ),
            (None, None) => bail!("give a selector or text"),
        };
        let js = format!(
            "(() => {{ document.querySelectorAll('[data-dibber-target]').forEach(e => e.removeAttribute('data-dibber-target'));
               const el = {find}; if (!el) return 'no element found';
               el.setAttribute('data-dibber-target', '1'); return ''; }})()"
        );
        self.js_ok(&js)?;
        Ok("[data-dibber-target='1']".into())
    }

    /// Run JS that returns '' on success or an error message.
    fn js_ok(&self, js: &str) -> Result<()> {
        match self.tab.evaluate(js, false)?.value {
            Some(Value::String(s)) if !s.is_empty() => bail!(s),
            _ => Ok(()),
        }
    }
}

fn js_str(s: &str) -> String {
    serde_json::to_string(s).unwrap_or_else(|_| "''".into())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn finds_the_address_a_dev_server_printed() {
        // Vite colors its banner; the port is in bold.
        let vite = "\x1b[32m  VITE v8.0.1\x1b[39m  ready in 312 ms\n\n  \x1b[32m➜\x1b[39m  \x1b[1mLocal\x1b[22m:   \
                    \x1b[36mhttp://localhost:\x1b[1m5173\x1b[22m/\x1b[39m\n  ➜  Network: use --host to expose\n";
        assert_eq!(announced_urls(vite), ["http://localhost:5173/"]);
        // Plain servers, all interfaces, trailing punctuation, the newest last.
        let log = "Listening on http://0.0.0.0:3000.\nPlaypit running at http://localhost:51761\n";
        assert_eq!(announced_urls(log), ["http://localhost:3000/", "http://localhost:51761/"]);
        // Remote addresses are never followed.
        assert!(announced_urls("see https://example.com:8443/docs").is_empty());
    }

    #[test]
    fn without_a_container_the_app_is_told_to_listen_on_this_computer_only() {
        let root = std::env::temp_dir().join(format!("dibber-preview-host-{}", std::process::id()));
        std::fs::create_dir_all(&root).unwrap();
        let shell = crate::config::ProjectConfig::default().shell_prefix();
        let var = if shell[0] == "cmd" { "%HOST%" } else { "$HOST" };
        // The setup writes down what it was given, then stops the start.
        let cfg = PreviewConfig {
            setup: format!("echo {var}> host.txt && exit 1"),
            start: "unused".into(),
            ..Default::default()
        };
        let env: Vec<(String, String)> = std::env::vars().collect();
        assert!(Preview::start(&cfg, &root, &shell, &env, &[], None, &AtomicBool::new(false)).is_err());
        assert_eq!(std::fs::read_to_string(root.join("host.txt")).unwrap().trim(), "127.0.0.1");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn localhost_is_tried_on_ipv4_and_ipv6() {
        assert_eq!(
            loopback_variants("http://localhost:4000/app"),
            ["http://localhost:4000/app", "http://127.0.0.1:4000/app", "http://[::1]:4000/app"]
        );
        assert_eq!(loopback_variants("http://10.0.0.2/"), ["http://10.0.0.2/"]);
    }

    #[test]
    fn steps_parse_from_model_json() {
        let steps: Vec<Step> = serde_json::from_str(
            r##"[{"action":"click","text":"Save"},{"action":"type","selector":"#q","text":"hi"},{"action":"wait_ms","ms":50}]"##,
        )
        .unwrap();
        assert_eq!(steps[0], Step::Click { selector: None, text: Some("Save".into()), x: None, y: None });
        assert_eq!(steps.len(), 3);
    }

    #[test]
    fn report_text_is_compact() {
        let r = PageReport {
            url: "http://x/".into(),
            status: Some(200),
            title: "Home".into(),
            console: vec!["error: boom".into()],
            logs: vec!["score=3".into()],
            ..Default::default()
        };
        let t = r.to_text();
        assert!(t.contains("url: http://x/ (HTTP 200)"));
        assert!(t.contains("- error: boom"));
        assert!(t.contains("failed requests: none"));
        assert!(t.contains("console.log (last 1):\n- score=3"), "{t}");
    }

    fn parse(steps: &str) -> Vec<Step> {
        serde_json::from_str(steps).unwrap()
    }

    /// Real browser against a file page. Skips when no browser is installed.
    #[test]
    fn checks_a_real_page() {
        let cfg = PreviewConfig::default();
        if find_browser("").is_err() {
            eprintln!("skipping: no Chrome/Edge/Chromium installed");
            return;
        }
        let dir = std::env::temp_dir().join(format!("dibber-browser-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(
            dir.join("index.html"),
            r#"<!doctype html><title>Greeter</title>
               <button id="go" onclick="document.getElementById('out').textContent='Hello, Ada'">Greet</button>
               <p id="out"></p><script>console.error('boom'); console.log('ready', {n: 2})</script>"#,
        )
        .unwrap();
        let s = Session::launch(&cfg, None, &dir).unwrap();
        let r = s.check(Some("index.html"), &[], Capture::None).unwrap();
        assert_eq!(r.title, "Greeter");
        assert!(r.console.iter().any(|c| c.contains("boom")), "{r:?}");
        assert!(r.logs.iter().any(|c| c == r#"ready {"n":2}"#), "{r:?}");
        assert!(r.controls.iter().any(|c| c.contains("Greet") && c.contains("#go")), "{r:?}");

        let r = s.check(None, &parse(r#"[{"action":"click","text":"Greet"}]"#), Capture::Viewport).unwrap();
        assert!(r.step_errors.is_empty(), "{r:?}");
        assert!(r.text.contains("Hello, Ada"), "{}", r.text);
        assert!(r.png.as_deref().is_some_and(|p| p.starts_with(b"\x89PNG")));
        assert_eq!(r.viewport, [1280, 800]);
        assert_eq!(r.overflow_width, None);
        assert!(r.layout.is_empty(), "{:?}", r.layout);

        // A canvas has nothing to find: the mouse goes to a point.
        std::fs::write(
            dir.join("canvas.html"),
            r#"<!doctype html><title>Canvas</title><body style="margin:0"><canvas id="c" width="300" height="200"></canvas>
               <p id="o"></p><script>const say = e => o.textContent += e.type + ' ' + e.offsetX + ',' + e.offsetY + '; ';
               for (const t of ['click', 'mousedown', 'mouseup']) c.addEventListener(t, say);
               c.addEventListener('mousemove', e => { if (e.buttons && e.offsetX === 60) say(e); });</script>"#,
        )
        .unwrap();
        let steps = r#"[{"action":"click","x":40,"y":50},{"action":"drag","x":20,"y":20,"to_x":100,"to_y":20},
            {"action":"hover","x":5,"y":5},{"action":"js","script":"document.title.length + 1"},
            {"action":"js","script":"const t = document.title; return { t }"},{"action":"js","script":"nope.x"}]"#;
        let r = s.check(Some("canvas.html"), &parse(steps), Capture::None).unwrap();
        assert!(r.step_errors.is_empty(), "{r:?}");
        assert!(r.text.contains("mousedown 40,50; mouseup 40,50; click 40,50;"), "{}", r.text);
        assert!(r.text.contains("mousedown 20,20; mousemove 60,20; mouseup 100,20;"), "{}", r.text);
        assert_eq!(r.answers[..2], ["7", r#"{"t":"Canvas"}"#]);
        assert!(r.answers[2].contains("failed: ReferenceError"), "{:?}", r.answers);
        let r = s.check(None, &parse(r#"[{"action":"click","x":4000,"y":50}]"#), Capture::None).unwrap();
        assert!(r.step_errors[0].contains("off the screen, which is 1280x800"), "{r:?}");

        // A grid that spills out of its card while the page hides it: no page
        // overflow, but the layout check sees it.
        std::fs::write(
            dir.join("grid.html"),
            r#"<!doctype html><title>Grid</title><body style="overflow:hidden;margin:0">
               <div class="card" style="width:300px"><div class="row" style="display:flex">
               <span style="flex:none;width:60px">A</span><span style="flex:none;width:60px">B</span>
               <span style="flex:none;width:60px">C</span><span style="flex:none;width:60px">D</span>
               <span style="flex:none;width:60px">E</span><span style="flex:none;width:60px">F</span></div></div>
               <div class="tray" style="width:100px;overflow:hidden;white-space:nowrap">a long line that is cut off here</div>"#,
        )
        .unwrap();
        let r = s.check(Some("grid.html"), &[], Capture::None).unwrap();
        assert!(r.layout.iter().any(|l| l == "span sticks out of div.row by 60px"), "{:?}", r.layout);
        assert!(r.layout.iter().any(|l| l.starts_with("div.tray cuts off")), "{:?}", r.layout);
        assert_eq!(r.layout.len(), 2, "children of a flagged element aren't repeated: {:?}", r.layout);
        assert!(r.to_text().contains("layout problems"));

        // Faint text is reported once per colour, unless it can't be judged or
        // isn't meant to be read. So is text a bar at the bottom can't fit.
        std::fs::write(
            dir.join("faint.html"),
            r#"<!doctype html><title>Faint</title><body style="margin:0;background:#fff;color:#111">
               <p>Fine to read</p><p style="color:#bbb">Pale note</p><p style="color:#bbb">Another pale note</p>
               <h1 style="color:#888">Large grey</h1><p style="color:#888">Small grey</p>
               <div style="background:#123"><p style="color:rgba(255,255,255,.2)">Ghost</p><p style="color:#fff">Clear</p></div>
               <button disabled style="color:#ccc">Off</button>
               <h2 style="position:absolute;width:1px;height:1px;overflow:hidden"><span>For screen readers</span></h2>
               <p style="background:linear-gradient(#000,#333);color:#bbb">On a gradient</p>
               <div style="position:fixed;bottom:0;height:20px;left:0"><p style="margin:0;height:60px">Total due</p></div>
               <div style="position:fixed;left:-300px;top:0;width:300px">A drawer that is closed</div>"#,
        )
        .unwrap();
        let r = s.check(Some("faint.html"), &[], Capture::None).unwrap();
        let has = |text: &str| r.layout.iter().filter(|l| l.contains(text)).count();
        assert_eq!(has("\"Pale note\" is hard to read: its contrast is 1.9 to 1"), 1, "{:?}", r.layout);
        assert_eq!(has("\"Small grey\" is hard to read: its contrast is 3.5 to 1"), 1, "{:?}", r.layout);
        assert_eq!(has("\"Ghost\" is hard to read"), 1, "{:?}", r.layout);
        assert_eq!(has("\"Total due\" is cut off by the bottom edge"), 1, "{:?}", r.layout);
        assert_eq!(r.layout.len(), 4, "{:?}", r.layout);

        // A wide element on a phone: reported as overflow; full page is taller than the viewport.
        std::fs::write(
            dir.join("wide.html"),
            r#"<!doctype html><meta name="viewport" content="width=device-width"><title>Wide</title>
               <div style="width:600px;height:3000px">wide</div>"#,
        )
        .unwrap();
        s.set_viewport(390, 844, true).unwrap();
        let r = s.check(Some("wide.html"), &[], Capture::FullPage).unwrap();
        assert!(r.overflow_width.is_some_and(|w| w >= 600), "{r:?}");
        assert!(r.to_text().contains("horizontal overflow"), "{}", r.to_text());
        let png = r.png.unwrap();
        let png_height = u32::from_be_bytes(png[20..24].try_into().unwrap());
        assert!(png_height > 844, "full page should be taller than the viewport: {png_height}");

        // ES modules and fetch work: pages are served over http, not file://.
        std::fs::write(dir.join("data.json"), r#"{"name":"Ada"}"#).unwrap();
        std::fs::write(dir.join("app.js"), "export const greet = n => 'Hi ' + n;").unwrap();
        std::fs::write(
            dir.join("mod.html"),
            r#"<!doctype html><title>Mod</title><p id="o"></p><script type="module">
               import { greet } from './app.js';
               const d = await (await fetch('data.json')).json();
               document.getElementById('o').textContent = greet(d.name);</script>"#,
        )
        .unwrap();
        s.set_viewport(1280, 800, false).unwrap();
        let r = s.check(Some("mod.html?level=2"), &[], Capture::None).unwrap();
        assert!(r.url.starts_with("http://127.0.0.1:") && r.url.ends_with("/mod.html?level=2"), "{r:?}");
        assert!(r.text.contains("Hi Ada"), "{r:?}");

        assert!(s.resolve_target("/missing.html").is_err());
        // No app configured: '/' is the project's index.html, like a static server.
        std::fs::write(dir.join("index.html"), "<title>Home</title>").unwrap();
        assert!(s.resolve_target("/").unwrap().ends_with("/index.html"));
        assert!(s.resolve_target("/nope/").is_err());
        drop(s);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A coder's script looped forever in a game. The call waited for an hour,
    /// and so did the checks and the submit behind it.
    #[test]
    fn a_frozen_page_is_stopped_and_the_browser_goes_on() {
        if find_browser("").is_err() {
            eprintln!("skipping: no Chrome/Edge/Chromium installed");
            return;
        }
        let dir = std::env::temp_dir().join(format!("dibber-frozen-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("index.html"), r#"<title>Loop</title><button onclick="for(;;);">Go</button>"#).unwrap();
        let mut s = Session::launch(&PreviewConfig::default(), None, &dir).unwrap();
        s.patience = Duration::from_secs(4);
        for step in [r#"{"action":"js","script":"while(true){}"}"#, r#"{"action":"click","text":"Go"}"#] {
            let start = Instant::now();
            let r = s.check(Some("/"), &parse(&format!("[{step}]")), Capture::Viewport).unwrap();
            assert!(r.step_errors.iter().any(|e| e.contains("the page froze")), "{step}: {r:?}");
            assert!(start.elapsed() < Duration::from_secs(40), "{step}: {:?}", start.elapsed());
        }
        let r = s.check(Some("/"), &parse(r#"[{"action":"js","script":"1 + 1"}]"#), Capture::None).unwrap();
        assert!(r.answers == ["2"] && r.step_errors.is_empty(), "{r:?}");
        drop(s);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// An app asked "Delete this?" and nothing answered: every later call found
    /// the browser busy, and the run stood still for 20 minutes.
    #[test]
    fn dialogs_are_answered_and_reported() {
        if find_browser("").is_err() {
            eprintln!("skipping: no Chrome/Edge/Chromium installed");
            return;
        }
        let dir = std::env::temp_dir().join(format!("dibber-dialogs-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(
            dir.join("index.html"),
            r#"<title>Ask</title><p id="o">kept</p><script>const say = t => o.textContent = t;</script>
               <button onclick="say(confirm('Delete it?') ? 'deleted' : 'still here')">Delete</button>
               <button onclick="say('hi ' + prompt('Your name?', 'nobody'))">Name</button>
               <button onclick="while (confirm('Again?')); say('enough')">Nag</button>"#,
        )
        .unwrap();
        let s = Session::launch(&PreviewConfig::default(), None, &dir).unwrap();
        let look = |steps: &str| s.check(Some("/"), &parse(steps), Capture::Viewport).unwrap();

        let r = look(r#"[{"action":"click","text":"Delete"}]"#);
        assert!(r.text.contains("deleted") && r.step_errors.is_empty(), "{r:?}");
        assert!(r.to_text().contains("- confirm \"Delete it?\", answered OK"), "{}", r.to_text());

        let r = look(r#"[{"action":"dialog","accept":false},{"action":"click","text":"Delete"}]"#);
        assert!(r.text.contains("still here"), "{r:?}");
        assert_eq!(r.dialogs, ["confirm \"Delete it?\", answered Cancel"]);

        let r = look(r#"[{"action":"dialog","accept":true,"text":"Ada"},{"action":"click","text":"Name"}]"#);
        assert!(r.text.contains("hi Ada"), "{r:?}");
        assert!(look(r#"[{"action":"click","text":"Name"}]"#).text.contains("hi nobody"));

        // One that asks until it hears no gets a no in the end.
        let r = look(r#"[{"action":"click","text":"Nag"}]"#);
        assert!(r.text.contains("enough") && r.dialogs.len() == MAX_DIALOGS + 1, "{r:?}");

        // An answer given too late says so, and doesn't wait for the next call.
        let r = look(r#"[{"action":"click","text":"Delete"},{"action":"dialog","accept":false}]"#);
        assert!(r.step_errors[0].contains("before the step that opens"), "{r:?}");
        assert!(look(r#"[{"action":"click","text":"Delete"}]"#).text.contains("deleted"));
        drop(s);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// When stopping the script doesn't help, the browser is closed, so that
    /// nothing keeps waiting for it.
    #[test]
    fn a_page_that_stays_stuck_costs_the_browser_not_the_run() {
        if find_browser("").is_err() {
            eprintln!("skipping: no Chrome/Edge/Chromium installed");
            return;
        }
        let dir = std::env::temp_dir().join(format!("dibber-stuck-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("index.html"), "<title>Stuck</title>").unwrap();
        let mut s = Session::launch(&PreviewConfig::default(), None, &dir).unwrap();
        s.patience = Duration::from_secs(2);
        // Paused in a debugger nobody continues: the page answers nothing.
        let pause = headless_chrome::protocol::cdp::Debugger::Enable { max_scripts_cache_size: None };
        s.tab.call_method(pause).unwrap();
        let ctx = crate::tools::ToolCtx::new(&dir, vec![]);
        *ctx.browser.lock().unwrap() = Some(s);
        let look = |args| crate::tools::Tool::run(&crate::tools::browser::CheckPage, args, &ctx);
        let start = Instant::now();
        let Err(stuck) = look(serde_json::json!({"target": "/", "js": "debugger"})) else { panic!("it answered") };
        assert!(stuck.to_string().contains("starts a fresh one"), "{stuck:#}");
        assert!(start.elapsed() < Duration::from_secs(40), "{:?}", start.elapsed());
        // The next call works, in a new browser.
        let Ok(crate::tools::ToolResult::Output(seen)) = look(serde_json::json!({"target": "/"})) else { panic!() };
        assert!(seen.contains("title: Stuck"), "{seen}");
        ctx.close_browser();
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// `[preview] start` runs a real server on a free port and stops it on drop.
    /// Needs Python and a browser: `cargo test -p dibber-core -- --ignored`.
    #[test]
    #[ignore]
    fn starts_and_stops_a_dev_server() {
        let dir = std::env::temp_dir().join(format!("dibber-preview-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("index.html"), "<title>Served</title><p>from the dev server</p>").unwrap();
        let cfg = PreviewConfig { start: "python -m http.server {port}".into(), ..Default::default() };
        let shell = crate::config::ProjectConfig::default().shell_prefix();
        let preview = Preview::start(
            &cfg,
            &dir,
            &shell,
            &crate::envscrub::scrubbed(crate::envscrub::current(), &Default::default()),
            &[],
            None,
            &AtomicBool::new(false),
        )
        .unwrap()
        .unwrap();
        let url = preview.url.clone();
        let s = Session::launch(&cfg, Some(preview), &dir).unwrap();
        let r = s.check(Some("/"), &[], Capture::None).unwrap();
        assert_eq!(r.title, "Served");
        assert_eq!(r.status, Some(200));
        let r = s.check(Some("/nope"), &[], Capture::None).unwrap();
        assert_eq!(r.status, Some(404));
        drop(s);
        std::thread::sleep(Duration::from_millis(500));
        assert!(ureq::get(&url).call().is_err(), "server should be stopped");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
