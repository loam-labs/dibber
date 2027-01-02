//! `check_page`: look at the app (or a page) the way a user would.
//!
//! One call = open a page, do a few steps, get a text report (status,
//! title, console errors, failed requests, controls, visible text) and
//! optionally a screenshot. The browser and the app's dev server start on
//! first use and stay up for the rest of the run, so later calls are fast
//! and keep state (logins, form input).

use std::time::Duration;

use anyhow::{Context, Result};
use serde_json::{Value, json};

use super::{Tool, ToolCtx, ToolResult};
use crate::browser::{Capture, Preview, Session, Step, VIEWPORTS};

/// The `check_page` tool: open a page in the headless browser and report what it shows.
pub struct CheckPage;

impl Tool for CheckPage {
    fn name(&self) -> &str {
        "check_page"
    }
    fn description(&self) -> &str {
        "Open a page in a real (headless) browser, optionally do steps (click, type...), and get back \
         what a user would see: HTTP status, title, console output (errors, warnings and console.log), \
         failed requests, clickable controls, visible text, viewport size and sideways overflow, and a \
         screenshot if you name one. Use it to check that UI work actually works, at desktop and mobile \
         sizes. The project's app is started for you on first use; the page stays open between calls. \
         Giving `target` (re)loads the page and restarts its scripts; omit it to look at the current \
         page again, e.g. after async work, with a wait_ms or wait_for step."
    }
    fn parameters(&self) -> Value {
        json!({"type":"object","properties":{
            "target":{"type":"string","description":"A path on the app ('/', '/settings'), a project file ('docs/index.html') or a full URL. Without an app server, Dibber serves the project's files over http itself (ES modules and fetch work), and '/' is its index.html. Loads it fresh. Omit to stay on the current page as it is now (or open '/' if nothing is open yet)."},
            "start":{"type":"string","description":"Only for a project whose app server isn't set up in Dibber yet, such as a brand-new one: the command that starts the app from your working folder. It has to serve on $HOST and $PORT, which are set for it. Give it once; the app keeps running for later calls."},
            "steps":steps_schema("Done in order after opening."),
            "js":{"type":"string","description":"JavaScript to run in the page after the steps; the reply says what it returns. Short for a last step with action js."},
            "viewport":{"type":"string","enum":["desktop","tablet","mobile"],"description":"Screen size to look at (desktop 1280x800, tablet 820x1180, mobile 390x844). Stays set for later calls. Default: desktop."},
            "screenshot":{"type":"string","description":"Name for a screenshot of the result, e.g. 'settings-saved'. Omit for text only."},
            "full_page":{"type":"boolean","description":"Screenshot the whole page top to bottom instead of only what fits on screen."}
        }})
    }
    fn time_limit(&self, _args: &Value, ctx: &ToolCtx) -> Duration {
        // Once the app is up, a call is only the page and its steps.
        if ctx.browser.try_lock().is_ok_and(|b| b.as_ref().is_some_and(|s| !s.is_gone())) {
            return Duration::from_secs(120);
        }
        // First use may run [preview] setup and wait for the app to answer.
        let setup = if ctx.preview.setup.trim().is_empty() { 0 } else { PREVIEW_SETUP_SECS };
        Duration::from_secs(120 + ctx.preview.ready_timeout_secs + setup)
    }
    fn run(&self, args: Value, ctx: &ToolCtx) -> Result<ToolResult> {
        let target = args.get("target").and_then(Value::as_str);
        let steps = all_steps(&args)?;
        let shot = args.get("screenshot").and_then(Value::as_str).map(slug).filter(|s| !s.is_empty());
        let capture = match (&shot, args.get("full_page").and_then(Value::as_bool).unwrap_or(false)) {
            (None, _) => Capture::None,
            (Some(_), false) => Capture::Viewport,
            (Some(_), true) => Capture::FullPage,
        };
        let viewport = match args.get("viewport").and_then(Value::as_str) {
            Some(name) => Some(
                VIEWPORTS
                    .iter()
                    .find(|v| v.0 == name.trim())
                    .with_context(|| format!("unknown viewport {name:?}; use desktop, tablet or mobile"))?,
            ),
            None => None,
        };

        // A new project's app server is set up only after its skeleton merged,
        // and until then the coder would never see its own page.
        let mut app = ctx.preview.clone();
        let start = args.get("start").and_then(Value::as_str).map(str::trim).unwrap_or("");
        let own_start = !start.is_empty() && !app.configured();
        if own_start {
            if let Some(refusal) = super::shell::changes_the_machine(start, ctx) {
                return Ok(ToolResult::Output(refusal));
            }
            app.start = start.to_string();
        }

        let mut guard = lock_browser(ctx)?;
        if own_start && guard.as_ref().is_some_and(|s| !s.has_app()) {
            *guard = None; // it was showing plain files
        }
        if guard.is_none() {
            let preview = Preview::start(
                &app,
                &ctx.root,
                &ctx.shell,
                &ctx.base_env,
                &ctx.env,
                ctx.toolchain.as_ref(),
                &ctx.cancel,
            )?;
            *guard = Some(Session::launch(&app, preview, &ctx.root)?);
        }
        let session = guard.as_ref().unwrap();
        if let Some(&(_, w, h, mobile)) = viewport {
            session.set_viewport(w, h, mobile)?;
        }
        let report = session.check(target, &steps, capture);
        if session.is_gone() {
            *guard = None; // the next call starts a fresh one
            anyhow::bail!(
                "the page stopped answering and Dibber closed the browser. The next check_page starts a fresh one: \
                 logins and typed text are gone. If the same step does it again, look for its cause in the app"
            );
        }
        let report = report?;
        let mut text = report.to_text();
        match (shot, report.png) {
            (Some(name), Some(png)) => {
                if let Some(dir) = &ctx.shots_dir {
                    std::fs::create_dir_all(dir)?;
                    std::fs::write(dir.join(format!("{name}.png")), &png)?;
                }
                // Say plainly where it went, or models go hunting for the file.
                text.push_str(&format!(
                    "\n\nscreenshot \"{name}\" taken and kept by Dibber for the product manager \
                     (outside your project folder; you don't need the file)."
                ));
                Ok(ToolResult::Image { text, png })
            }
            _ => Ok(ToolResult::Output(text)),
        }
    }
}

/// JSON schema for a list of `Step`s. Every field is declared: servers that
/// turn the schema into a grammar (llama.cpp) won't let a model write a field
/// that isn't listed, so an `ms` missing here can never be sent.
pub fn steps_schema(description: &str) -> Value {
    json!({"type":"array",
        "description":format!("{description} Each step is one of: {{\"action\":\"click\",\"text\":\"Save\"}} or {{\"action\":\"click\",\"selector\":\"#save\"}} or, inside a canvas such as a game, a map or a chart, {{\"action\":\"click\",\"x\":640,\"y\":300}} in screen pixels from the top left; {{\"action\":\"hover\",\"x\":640,\"y\":300}}; {{\"action\":\"drag\",\"x\":100,\"y\":100,\"to_x\":300,\"to_y\":100}}; {{\"action\":\"js\",\"script\":\"document.title\"}} (runs in the page and reports what it returns); {{\"action\":\"type\",\"selector\":\"#email\",\"text\":\"a@b.c\"}}; {{\"action\":\"press\",\"key\":\"Enter\"}}; {{\"action\":\"select\",\"selector\":\"#size\",\"value\":\"L\"}}; {{\"action\":\"wait_for\",\"text\":\"Saved\"}} (or selector; up to 10 s); {{\"action\":\"wait_ms\",\"ms\":500}} (up to 10000); {{\"action\":\"scroll_to\",\"selector\":\"#footer\"}}; {{\"action\":\"dialog\",\"accept\":false}} before the step that opens a confirm or prompt, to answer Cancel (without it every dialog gets OK; add text to fill in a prompt)"),
        "items":{"type":"object","properties":{
            "action":{"type":"string","enum":["click","hover","drag","js","type","press","select","wait_for","wait_ms","scroll_to","dialog"]},
            "selector":{"type":"string","description":"CSS selector (click, type, select, wait_for, scroll_to)"},
            "text":{"type":"string","description":"Visible text to click or wait for, text to type, or a prompt's answer"},
            "key":{"type":"string","description":"Key to press, e.g. Enter, Tab, Escape, ArrowRight"},
            "value":{"type":"string","description":"Option value or label to select"},
            "x":{"type":"number","description":"Screen pixels from the left (click, hover, drag)"},
            "y":{"type":"number","description":"Screen pixels from the top (click, hover, drag)"},
            "to_x":{"type":"number","description":"Where a drag ends"},
            "to_y":{"type":"number","description":"Where a drag ends"},
            "script":{"type":"string","description":"JavaScript for js: an expression, or statements with a return"},
            "ms":{"type":"integer","description":"Milliseconds to wait (wait_ms)"},
            "accept":{"type":"boolean","description":"dialog: true for OK, false for Cancel"}
        },"required":["action"]}})
}

/// The steps, then the script a model gives next to them instead of as a step.
/// It was ignored without a word once, and a walkthrough spent 20 turns on scripts
/// that never ran.
fn all_steps(args: &Value) -> Result<Vec<Step>> {
    let mut steps = parse_steps(args.get("steps"))?;
    let script = ["js", "script"].iter().find_map(|k| args.get(k)?.as_str()).filter(|s| !s.trim().is_empty());
    steps.extend(script.map(|s| Step::Js { script: s.to_string() }));
    Ok(steps)
}

/// Parse the model's steps, saying which one is wrong and how to fix it.
pub fn parse_steps(v: Option<&Value>) -> Result<Vec<Step>> {
    let Some(items) = v.filter(|v| !v.is_null()) else { return Ok(vec![]) };
    let items = items.as_array().context("steps must be a list of objects")?;
    items
        .iter()
        .enumerate()
        .map(|(i, item)| {
            serde_json::from_value(item.clone()).with_context(|| {
                format!(
                    "step {} {item} is invalid. Examples: {{\"action\":\"wait_ms\",\"ms\":1000}}, \
                     {{\"action\":\"wait_for\",\"text\":\"Done\"}}, {{\"action\":\"press\",\"key\":\"ArrowRight\"}}",
                    i + 1
                )
            })
        })
        .collect()
}

/// A safe file name from what the model called the screenshot.
pub fn slug(name: &str) -> String {
    let s: String = name
        .trim()
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() || c == '-' || c == '_' { c.to_ascii_lowercase() } else { '-' })
        .collect();
    s.trim_matches('-').chars().take(60).collect()
}

/// Time `[preview] setup` (e.g. `npm ci`) is allowed within one `check_page`.
const PREVIEW_SETUP_SECS: u64 = 600;

/// The run's browser. An earlier `check_page` that overran its time limit may
/// still hold it; say so instead of waiting behind it.
fn lock_browser(ctx: &ToolCtx) -> Result<std::sync::MutexGuard<'_, Option<Session>>> {
    let start = std::time::Instant::now();
    loop {
        match ctx.browser.try_lock() {
            Ok(guard) => return Ok(guard),
            Err(std::sync::TryLockError::Poisoned(_)) => anyhow::bail!("browser lock poisoned"),
            Err(std::sync::TryLockError::WouldBlock)
                if start.elapsed() < Duration::from_secs(15) && !ctx.cancelled() =>
            {
                std::thread::sleep(Duration::from_millis(200));
            }
            Err(std::sync::TryLockError::WouldBlock) => anyhow::bail!(
                "the browser is still busy with an earlier check_page that didn't finish; \
                 work from what you have, or verify another way"
            ),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bad_steps_say_which_and_how() {
        let ok = parse_steps(Some(&json!([{"action":"wait_ms","ms":10},{"action":"press","key":"Enter"}]))).unwrap();
        assert_eq!(ok.len(), 2);
        let err = format!(
            "{:#}",
            parse_steps(Some(&json!([{"action":"click","text":"Go"},{"action":"wait_ms"}]))).unwrap_err()
        );
        assert!(err.contains("step 2") && err.contains("missing field `ms`") && err.contains("\"ms\":1000"), "{err}");
        // Every field a step can have is in the schema (grammar-constrained models can't send others).
        let props = steps_schema("x")["items"]["properties"].clone();
        for f in ["action", "selector", "text", "key", "value", "ms", "x", "y", "to_x", "to_y", "script", "accept"] {
            assert!(props.get(f).is_some(), "{f} missing from schema");
        }
    }

    #[test]
    fn a_script_beside_the_steps_runs_after_them() {
        let steps = all_steps(&json!({"js":"1 + 1","steps":[{"action":"wait_ms","ms":10}]})).unwrap();
        assert!(matches!(&steps[..], [Step::WaitMs { .. }, Step::Js { script }] if script == "1 + 1"), "{steps:?}");
        assert_eq!(all_steps(&json!({"script":"document.title"})).unwrap().len(), 1);
        assert!(all_steps(&json!({"target":"/"})).unwrap().is_empty());
    }

    #[test]
    fn a_start_command_may_not_change_the_computer() {
        let ctx = ToolCtx::new(std::env::temp_dir(), vec![]);
        let args = json!({"target": "/", "start": "npm install -g vite && vite"});
        let Ok(ToolResult::Output(refused)) = CheckPage.run(args, &ctx) else { panic!() };
        assert!(refused.starts_with("error: not run"), "{refused}");
    }

    /// Needs Python and a browser: `cargo test -p dibber-core -- --ignored`.
    #[test]
    #[ignore]
    fn a_new_projects_app_starts_with_the_command_you_give() {
        let dir = std::env::temp_dir().join(format!("dibber-own-start-{}", std::process::id()));
        std::fs::create_dir_all(dir.join("app")).unwrap();
        std::fs::write(dir.join("index.html"), "plain files").unwrap();
        std::fs::write(dir.join("app/index.html"), "the real app").unwrap();
        let ctx =
            ToolCtx { shell: crate::config::ProjectConfig::default().shell_prefix(), ..ToolCtx::new(&dir, vec![]) };
        let look = |args: Value| match CheckPage.run(args, &ctx).unwrap() {
            ToolResult::Output(text) => text,
            _ => panic!("no screenshot was asked for"),
        };
        assert!(look(json!({"target": "/"})).contains("plain files"));
        let serve = "python -m http.server $PORT --bind $HOST --directory app";
        for args in [json!({"target": "/", "start": serve}), json!({"target": "/"})] {
            let seen = look(args);
            assert!(seen.contains("the real app"), "{seen}");
        }
        *ctx.browser.lock().unwrap() = None; // stops the server, so the folder can go
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn screenshot_names_are_safe() {
        assert_eq!(slug("Settings / Saved!"), "settings---saved");
        assert_eq!(slug("../x"), "x");
    }
}
