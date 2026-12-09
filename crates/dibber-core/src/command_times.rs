//! How long commands usually take in this project, read back from run
//! transcripts (`.dibber/runs/`), so `run_command` can check in on a command
//! soon after it should have ended instead of after a fixed wait, and a hung
//! check fails in a minute instead of ten.
//!
//! A finished command's output starts `exit code: N (took 2.1s)`. A command
//! that was still running at its check-in reports `(id cN)`, and its time is
//! the one `wait_command` reports when it ends. `check` events (project checks)
//! count too. Nothing here is language-specific: the key is the command line.

use std::collections::{BTreeMap, HashMap};
use std::path::Path;

use serde_json::Value;

/// Median seconds per command (normalized).
#[derive(Debug, Default)]
pub struct CommandTimes {
    median: BTreeMap<String, f64>,
}

impl CommandTimes {
    /// Every transcript under `runs_dir`.
    pub fn load(runs_dir: &Path) -> Self {
        let mut samples = BTreeMap::new();
        let Ok(dirs) = std::fs::read_dir(runs_dir) else { return Self::default() };
        for dir in dirs.flatten().filter(|d| d.path().is_dir()) {
            let Ok(files) = std::fs::read_dir(dir.path()) else { continue };
            for f in files.flatten().filter(|f| f.path().extension().is_some_and(|e| e == "jsonl")) {
                if let Ok(text) = std::fs::read_to_string(f.path())
                    && text.contains("(took ")
                {
                    collect(&text, &mut samples);
                }
            }
        }
        Self::from(samples)
    }

    /// For tests: one sample per command.
    pub fn from_samples<'a>(samples: impl IntoIterator<Item = (&'a str, f64)>) -> Self {
        let mut map: BTreeMap<String, Vec<f64>> = BTreeMap::new();
        for (c, s) in samples {
            map.entry(normalize(c)).or_default().push(s);
        }
        Self::from(map)
    }

    /// Usual seconds for `command`, if it has finished here before.
    pub fn typical(&self, command: &str) -> Option<f64> {
        self.median.get(&normalize(command)).copied()
    }
}

impl From<BTreeMap<String, Vec<f64>>> for CommandTimes {
    fn from(samples: BTreeMap<String, Vec<f64>>) -> Self {
        let median = samples.into_iter().filter(|(_, v)| !v.is_empty()).map(|(c, v)| (c, median(v))).collect();
        Self { median }
    }
}

/// The key for a command line: whitespace collapsed.
pub fn normalize(command: &str) -> String {
    command.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// Add one transcript's finished commands to `samples`.
fn collect(text: &str, samples: &mut BTreeMap<String, Vec<f64>>) {
    let mut call: Option<(String, String)> = None;
    // Ids of commands still running at their check-in -> the command.
    let mut pending: HashMap<String, String> = HashMap::new();
    for line in text.lines() {
        let Ok(v) = serde_json::from_str::<Value>(line) else { continue };
        let e = &v["event"];
        let str_of = |k: &str| e[k].as_str().unwrap_or("").to_string();
        match e["type"].as_str().unwrap_or("") {
            "tool_call" => call = Some((str_of("name"), str_of("arguments"))),
            "tool_output" => {
                let Some((name, arguments)) = call.take() else { continue };
                let args: Value = serde_json::from_str(&arguments).unwrap_or_default();
                let command = match name.as_str() {
                    "run_command" => args["command"].as_str().map(normalize),
                    "wait_command" => args["id"].as_str().and_then(|id| pending.get(id).cloned()),
                    "check" => Some(normalize(&arguments)),
                    _ => None,
                };
                let Some(command) = command else { continue };
                let out = str_of("output");
                if let Some(id) = still_running(&out) {
                    pending.insert(id, command);
                } else if let Some(secs) = took(&out) {
                    samples.entry(command).or_default().push(secs);
                }
            }
            _ => {}
        }
    }
}

/// `exit code: 0 (took 2.1s)` -> 2.1
fn took(out: &str) -> Option<f64> {
    let head = out.lines().next()?.strip_prefix("exit code: ")?;
    head.split_once("(took ")?.1.strip_suffix("s)")?.parse().ok()
}

/// `still running after 6s (id c1): ...` -> c1
fn still_running(out: &str) -> Option<String> {
    let rest = out.strip_prefix("still running after ")?;
    Some(rest.split_once("(id ")?.1.split_once(')')?.0.to_string())
}

fn median(mut v: Vec<f64>) -> f64 {
    v.sort_by(f64::total_cmp);
    let mid = v.len() / 2;
    if v.len() % 2 == 1 { v[mid] } else { (v[mid - 1] + v[mid]) / 2.0 }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn line(event: serde_json::Value) -> String {
        serde_json::json!({"at": "x", "event": event}).to_string()
    }

    #[test]
    fn learns_from_finished_waited_and_check_runs() {
        let call = |name: &str, args: &str| line(serde_json::json!({"type":"tool_call","name":name,"arguments":args}));
        let out = |name: &str, o: &str| line(serde_json::json!({"type":"tool_output","name":name,"output":o}));
        let text = [
            call("run_command", r#"{"command":"npm  test"}"#),
            out("run_command", "exit code: 0 (took 2.0s)\n--- stdout ---\nok"),
            call("run_command", r#"{"command":"npm test"}"#),
            out("run_command", "exit code: 1 (took 4.0s)"),
            call("run_command", r#"{"command":"cargo build"}"#),
            out("run_command", "still running after 15s (id c3): still printing output"),
            call("wait_command", r#"{"id":"c3"}"#),
            out("wait_command", "exit code: 0 (took 40.5s)"),
            call("run_command", r#"{"command":"sleep 99"}"#),
            out("run_command", "timed out after 600s (killed): no output for 600s"),
            call("check", "make lint"),
            out("check", "exit code: 0 (took 1.5s)"),
            call("run_command", r#"{"command":"old"}"#),
            out("run_command", "exit code: 0"),
        ]
        .join("\n");
        let mut samples = BTreeMap::new();
        collect(&text, &mut samples);
        let times = CommandTimes::from(samples);
        assert_eq!(times.typical("npm test"), Some(3.0));
        assert_eq!(times.typical("cargo build"), Some(40.5));
        assert_eq!(times.typical("make lint"), Some(1.5));
        assert_eq!(times.typical("sleep 99"), None);
        assert_eq!(times.typical("old"), None);
    }

    #[test]
    fn loads_from_runs_dir() {
        let dir = std::env::temp_dir().join(format!("dibber-cmd-times-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("T-001")).unwrap();
        let text = [
            line(serde_json::json!({"type":"tool_call","name":"run_command","arguments":r#"{"command":"npm test"}"#})),
            line(serde_json::json!({"type":"tool_output","name":"run_command","output":"exit code: 0 (took 2.5s)"})),
        ]
        .join("\n");
        std::fs::write(dir.join("T-001").join("20261205-000000-coder.jsonl"), text).unwrap();
        assert_eq!(CommandTimes::load(&dir).typical("npm test"), Some(2.5));
        let _ = std::fs::remove_dir_all(&dir);
    }
}
