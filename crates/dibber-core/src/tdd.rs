//! Red-green proof: do the coder's tests actually test the change?
//!
//! Test-first is in the coder's prompt; this checks that it happened, with no
//! model involved and no knowledge of the language. When the coder submits:
//!
//! 1. find the test files the change adds or edits (`[tdd] test_paths`);
//! 2. build a "red" tree: the code from before the change plus those tests;
//! 3. run the project's setup there, so its packages are installed;
//! 4. run the checks that passed before the change in that tree.
//!
//! If one fails there, the tests catch the change's absence: **proven**. If they all
//! pass, the new tests would pass without the change (they test nothing new).
//! Compile errors count as red: a test that can't even build without the
//! change depends on it. The verdict goes in the work log, on the card, and
//! into the autonomy dial (an unproven change waits for you).
//!
//! Limits: tests that live inside source files (Rust's inline `mod tests`)
//! aren't separate files, so such changes read as "no tests"; turn it off
//! with `[tdd] red_green = false` or list such paths in `test_paths`.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use globset::{GlobBuilder, GlobMatcher};
use serde::{Deserialize, Serialize};

use crate::git;
use crate::tools::ToolCtx;
use crate::tools::shell::run_shell;

/// The `[tdd]` settings: whether to prove a change's new tests and which files are tests.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
#[serde(default)]
pub struct TddConfig {
    /// Run the red-green proof when the coder submits.
    pub red_green: bool,
    /// Globs for test files; a pattern without `/` matches a file name anywhere.
    pub test_paths: Vec<String>,
    /// Run in the red tree before the checks, e.g. `npm ci` (empty = the
    /// `[preview]` setup).
    pub setup: String,
}

impl Default for TddConfig {
    fn default() -> Self {
        Self {
            red_green: true,
            test_paths: [
                "**/test/**",
                "**/tests/**",
                "**/__tests__/**",
                "**/spec/**",
                "*_test.*",
                "*.test.*",
                "*.spec.*",
                "test_*.py",
                "*_spec.rb",
                "*Test.java",
                "*Test.kt",
                "*Tests.cs",
            ]
            .map(String::from)
            .to_vec(),
            setup: String::new(),
        }
    }
}

/// What the red-green proof found.
#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum Verdict {
    /// A check fails with the new tests but without the change.
    Proven,
    /// The new tests pass without the change too.
    NotRed,
    /// The change adds or edits no test files.
    NoTests,
    /// Nothing to compare: no check passed before, or the proof couldn't run.
    Unchecked,
}

/// The red-green proof for a change: the verdict and the evidence.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct Proof {
    pub verdict: Verdict,
    /// The test files the change adds or edits.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub tests: Vec<String>,
    /// The checks that failed without the change.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub red_checks: Vec<String>,
    /// Why, when it isn't proven.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub note: String,
}

impl Proof {
    fn unchecked(tests: Vec<String>, note: impl Into<String>) -> Self {
        Self { verdict: Verdict::Unchecked, tests, red_checks: vec![], note: note.into() }
    }

    /// One line for the work log, the card and the reviewer.
    pub fn line(&self) -> String {
        let tests = self.tests.iter().map(|t| format!("`{t}`")).collect::<Vec<_>>().join(", ");
        match self.verdict {
            Verdict::Proven => format!(
                "Red-green: proven. With the code from before the change, {} fails{}.",
                self.red_checks.iter().map(|c| format!("`{c}`")).collect::<Vec<_>>().join(", "),
                if tests.is_empty() { String::new() } else { format!(" on the new tests ({tests})") }
            ),
            Verdict::NotRed => format!(
                "Red-green: NOT proven. The new tests ({tests}) also pass without the change, so they don't test it."
            ),
            Verdict::NoTests => "Red-green: no test files added or changed.".to_string(),
            Verdict::Unchecked => format!("Red-green: not checked ({}).", self.note),
        }
    }
}

/// What the proof needs, as owned data for the worker thread.
#[derive(Clone, Debug)]
pub struct Plan {
    pub config: TddConfig,
    /// What the ticket branched from (e.g. `main` or `origin/main`).
    pub base_ref: String,
    /// Scratch folder for the red tree (removed afterwards).
    pub red_root: PathBuf,
}

/// Run the proof in `ctx.root` (the coder's worktree, changes not yet
/// committed). `green` are the checks that passed before the change, `broken`
/// the ones that didn't: those can't take part, and one of them may be the tests.
pub fn prove(plan: &Plan, green: &[String], broken: &[String], ctx: &ToolCtx) -> Proof {
    let tests = match changed_tests(&ctx.root, &plan.base_ref, &plan.config.test_paths) {
        Ok(t) => t,
        Err(e) => return Proof::unchecked(vec![], format!("couldn't list the changed files: {e:#}")),
    };
    if tests.is_empty() {
        return Proof { verdict: Verdict::NoTests, tests, red_checks: vec![], note: String::new() };
    }
    if green.is_empty() {
        return Proof::unchecked(tests, "no check passed before the change, so there's nothing to compare");
    }
    if ctx.toolchain.is_some() {
        // The red tree would run on this machine, where the project's tools may be missing.
        return Proof::unchecked(tests, "the project runs in a dev container, and this comparison can't yet");
    }
    let result = red_run(plan, &tests, green, ctx);
    let _ = std::fs::remove_dir_all(&plan.red_root);
    match result {
        Ok(red) if red.is_empty() && !broken.is_empty() => {
            let left_out = broken.iter().map(|c| format!("`{c}`")).collect::<Vec<_>>().join(", ");
            Proof::unchecked(tests, format!("{left_out} already failed before the change, so it was left out"))
        }
        Ok(red) if red.is_empty() => Proof { verdict: Verdict::NotRed, tests, red_checks: red, note: String::new() },
        Ok(red) => Proof { verdict: Verdict::Proven, tests, red_checks: red, note: String::new() },
        Err(e) => Proof::unchecked(tests, format!("{e:#}")),
    }
}

/// Build the red tree and return the checks that fail in it.
fn red_run(plan: &Plan, tests: &[String], green: &[String], ctx: &ToolCtx) -> anyhow::Result<Vec<String>> {
    let fork = git::git(&ctx.root, &["merge-base", &plan.base_ref, "HEAD"])?;
    git::export_tree(&ctx.root, fork.trim(), &plan.red_root)?;
    for t in tests {
        let to = plan.red_root.join(t);
        if let Some(dir) = to.parent() {
            std::fs::create_dir_all(dir)?;
        }
        std::fs::copy(ctx.root.join(t), &to)?;
    }
    let mut red_ctx = ToolCtx::new(&plan.red_root, ctx.shell.clone());
    red_ctx.cancel = ctx.cancel.clone();
    red_ctx.command_times = Arc::clone(&ctx.command_times);
    // The ticket's services; tests that need a database find it here too.
    red_ctx.env = ctx.env.clone();
    red_ctx.base_env = ctx.base_env.clone();
    if !plan.config.setup.trim().is_empty() {
        let out = run_shell(&plan.config.setup, &red_ctx, red_ctx.command_timeout)?;
        if !out.starts_with("exit code: 0") {
            anyhow::bail!(
                "the setup failed on the code from before the change: {}",
                out.lines().take(3).collect::<Vec<_>>().join(" ")
            );
        }
    }
    let mut red = vec![];
    for check in green {
        if ctx.cancelled() {
            anyhow::bail!("stopped");
        }
        let out = run_shell(check, &red_ctx, red_ctx.check_timeout(check))?;
        if !out.starts_with("exit code: 0") {
            red.push(check.clone());
        }
    }
    Ok(red)
}

/// Test files the worktree adds or edits since it forked from `base_ref`,
/// committed or not (deleted files don't count).
pub fn changed_tests(worktree: &Path, base_ref: &str, patterns: &[String]) -> anyhow::Result<Vec<String>> {
    let fork = git::git(worktree, &["merge-base", base_ref, "HEAD"])?;
    let mut files: Vec<String> = git::git(worktree, &["diff", "--name-only", fork.trim()])?
        .lines()
        .chain(git::git(worktree, &["ls-files", "--others", "--exclude-standard"])?.lines())
        .map(|l| l.trim().trim_matches('"').to_string())
        .filter(|l| !l.is_empty() && worktree.join(l).is_file())
        .collect();
    files.sort();
    files.dedup();
    let matchers = matchers(patterns);
    Ok(files.into_iter().filter(|f| matchers.iter().any(|m| m.is_match(f))).collect())
}

fn matchers(patterns: &[String]) -> Vec<GlobMatcher> {
    patterns
        .iter()
        .filter_map(|p| {
            let p = if p.contains('/') { p.clone() } else { format!("**/{p}") };
            GlobBuilder::new(&p).literal_separator(true).build().ok()
        })
        .map(|g| g.compile_matcher())
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::git::testutil::temp_repo;

    fn write(dir: &Path, path: &str, text: &str) {
        let p = dir.join(path);
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        std::fs::write(p, text).unwrap();
    }

    /// A repo whose one check passes when `want.txt` matches `have.txt`
    /// (tests/want.txt plays the test, have.txt the code).
    fn world(name: &str) -> (PathBuf, PathBuf, String) {
        let repo = temp_repo(name);
        write(&repo, "have.txt", "1\n");
        write(&repo, "tests/want.txt", "1\n");
        git::commit_all(&repo, "base").unwrap();
        let check = "git diff --no-index --quiet have.txt tests/want.txt".to_string();
        let red_root = std::env::temp_dir().join(format!("dibber-red-{name}-{}", std::process::id()));
        (repo, red_root, check)
    }

    fn ctx(repo: &Path) -> ToolCtx {
        let shell = if cfg!(windows) { vec!["cmd".into(), "/C".into()] } else { vec!["sh".into(), "-c".into()] };
        ToolCtx::new(repo, shell)
    }

    fn plan(red_root: PathBuf) -> Plan {
        let base_ref = "HEAD".into();
        Plan { config: TddConfig::default(), base_ref, red_root }
    }

    #[test]
    fn a_test_that_needs_the_change_is_proven() {
        let (repo, red_root, check) = world("tdd-proven");
        // Test first (want 2), then the code (have 2): uncommitted, as at submit.
        write(&repo, "tests/want.txt", "2\n");
        write(&repo, "have.txt", "2\n");
        let p = prove(&plan(red_root.clone()), std::slice::from_ref(&check), &[], &ctx(&repo));
        assert_eq!(p.verdict, Verdict::Proven, "{p:?}");
        assert_eq!(p.tests, vec!["tests/want.txt"]);
        assert!(p.line().contains("proven") && !red_root.exists());
    }

    #[test]
    fn a_test_that_passes_anyway_is_not_red() {
        let (repo, red_root, check) = world("tdd-not-red");
        write(&repo, "tests/extra.txt", "unrelated\n");
        write(&repo, "have.txt", "1\n");
        let p = prove(&plan(red_root.clone()), std::slice::from_ref(&check), &[], &ctx(&repo));
        assert_eq!(p.verdict, Verdict::NotRed, "{p:?}");
        assert!(p.line().contains("NOT proven"));
        // The tests themselves didn't run before the change: that says nothing about them.
        let p = prove(&plan(red_root), &[check], &["npm test".into()], &ctx(&repo));
        assert_eq!(p.verdict, Verdict::Unchecked, "{p:?}");
        assert!(p.line().contains("`npm test` already failed"), "{}", p.line());
    }

    #[test]
    fn the_setup_runs_before_the_comparison() {
        let (repo, red_root, _) = world("tdd-setup");
        write(&repo, ".gitignore", "installed.txt\n");
        git::commit_all(&repo, "ignore").unwrap();
        // A check that needs what the setup installs, and a test that proves nothing.
        write(&repo, "installed.txt", "x\n");
        write(&repo, "tests/extra.txt", "unrelated\n");
        let check = "git hash-object installed.txt".to_string();
        let mut p = plan(red_root);
        assert_eq!(prove(&p, std::slice::from_ref(&check), &[], &ctx(&repo)).verdict, Verdict::Proven, "for no reason");
        p.config.setup = "echo x> installed.txt".into();
        assert_eq!(prove(&p, std::slice::from_ref(&check), &[], &ctx(&repo)).verdict, Verdict::NotRed);
        p.config.setup = "exit 3".into();
        let failed = prove(&p, &[check], &[], &ctx(&repo));
        assert!(failed.verdict == Verdict::Unchecked && failed.note.contains("setup failed"), "{failed:?}");
    }

    #[test]
    fn no_tests_and_nothing_green() {
        let (repo, red_root, check) = world("tdd-none");
        write(&repo, "have.txt", "2\n");
        assert_eq!(prove(&plan(red_root.clone()), &[check], &[], &ctx(&repo)).verdict, Verdict::NoTests);
        write(&repo, "src/a.test.js", "x");
        assert_eq!(prove(&plan(red_root), &[], &[], &ctx(&repo)).verdict, Verdict::Unchecked);
    }

    #[test]
    fn test_paths_match_common_layouts() {
        let m = matchers(&TddConfig::default().test_paths);
        let is_test = |p: &str| m.iter().any(|g| g.is_match(p));
        for p in ["tests/a.rs", "src/__tests__/b.js", "web/c.test.ts", "pkg/d_test.go", "test_e.py", "FooTest.java"] {
            assert!(is_test(p), "{p}");
        }
        for p in ["src/main.rs", "contest.js", "src/latest.py"] {
            assert!(!is_test(p), "{p}");
        }
    }
}
