//! `git`: read-only history for agents whose commands run in a container.
//!
//! Dibber keeps git on this side: a ticket's container has the worktree's files
//! and not its history (`volume.rs`), so `git` in `run_command` has nothing to
//! read there. This tool runs on the host in the worktree and only reads.
//! Dibber alone commits and merges.

use anyhow::{Result, bail};
use serde_json::{Value, json};

use super::{Tool, ToolCtx, ToolResult, truncate};

/// Subcommands that only read.
const READ_ONLY: &[&str] = &["status", "diff", "log", "show", "blame", "ls-files", "merge-base", "grep"];
/// The longest answer sent back to the model.
const MAX_OUTPUT: usize = 20_000;

/// The `git` tool.
pub struct Git;

impl Tool for Git {
    fn name(&self) -> &str {
        "git"
    }
    fn description(&self) -> &str {
        "Read the worktree's git history: status, diff, log, show, blame, ls-files, merge-base or grep. \
         `args` is the command without `git`, e.g. [\"diff\", \"--stat\"] or [\"log\", \"--oneline\", \"-5\"]. \
         It only reads: Dibber makes every commit and merge. Your shell has no git history, so use this \
         instead of `git` in run_command."
    }
    fn parameters(&self) -> Value {
        json!({"type":"object","properties":{
            "args":{"type":"array","items":{"type":"string"}}
        },"required":["args"]})
    }
    fn run(&self, args: Value, ctx: &ToolCtx) -> Result<ToolResult> {
        let argv: Vec<String> = match args.get("args") {
            Some(Value::Array(a)) => a.iter().filter_map(Value::as_str).map(str::to_string).collect(),
            _ => bail!("`args` must be a list of strings, e.g. [\"status\"]"),
        };
        let Some(sub) = argv.first() else { bail!("`args` is empty: say what to read, e.g. [\"status\"]") };
        if !READ_ONLY.contains(&sub.as_str()) {
            bail!(
                "git {sub} isn't available here: only {} (Dibber makes every commit and merge)",
                READ_ONLY.join(", ")
            );
        }
        // `--output` writes a file.
        if argv.iter().any(|a| a.starts_with("--output")) {
            bail!("--output isn't available: this tool only reads");
        }
        let refs: Vec<&str> = argv.iter().map(String::as_str).collect();
        let (ok, out, err) = crate::git::git_raw(&ctx.root, &refs)?;
        let text = if ok { out } else { format!("{out}\n{err}") };
        let text = text.trim();
        Ok(ToolResult::Output(if text.is_empty() { "(no output)".into() } else { truncate(text, MAX_OUTPUT) }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn out(r: Result<ToolResult>) -> String {
        match r.unwrap() {
            ToolResult::Output(s) => s,
            _ => panic!("unexpected result"),
        }
    }

    #[test]
    fn reads_history_and_refuses_everything_else() {
        let repo = crate::git::testutil::temp_repo("tool");
        let ctx = ToolCtx::new(repo.clone(), vec![]);
        assert!(out(Git.run(json!({"args":["log","--oneline"]}), &ctx)).contains("init"));
        std::fs::write(repo.join("a.txt"), "x\n").unwrap();
        assert!(out(Git.run(json!({"args":["status","--short"]}), &ctx)).contains("a.txt"));

        for bad in [json!(["commit", "-am", "x"]), json!(["merge", "main"]), json!(["diff", "--output=x"]), json!([])] {
            assert!(Git.run(json!({"args": bad}), &ctx).is_err(), "{bad}");
        }
        assert!(Git.run(json!({}), &ctx).is_err());
        assert!(repo.join("a.txt").exists() && !repo.join("x").exists());
        let _ = std::fs::remove_dir_all(&repo);
    }
}
