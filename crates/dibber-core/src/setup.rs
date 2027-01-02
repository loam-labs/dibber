//! Is this project's git ready for agents, and where does finished work go?
//!
//! Dibber should work on any folder right away, git or not, and never let
//! work pile up somewhere you don't know about. So:
//!
//! - `bootstrap` makes a brand-new project usable: `git init` and a first
//!   commit. A folder that already has your files gets its first commit too,
//!   but secrets, dependency and build folders and huge files are added to
//!   `.gitignore` first (`first_commit_ignores`), and the note says which.
//! - `detect` decides where merges go and lists anything you should fix,
//!   each with copy-pasteable steps. With `merge = "auto"` (the default)
//!   Dibber opens GitHub PRs once a remote and `gh` are ready, and merges
//!   locally until then. It never switches to PRs while your local base
//!   branch has code the remote lacks: PR branches fork from the remote, so
//!   that code would silently go missing from them.
//!
//! While `code_ready` is false, code tickets simply wait in their column.
//! Refining (talking to you, writing specs) carries on.

use std::path::Path;

use anyhow::Result;

use crate::config::{DIBBER_DIR, MergeMode, ProjectConfig};
use crate::git::{self, git, git_raw};
use crate::github::CodeHost;
use crate::ticket::{Kind, Status, Ticket};

/// Title of the chore that moves a project onto the open standards.
pub const ADOPT_TITLE: &str = "Adopt AGENTS.md and Agent Skills";

/// What the adoption chore asks the coder to do, for this project.
pub fn adopt_ask(repo: &Path) -> String {
    let mut steps = vec![];
    let context = repo.join(DIBBER_DIR).join(crate::roles::LEGACY_CONTEXT);
    let has = |f: &str| repo.join(f).is_file();
    match (context.is_file(), has("AGENTS.md"), has("CLAUDE.md")) {
        (true, true, _) => steps.push(
            "Merge what `.dibber/context.md` says into the existing `AGENTS.md` (keep everything true in both; drop duplicates)."
                .to_string(),
        ),
        (true, false, true) => steps.push(
            "Create `AGENTS.md` at the repo root from `CLAUDE.md` and `.dibber/context.md`, and make `CLAUDE.md` \
             a single line `@AGENTS.md` so Claude Code reads the same file."
                .to_string(),
        ),
        (true, false, false) => {
            steps.push("Create `AGENTS.md` at the repo root from `.dibber/context.md`.".to_string())
        }
        (false, false, true) => steps.push(
            "Create `AGENTS.md` at the repo root from `CLAUDE.md`, and make `CLAUDE.md` a single line `@AGENTS.md`."
                .to_string(),
        ),
        (false, false, false) => steps.push(
            "Create `AGENTS.md` at the repo root (see agents.md): who the end users are, the stack and \
             conventions, and how to build and test, learned from the repository."
                .to_string(),
        ),
        (false, true, _) => {}
    }
    let legacy: Vec<String> = crate::skills::legacy_project_files(repo)
        .iter()
        .filter_map(|p| p.file_stem().map(|s| format!("`.dibber/skills/{}.md`", s.to_string_lossy())))
        .collect();
    if !legacy.is_empty() {
        steps.push(format!(
            "Move each legacy skill ({}) to `.agents/skills/<name>/SKILL.md` in the Agent Skills format \
             (agentskills.io): frontmatter `name` (the folder name) and `description` (the old `summary`), \
             and the old `roles`, `origin`, `added`, `status` and `watch` keys under `metadata` as \
             `dibber-roles` (space-separated), `dibber-origin`, `dibber-added`, `dibber-status` and \
             `dibber-watch`. Keep the guide text as it is.",
            legacy.join(", ")
        ));
    }
    let numbered: Vec<String> = steps.iter().enumerate().map(|(i, s)| format!("{}. {s}", i + 1)).collect();
    format!(
        "Move this project's agent instructions onto the open standards every agent tool reads.\n\n{}\n\n\
         Don't edit anything under `.dibber/`: Dibber removes the old files itself once this is merged.",
        numbered.join("\n")
    )
}

/// Does the project keep agent instructions in Dibber-only files
/// (`.dibber/context.md`, `.dibber/skills/*.md`)? Then the adoption chore is
/// filed for it. (A project with no instructions at all gets an AGENTS.md
/// draft from the setup run instead.)
pub fn has_legacy_instructions(repo: &Path) -> bool {
    repo.join(DIBBER_DIR).join(crate::roles::LEGACY_CONTEXT).is_file()
        || !crate::skills::legacy_project_files(repo).is_empty()
}

/// After the adoption chore is merged: remove the old Dibber-only files.
/// Returns whether anything was removed (the caller commits `.dibber/`).
pub fn remove_legacy_instructions(repo: &Path) -> Result<bool> {
    let mut removed = false;
    let context = repo.join(DIBBER_DIR).join(crate::roles::LEGACY_CONTEXT);
    let has_new = crate::roles::INSTRUCTION_FILES.iter().any(|f| repo.join(f).is_file());
    if has_new && context.is_file() {
        std::fs::remove_file(&context)?;
        removed = true;
    }
    for p in crate::skills::legacy_project_files(repo) {
        let name = p.file_stem().map(|s| s.to_string_lossy().to_string()).unwrap_or_default();
        // Only once the skill exists in its new home.
        if crate::skills::project_dir(repo).join(&name).join(crate::skills::SKILL_FILE).is_file() {
            std::fs::remove_file(&p)?;
            removed = true;
        }
    }
    Ok(removed)
}

/// A setup problem and the steps to fix it.
#[derive(Clone, Debug, PartialEq)]
pub struct Issue {
    pub problem: String,
    /// Steps to fix it, in order. Commands are in `backticks`.
    pub steps: Vec<String>,
}

/// Whether git is ready for agents and where merges go.
#[derive(Clone, Debug, PartialEq)]
pub struct GitSetup {
    /// Agents can work on code (worktrees, commits) right now.
    pub code_ready: bool,
    /// Where merges go right now: `Local` or `GithubPr`, never `Auto`.
    pub merge: MergeMode,
    /// One line for the header, e.g. "Merges open pull requests on origin".
    pub summary: String,
    pub issues: Vec<Issue>,
}

fn issue(problem: impl Into<String>, steps: &[&str]) -> Issue {
    Issue { problem: problem.into(), steps: steps.iter().map(|s| s.to_string()).collect() }
}

fn has_commit(repo: &Path) -> bool {
    git::ref_exists(repo, "HEAD")
}

/// The repo `dir` is in, if any.
fn toplevel(dir: &Path) -> Option<std::path::PathBuf> {
    let (ok, out, _) = git_raw(dir, &["rev-parse", "--show-toplevel"]).ok()?;
    ok.then(|| std::path::PathBuf::from(out.trim()))
}

fn same_dir(a: &Path, b: &Path) -> bool {
    match (std::fs::canonicalize(a), std::fs::canonicalize(b)) {
        (Ok(a), Ok(b)) => a == b,
        _ => false,
    }
}

/// Make a brand-new project usable. Returns what it did, for the UI.
/// Only touches folders that aren't a git repo yet or have no commits.
pub fn bootstrap(repo: &Path, base: &str) -> Result<Option<String>> {
    let mut did = vec![];
    if git_raw(repo, &["--version"]).is_err() {
        return Ok(None); // no git at all: detect() explains
    }
    match toplevel(repo) {
        None => {
            git(repo, &["init", "-q", "-b", base])?;
            did.push("created a git repository");
        }
        Some(top) if !same_dir(&top, repo) => return Ok(None), // inside another repo: detect() explains
        Some(_) => {}
    }
    let mut ignored = vec![];
    if !has_commit(repo) && identity_set(repo) {
        if only_dibber_files(repo)? {
            // A brand-new project starts with the open-standard instructions file.
            let agents = repo.join(crate::roles::INSTRUCTION_FILES[0]);
            if !agents.exists() {
                std::fs::write(&agents, crate::config::DEFAULT_AGENTS_MD)?;
            }
        } else {
            ignored = ignore_before_first_commit(repo)?;
        }
        initial_commit(repo)?;
        did.push("made the first commit");
    }
    let mut note = format!("New project: Dibber {}.", did.join(" and "));
    if !ignored.is_empty() {
        note.push_str(&format!(
            " It left these out, adding them to .gitignore: {}. Remove a line there if one of them belongs in git.",
            ignored.join(", ")
        ));
    }
    Ok((!did.is_empty()).then_some(note))
}

/// Every uncommitted file is Dibber's own (a brand-new project).
fn only_dibber_files(repo: &Path) -> Result<bool> {
    Ok(untracked(repo)?.iter().all(|p| p.starts_with(&format!("{DIBBER_DIR}/"))))
}

/// Files git would add (not ignored), relative to the repo, with `/`.
fn untracked(repo: &Path) -> Result<Vec<String>> {
    Ok(git(repo, &["ls-files", "--others", "--exclude-standard", "-z"])?
        .split('\0')
        .filter(|p| !p.is_empty())
        .map(str::to_string)
        .collect())
}

/// Folders of installed dependencies, build output and caches: never source.
/// A safety net for the first commit only (agents keep `.gitignore` after that).
pub(crate) const GENERATED_DIRS: [&str; 22] = [
    "node_modules",
    "bower_components",
    ".venv",
    "venv",
    "__pycache__",
    ".pytest_cache",
    ".mypy_cache",
    ".ruff_cache",
    ".tox",
    "target",
    "dist",
    "build",
    ".next",
    ".nuxt",
    ".svelte-kit",
    ".parcel-cache",
    ".turbo",
    ".gradle",
    ".terraform",
    "coverage",
    ".dart_tool",
    "zig-cache",
];

/// Files that usually hold credentials.
fn looks_secret(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    let example = ["example", "sample", "template", "dist"].iter().any(|w| lower.ends_with(w));
    (lower == ".env" || (lower.starts_with(".env.") && !example))
        || [".pem", ".key", ".p12", ".pfx", ".keystore", ".jks"].iter().any(|e| lower.ends_with(e))
        || ["id_rsa", "id_dsa", "id_ecdsa", "id_ed25519"].iter().any(|k| lower.starts_with(k))
        || matches!(lower.as_str(), ".npmrc" | ".pypirc" | ".netrc" | "credentials.json" | "service-account.json")
        || lower.starts_with("secrets.")
}

/// Bigger than this and git hosts refuse it (GitHub: 100 MB); likely not source.
const HUGE: u64 = 50 * 1024 * 1024;

/// What the first commit of a folder with your files leaves out, as
/// `.gitignore` lines: generated folders (by name, at any depth), files that
/// look like credentials and huge files (by path). Takes (path, size).
pub fn first_commit_ignores(files: &[(String, u64)]) -> Vec<String> {
    let mut out: Vec<String> = vec![];
    let mut add = |line: String| {
        if !out.contains(&line) {
            out.push(line);
        }
    };
    for (path, size) in files {
        let parts: Vec<&str> = path.split('/').collect();
        if let Some(dir) = parts[..parts.len() - 1].iter().find(|p| GENERATED_DIRS.contains(p)) {
            add(format!("{dir}/"));
        } else if looks_secret(parts[parts.len() - 1]) || *size > HUGE {
            add(format!("/{path}"));
        }
    }
    out
}

/// Add what the first commit must leave out to `.gitignore`. Returns the lines added.
fn ignore_before_first_commit(repo: &Path) -> Result<Vec<String>> {
    let files: Vec<(String, u64)> = untracked(repo)?
        .into_iter()
        .map(|p| {
            let size = std::fs::metadata(repo.join(&p)).map(|m| m.len()).unwrap_or(0);
            (p, size)
        })
        .collect();
    let lines = first_commit_ignores(&files);
    if lines.is_empty() {
        return Ok(lines);
    }
    let path = repo.join(".gitignore");
    let mut text = std::fs::read_to_string(&path).unwrap_or_default();
    if !text.is_empty() && !text.ends_with('\n') {
        text.push('\n');
    }
    text.push_str("# Left out of the first commit by Dibber\n");
    for l in &lines {
        text.push_str(l);
        text.push('\n');
    }
    std::fs::write(&path, text)?;
    Ok(lines)
}

fn identity_set(repo: &Path) -> bool {
    ["user.name", "user.email"].iter().all(|k| git(repo, &["config", k]).is_ok_and(|v| !v.trim().is_empty()))
}

/// Commit everything not ignored.
pub fn initial_commit(repo: &Path) -> Result<()> {
    git(repo, &["add", "-A"])?;
    git(repo, &["commit", "-q", "--allow-empty", "-m", "Initial commit"])?;
    Ok(())
}

impl GitSetup {
    /// Is there something to fix now? What stops the work, always. A missing
    /// backup only once there is finished work to lose: on a new project it is
    /// one more thing to read before the first request.
    pub fn needs_fixing<'a>(&self, tickets: impl IntoIterator<Item = &'a Ticket>) -> bool {
        let merged = |t: &Ticket| t.meta.kind != Kind::Request && t.meta.status == Status::Done;
        !self.issues.is_empty() && (!self.code_ready || tickets.into_iter().any(merged))
    }
}

/// Look at the repo, the remote and the code host; decide where merges go.
pub fn detect(repo: &Path, project: &ProjectConfig, host: &dyn CodeHost) -> GitSetup {
    let base = &project.base_branch;
    let remote = &project.github.remote;
    let mut issues = vec![];
    let blocked = |issues: Vec<Issue>, summary: &str| GitSetup {
        code_ready: false,
        merge: MergeMode::Local,
        summary: summary.into(),
        issues,
    };

    // 1. A repo of its own, with a first commit, a base branch, and a name to commit as.
    if git_raw(repo, &["--version"]).is_err() {
        issues.push(issue(
            "Git isn't installed (or isn't on PATH). Agents keep their work in git.",
            &["Install git from https://git-scm.com/downloads", "Restart Dibber"],
        ));
        return blocked(issues, "Waiting for git");
    }
    match toplevel(repo) {
        None => {
            issues.push(issue("This folder isn't a git repository yet.", &["Run `git init` in the project folder"]))
        }
        Some(top) if !same_dir(&top, repo) => issues.push(issue(
            format!("This folder is inside another git repository ({}).", top.display()),
            &["Run `git init` in the project folder to give it its own repository"],
        )),
        Some(_) => {}
    }
    if !issues.is_empty() {
        return blocked(issues, "Waiting for git");
    }
    if !identity_set(repo) {
        issues.push(issue(
            "Git doesn't know who you are, so nothing can be committed.",
            &[
                "Run `git config --global user.name \"Your Name\"`",
                "Run `git config --global user.email \"you@example.com\"`",
            ],
        ));
    }
    if !has_commit(repo) {
        issues.push(issue(
            "The project has no first commit yet. Agents work on copies (git worktrees) made from it.",
            &["Nothing to do but the step above: Dibber makes the first commit (leaving secrets, dependencies and \
               build output out) as soon as git knows who you are"],
        ));
    } else if !git::branch_exists(repo, base) {
        let current = git::current_branch(repo).unwrap_or_default();
        issues.push(issue(
            format!("The base branch '{base}' doesn't exist (you're on '{current}')."),
            &[&format!("Set `base_branch = \"{current}\"` in .dibber/project.toml")],
        ));
    }
    if !issues.is_empty() {
        return blocked(issues, "Waiting for git setup");
    }

    // 2. Is there somewhere off this machine that work ends up?
    let local =
        |issues: Vec<Issue>, summary: String| GitSetup { code_ready: true, merge: MergeMode::Local, summary, issues };
    let pr_steps = |first: &[&str]| -> Vec<String> { first.iter().map(|s| s.to_string()).collect() };
    let not_ready = |mut issues: Vec<Issue>, summary: String| {
        // An explicit `github_pr` means "only via PRs": hold code work until fixed.
        if project.merge == MergeMode::GithubPr {
            issues
                .iter_mut()
                .for_each(|i| i.problem.push_str(" Code tickets wait until this is fixed (merge = \"github_pr\")."));
            blocked(issues, "Waiting for GitHub setup")
        } else {
            local(issues, summary)
        }
    };
    let only_here = format!("Merges into local {base}");

    let Ok(url) = git(repo, &["remote", "get-url", remote]) else {
        if project.merge == MergeMode::Local {
            return local(
                vec![issue(
                    "Work is only committed on this computer: there's no remote to back it up.",
                    &[
                        "Create an empty repository on GitHub (or anywhere)",
                        &format!("Run `git remote add {remote} <its URL>`"),
                        &format!("Run `git push -u {remote} {base}`"),
                    ],
                )],
                only_here,
            );
        }
        return not_ready(
            vec![Issue {
                problem: "Work is only committed on this computer: there's no remote, so no pull requests.".into(),
                steps: pr_steps(&[
                    "Create an empty repository on GitHub",
                    &format!("Run `git remote add {remote} <its URL>`"),
                    &format!("Run `git push -u {remote} {base}`"),
                    "Install the GitHub CLI (https://cli.github.com) and run `gh auth login`",
                ]),
            }],
            only_here,
        );
    };
    let url = url.trim().to_string();

    match git_raw(repo, &["ls-remote", "--heads", remote, base]) {
        Ok((true, out, _)) if out.trim().is_empty() => {
            return not_ready(
                vec![issue(
                    format!("'{base}' hasn't been pushed to {remote} yet, so nothing is backed up."),
                    &[&format!("Run `git push -u {remote} {base}`")],
                )],
                only_here,
            );
        }
        Ok((true, _, _)) => {}
        failed => {
            let err = match failed {
                Ok((_, _, stderr)) => stderr.trim().to_string(),
                Err(e) => format!("{e:#}"),
            };
            return not_ready(
                vec![issue(
                    format!("Couldn't reach {remote} ({url}): {err}"),
                    &[&format!("Check your network and credentials with `git fetch {remote}`")],
                )],
                format!("Merges into local {base} until {remote} is reachable"),
            );
        }
    }

    // Code on local base that the remote doesn't have yet (ticket files don't count).
    let _ = git::fetch(repo, remote, base);
    let range = format!("{remote}/{base}..{base}");
    let exclude = format!(":(exclude){DIBBER_DIR}");
    let ahead = git(repo, &["rev-list", "--count", &range, "--", ".", &exclude])
        .ok()
        .and_then(|n| n.trim().parse::<u32>().ok())
        .unwrap_or(0);
    if ahead > 0 {
        return not_ready(
            vec![issue(
                format!("{ahead} commit(s) with code on your local '{base}' aren't on {remote} yet."),
                &[&format!("Run `git push {remote} {base}`")],
            )],
            format!("Merges into local {base}. Push it to back the work up"),
        );
    }

    if project.merge == MergeMode::Local {
        return local(vec![], format!("Merges into local {base}. Push it to {remote} to share"));
    }
    if let Err(why) = host.ready(repo, &url) {
        return not_ready(
            vec![issue(
                format!("Can't open pull requests yet: {why}"),
                &["Install the GitHub CLI from https://cli.github.com", "Run `gh auth login`"],
            )],
            format!("Merges into local {base}. Push it to {remote} to share"),
        );
    }
    GitSetup {
        code_ready: true,
        merge: MergeMode::GithubPr,
        summary: format!("Merges open pull requests on {remote}"),
        issues: vec![],
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::git::testutil::temp_repo;
    use crate::github::{NewPr, PrState};

    struct Host(bool);
    impl CodeHost for Host {
        fn ready(&self, _: &Path, _: &str) -> std::result::Result<(), String> {
            if self.0 { Ok(()) } else { Err("gh isn't logged in".into()) }
        }
        fn open_pr(&self, _: &Path, _: &NewPr) -> Result<String> {
            unreachable!()
        }
        fn pr_state(&self, _: &Path, _: &str) -> Result<PrState> {
            unreachable!()
        }
    }

    fn empty_dir(name: &str) -> std::path::PathBuf {
        let d = std::env::temp_dir().join(format!("dibber-setup-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    fn with_identity(repo: &Path) {
        git(repo, &["config", "user.email", "dibber@example.invalid"]).unwrap();
        git(repo, &["config", "user.name", "Dibber Test"]).unwrap();
    }

    #[test]
    fn a_missing_backup_is_only_worth_saying_once_there_is_work_to_lose() {
        let no_remote = GitSetup {
            code_ready: true,
            merge: MergeMode::Local,
            summary: String::new(),
            issues: vec![issue("there's no remote", &["add one"])],
        };
        let ticket = |kind, status| Ticket::new("T-001", "t", kind, status);
        assert!(!no_remote.needs_fixing([]));
        assert!(!no_remote.needs_fixing(&[ticket(Kind::Task, Status::Review), ticket(Kind::Request, Status::Done)]));
        assert!(no_remote.needs_fixing(&[ticket(Kind::Task, Status::Done)]));
        let no_git = GitSetup { code_ready: false, ..no_remote.clone() };
        assert!(no_git.needs_fixing([]), "nothing can be built until this is fixed");
        let fine = GitSetup { issues: vec![], ..no_remote };
        assert!(!fine.needs_fixing(&[ticket(Kind::Task, Status::Done)]));
    }

    #[test]
    fn brand_new_folder_is_ready_to_go() {
        let dir = empty_dir("new");
        // Identity comes from the user's global config in real life; set it per repo here.
        git(&dir, &["init", "-q", "-b", "main"]).unwrap();
        with_identity(&dir);
        crate::config::init_project(&dir).unwrap();
        let note = bootstrap(&dir, "main").unwrap().unwrap();
        assert!(note.contains("first commit"), "{note}");

        let s = detect(&dir, &ProjectConfig::default(), &Host(true));
        assert!(s.code_ready);
        assert_eq!(s.merge, MergeMode::Local);
        assert!(s.issues[0].problem.contains("only committed on this computer"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn existing_files_get_a_first_commit_without_secrets_or_build_output() {
        let dir = empty_dir("files");
        git(&dir, &["init", "-q", "-b", "main"]).unwrap();
        with_identity(&dir);
        std::fs::write(dir.join("app.js"), "x").unwrap();
        std::fs::write(dir.join(".env"), "SECRET=1").unwrap();
        std::fs::write(dir.join(".env.example"), "SECRET=").unwrap();
        std::fs::create_dir_all(dir.join("node_modules/left-pad")).unwrap();
        std::fs::write(dir.join("node_modules/left-pad/index.js"), "x").unwrap();
        std::fs::write(dir.join(".gitignore"), "*.log").unwrap();
        let note = bootstrap(&dir, "main").unwrap().unwrap();
        assert!(note.contains("first commit") && note.contains("node_modules/") && note.contains("/.env"), "{note}");
        let committed = git(&dir, &["ls-files"]).unwrap();
        let committed: Vec<&str> = committed.lines().collect();
        assert_eq!(committed, [".env.example", ".gitignore", "app.js"], "secrets and dependencies stay out");
        let ignore = std::fs::read_to_string(dir.join(".gitignore")).unwrap();
        assert!(
            ignore.starts_with(
                "*.log
# Left out of the first commit by Dibber
"
            ),
            "{ignore}"
        );
        assert!(detect(&dir, &ProjectConfig::default(), &Host(true)).code_ready);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn the_first_commit_leaves_out_generated_folders_secrets_and_huge_files() {
        let f = |p: &str, size: u64| (p.to_string(), size);
        let got = first_commit_ignores(&[
            f("src/main.rs", 10),
            f("target/debug/app", 10),
            f("web/node_modules/a/index.js", 10),
            f("web/node_modules/b/index.js", 10),
            f("config/.env.production", 10),
            f("config/.env.sample", 10),
            f("keys/server.pem", 10),
            f("data/dump.sql", HUGE + 1),
            f("README.md", 10),
        ]);
        assert_eq!(got, ["target/", "node_modules/", "/config/.env.production", "/keys/server.pem", "/data/dump.sql"]);
        assert!(first_commit_ignores(&[f("index.html", 1), f("src/build.rs", 1)]).is_empty());
    }

    #[test]
    fn auto_mode_uses_prs_only_once_everything_is_pushed() {
        let repo = temp_repo("setup-auto");
        let remote = empty_dir("auto-remote");
        git(&repo, &["init", "-q", "--bare", "-b", "main", &remote.to_string_lossy()]).unwrap();
        git(&repo, &["remote", "add", "origin", &remote.to_string_lossy()]).unwrap();
        let p = ProjectConfig::default();
        assert_eq!(p.merge, MergeMode::Auto);

        let s = detect(&repo, &p, &Host(true));
        assert_eq!(s.merge, MergeMode::Local);
        assert!(s.issues[0].steps[0].contains("git push -u origin main"), "{:?}", s.issues);

        git(&repo, &["push", "-q", "-u", "origin", "main"]).unwrap();
        // gh not logged in: still local, with the steps to fix it.
        let s = detect(&repo, &p, &Host(false));
        assert_eq!(s.merge, MergeMode::Local);
        assert!(s.issues[0].steps.iter().any(|x| x.contains("gh auth login")));
        assert_eq!(detect(&repo, &p, &Host(true)).merge, MergeMode::GithubPr);

        // Ticket-only commits don't matter; unpushed code does.
        std::fs::create_dir_all(repo.join(DIBBER_DIR)).unwrap();
        std::fs::write(repo.join(DIBBER_DIR).join("x.md"), "x").unwrap();
        git::commit_path(&repo, DIBBER_DIR, "tickets").unwrap();
        assert_eq!(detect(&repo, &p, &Host(true)).merge, MergeMode::GithubPr);
        std::fs::write(repo.join("code.txt"), "x").unwrap();
        git::commit_all(&repo, "code").unwrap();
        let s = detect(&repo, &p, &Host(true));
        assert_eq!(s.merge, MergeMode::Local);
        assert!(s.issues[0].problem.contains("1 commit(s)"), "{:?}", s.issues);

        // An explicit github_pr holds code work instead of merging locally.
        let strict = ProjectConfig { merge: MergeMode::GithubPr, ..ProjectConfig::default() };
        assert!(!detect(&repo, &strict, &Host(true)).code_ready);
        let _ = std::fs::remove_dir_all(&repo);
        let _ = std::fs::remove_dir_all(&remote);
    }
}
