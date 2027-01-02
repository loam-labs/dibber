//! Thin wrappers over the `git` CLI. Shelling out keeps this readable and
//! means Dibber behaves exactly like git does in your terminal.
//!
//! The orchestrator thread is the only one that calls these on the main
//! checkout and on refs it owns (board commits, merges, ticket branches
//! between runs), so those never race each other. Agents may run git in their
//! own worktree via `run_command`, which only touches that worktree's branch;
//! git's own locks cover the shared object store. `export_tree` only reads
//! the repo (workers use it for "before" screenshots).

use std::collections::HashSet;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};

use crate::config::DIBBER_DIR;

/// Run git in `dir`; Ok(stdout) on success, Err(stderr) otherwise.
pub fn git(dir: &Path, args: &[&str]) -> Result<String> {
    let (ok, out, err) = git_raw(dir, args)?;
    if !ok {
        bail!("git {} failed: {}", args.join(" "), err.trim());
    }
    Ok(out)
}

/// Run git and return (success, stdout, stderr) without failing.
pub fn git_raw(dir: &Path, args: &[&str]) -> Result<(bool, String, String)> {
    git_with_index(dir, args, None)
}

/// `git` with `GIT_INDEX_FILE` pointing at a scratch index, so plumbing can
/// build trees without touching the checkout's real index.
fn git_with_index(dir: &Path, args: &[&str], index: Option<&Path>) -> Result<(bool, String, String)> {
    let mut cmd = crate::proc::command("git");
    if let Some(index) = index {
        cmd.env("GIT_INDEX_FILE", index);
    }
    let out = cmd.args(args).current_dir(dir).output().context("running git (is it installed and on PATH?)")?;
    Ok((
        out.status.success(),
        String::from_utf8_lossy(&out.stdout).to_string(),
        String::from_utf8_lossy(&out.stderr).to_string(),
    ))
}

/// The branch checked out in `repo`.
pub fn current_branch(repo: &Path) -> Result<String> {
    Ok(git(repo, &["rev-parse", "--abbrev-ref", "HEAD"])?.trim().to_string())
}

/// Does `branch` exist in `repo`?
pub fn branch_exists(repo: &Path, branch: &str) -> bool {
    git_raw(repo, &["rev-parse", "--verify", "--quiet", &format!("refs/heads/{branch}")])
        .map(|(ok, _, _)| ok)
        .unwrap_or(false)
}

/// True if `ancestor` is already part of `rev`'s history (e.g. the branch
/// has everything the base has).
pub fn is_ancestor(repo: &Path, ancestor: &str, rev: &str) -> bool {
    git_raw(repo, &["merge-base", "--is-ancestor", ancestor, rev]).map(|(ok, _, _)| ok).unwrap_or(false)
}

/// Did `base` change anything outside `except` (e.g. `.dibber`) since
/// `branch` forked from it? Ticket commits alone don't count as new code.
pub fn base_moved(repo: &Path, base: &str, branch: &str, except: &str) -> bool {
    if is_ancestor(repo, base, branch) {
        return false;
    }
    let Ok(fork) = git(repo, &["merge-base", base, branch]) else { return true };
    let exclude = format!(":(exclude){except}");
    git_raw(repo, &["diff", "--quiet", fork.trim(), base, "--", ".", &exclude])
        .map(|(same, _, _)| !same)
        .unwrap_or(true)
}

/// One change that reached the base branch: its subject line and its files.
#[derive(Clone, PartialEq, Debug)]
pub struct Landed {
    pub subject: String,
    pub files: Vec<String>,
}

/// Where `branch` first left `base`, however often `base` was merged into it since.
pub fn first_fork(repo: &Path, base: &str, branch: &str) -> Option<String> {
    let own = git(repo, &["rev-list", "--first-parent", "--reverse", &format!("{base}..{branch}")]).ok()?;
    let parent = git(repo, &["rev-parse", "--verify", &format!("{}^", own.lines().next()?)]).ok()?;
    Some(parent.trim().to_string())
}

/// What landed on `base` after `from`, oldest first, leaving out changes
/// that are only under `except`.
pub fn landed(repo: &Path, from: &str, base: &str, except: &str) -> Result<Vec<Landed>> {
    let (range, exclude) = (format!("{from}..{base}"), format!(":(exclude){except}"));
    let args = ["log", "--first-parent", "-m", "--reverse", "--name-only", "--format=%x00%s", &range, "--", "."];
    let out = git(repo, &[&args[..], &[exclude.as_str()]].concat())?;
    Ok(out
        .split('\0')
        .filter_map(|one| {
            let mut lines = one.lines().map(|l| l.trim().trim_matches('"')).filter(|l| !l.is_empty());
            Some(Landed { subject: lines.next()?.to_string(), files: lines.map(str::to_string).collect() })
        })
        .collect())
}

/// The files outside `except` that would conflict if `branch` merged into
/// `base`. Tried without a checkout. Empty when it would merge, and when git
/// can't tell: `merge-tree --write-tree` needs git 2.38.
pub fn conflicts(repo: &Path, base: &str, branch: &str, except: &str) -> Vec<String> {
    let args = ["merge-tree", "--write-tree", "--name-only", "--no-messages", "-z", base, branch];
    match git_raw(repo, &args) {
        // The tree it made comes first. A failure other than a conflict prints none.
        Ok((false, out, _)) => out
            .split('\0')
            .skip(1)
            .filter(|f| !f.is_empty() && !f.starts_with(&format!("{except}/")))
            .map(str::to_string)
            .collect(),
        _ => vec![],
    }
}

/// The commit a local branch points at (full sha), if the branch exists.
pub fn branch_head(repo: &Path, branch: &str) -> Option<String> {
    git(repo, &["rev-parse", "--verify", "--quiet", &format!("refs/heads/{branch}")]).ok().map(|s| s.trim().to_string())
}

/// True if `rev` names a commit (branch, remote branch, sha...).
pub fn ref_exists(repo: &Path, rev: &str) -> bool {
    git_raw(repo, &["rev-parse", "--verify", "--quiet", &format!("{rev}^{{commit}}")])
        .map(|(ok, _, _)| ok)
        .unwrap_or(false)
}

/// The ticket files on `rev` (e.g. `origin/main`): (id, file name). Empty
/// when `rev` doesn't exist or has no board.
pub fn ticket_files_at(repo: &Path, rev: &str) -> Vec<(String, String)> {
    let Ok(out) = git(repo, &["ls-tree", "--name-only", rev, "--", ".dibber/tickets/"]) else {
        return vec![];
    };
    out.lines()
        .filter_map(|line| {
            let name = line.rsplit('/').next()?.to_string();
            let id = ticket_id_of(&name)?;
            Some((id, name))
        })
        .collect()
}

/// `T-012` from `T-012-upvotes.md`.
fn ticket_id_of(file: &str) -> Option<String> {
    let mut parts = file.splitn(3, '-');
    let (prefix, num) = (parts.next()?, parts.next()?.trim_end_matches(".md"));
    let ok = !prefix.is_empty()
        && prefix.chars().all(|c| c.is_ascii_uppercase())
        && !num.is_empty()
        && num.chars().all(|c| c.is_ascii_digit());
    ok.then(|| format!("{prefix}-{num}"))
}

/// Update `<remote>/<branch>` from the remote.
pub fn fetch(repo: &Path, remote: &str, branch: &str) -> Result<()> {
    git(repo, &["fetch", "-q", remote, branch]).map(|_| ())
}

/// Push a ticket branch. `--force-with-lease` because a coder may have
/// rebased it to fix conflicts; it still refuses to clobber someone else's push.
pub fn push_branch(repo: &Path, remote: &str, branch: &str) -> Result<()> {
    let spec = format!("refs/heads/{branch}:refs/heads/{branch}");
    git(repo, &["push", "-q", "--force-with-lease", remote, &spec]).map(|_| ())
}

/// Bring `upstream` (e.g. `origin/main`) into the current branch: fast-forward
/// when possible, else a merge commit. On conflict it aborts and returns the text.
pub fn merge_upstream(repo: &Path, upstream: &str) -> Result<std::result::Result<(), String>> {
    let (ok, out, err) = git_raw(repo, &["merge", "--no-edit", upstream])?;
    if ok {
        return Ok(Ok(()));
    }
    let _ = git_raw(repo, &["merge", "--abort"]);
    Ok(Err(format!(
        "{out}
{err}"
    )
    .trim()
    .to_string()))
}

/// Make sure `path` is a worktree with `branch` checked out, creating the
/// branch from `base` (a branch or ref like `origin/main`) if needed.
/// Idempotent: re-runs reuse the worktree.
pub fn ensure_worktree(repo: &Path, path: &Path, branch: &str, base: &str) -> Result<()> {
    if path.join(".git").exists() {
        if is_worktree_of(repo, path) {
            return Ok(());
        }
        // Left over from an earlier repo at this path (re-initialised, re-cloned):
        // its `.git` points at a registration that no longer exists, so git
        // fails in it and the files in it aren't this repo's. Start fresh.
        std::fs::remove_dir_all(path).with_context(|| format!("removing stale worktree folder {}", path.display()))?;
    } else if path.read_dir().is_ok_and(|mut d| d.next().is_some()) {
        // What a half-finished removal leaves: files but no `.git`. `worktree
        // add` refuses a non-empty folder, and nothing in it is worth keeping.
        remove_dir_retrying(path)?;
    }
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let p = path.to_string_lossy();
    // A stale registration (folder deleted by hand) would block `worktree add`.
    let _ = git_raw(repo, &["worktree", "prune"]);
    if branch_exists(repo, branch) {
        git(repo, &["worktree", "add", &p, branch])?;
    } else {
        if !ref_exists(repo, base) {
            bail!("base '{base}' does not exist yet: make an initial commit (and push it, for a remote base) first");
        }
        git(repo, &["worktree", "add", "-b", branch, &p, base])?;
    }
    Ok(())
}

/// Check `rev` out detached in a worktree at `path` (reusing an earlier one),
/// so it is always at the newest `rev` (used to run the checks on the
/// base branch without touching anyone's checkout). Returns the short commit.
pub fn detached_worktree(repo: &Path, path: &Path, rev: &str) -> Result<String> {
    // Reuse it when it's there: ignored files (installed dependencies, build
    // caches) survive, so the checks don't start from nothing every time.
    if is_worktree_of(repo, path)
        && git(path, &["checkout", "--force", "--detach", rev]).is_ok()
        && git(path, &["clean", "-fd"]).is_ok()
    {
        return Ok(git(path, &["rev-parse", "--short=12", "HEAD"])?.trim().to_string());
    }
    remove_worktree(repo, path, "dibber/_none")?;
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    git(repo, &["worktree", "add", "--detach", &path.to_string_lossy(), rev])?;
    Ok(git(path, &["rev-parse", "--short=12", "HEAD"])?.trim().to_string())
}

/// True if `path` is a working checkout that shares `repo`'s git directory.
fn is_worktree_of(repo: &Path, path: &Path) -> bool {
    let common = |dir: &Path| -> Option<PathBuf> {
        let (ok, out, _) = git_raw(dir, &["rev-parse", "--path-format=absolute", "--git-common-dir"]).ok()?;
        if !ok {
            return None;
        }
        std::fs::canonicalize(out.trim()).ok()
    };
    matches!((common(repo), common(path)), (Some(a), Some(b)) if a == b)
}

/// Remove a ticket's worktree and delete its branch. Idempotent, and finishes
/// what an earlier attempt left half done (files gone but the folder locked,
/// `.git` pointer gone but git's registration still there).
pub fn remove_worktree(repo: &Path, path: &Path, branch: &str) -> Result<()> {
    if path.join(".git").exists() {
        // Errors are fine: whatever it couldn't delete is removed below.
        let _ = git_raw(repo, &["worktree", "remove", "--force", &path.to_string_lossy()]);
    }
    remove_dir_retrying(path)?;
    let _ = git_raw(repo, &["worktree", "prune"]);
    if branch_exists(repo, branch) {
        git(repo, &["branch", "-D", branch])?;
    }
    Ok(())
}

/// Delete a folder, retrying briefly: on Windows a virus scanner or indexer
/// can hold a file for a moment. A folder that stays locked is almost always
/// a process still running in it.
fn remove_dir_retrying(path: &Path) -> Result<()> {
    let mut last = None;
    for attempt in 0..5 {
        if !path.exists() {
            return Ok(());
        }
        if attempt > 0 {
            std::thread::sleep(std::time::Duration::from_millis(300));
        }
        match std::fs::remove_dir_all(path) {
            Ok(()) => return Ok(()),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
            Err(e) => last = Some(e),
        }
    }
    match last {
        Some(e) => {
            let held = crate::holders::describe(&crate::holders::holders(path));
            let who = if held.is_empty() {
                "a process is probably still running in it (a dev server, a test runner)".to_string()
            } else {
                held
            };
            Err(e).with_context(|| {
                format!("couldn't delete {}: {who}; stop it and Dibber will finish the cleanup", path.display())
            })
        }
        None => Ok(()),
    }
}

/// Stage and commit everything in `dir`. Returns false if there was nothing to commit.
pub fn commit_all(dir: &Path, message: &str) -> Result<bool> {
    git(dir, &["add", "-A"])?;
    let (clean, _, _) = git_raw(dir, &["diff", "--cached", "--quiet"])?;
    if clean {
        return Ok(false);
    }
    git(dir, &["commit", "-q", "-m", message])?;
    Ok(true)
}

/// Commit a ticket's work on its branch: everything except `.dibber/`.
///
/// `.dibber/` is Dibber's own bookkeeping, and only the orchestrator writes it,
/// on the base branch. A project tool can rewrite those files in the worktree
/// (a formatter run over the whole repo does), and a copy of them on the branch
/// conflicts with the base branch's next status commit. Whatever a tool did to
/// them is put back, so the worktree stays clean and the base can merge in.
///
/// A merge Dibber started in the worktree (`merge_into_worktree` leaves a
/// conflict open for the coder to edit) is finished here with its own message:
/// the coder never needs git, which a container with only the files lacks.
pub fn commit_work(dir: &Path, message: &str) -> Result<bool> {
    commit_branch(dir, message, false)
}

/// The same for the ticket that repairs the base branch. A lockfile that every
/// install re-indents is one of the things it repairs, so there the new
/// whitespace is the fix and stays.
pub fn commit_trunk_fix(dir: &Path, message: &str) -> Result<bool> {
    commit_branch(dir, message, true)
}

fn commit_branch(dir: &Path, message: &str, keep_lockfiles: bool) -> Result<bool> {
    git(dir, &["add", "-A", "--", ".", &format!(":(exclude){DIBBER_DIR}")])?;
    // Not `restore --staged`: during a merge the index holds the base's changes.
    let _ = git_raw(dir, &["checkout", "-q", "--", DIBBER_DIR]);
    if merge_in_progress(dir) {
        git(dir, &["commit", "-q", "--no-edit"])?;
        return Ok(true);
    }
    if !keep_lockfiles {
        restore_reformatted_lockfiles(dir);
    }
    let (clean, _, _) = git_raw(dir, &["diff", "--cached", "--quiet"])?;
    if clean {
        return Ok(false);
    }
    git(dir, &["commit", "-q", "-m", message])?;
    Ok(true)
}

/// A lockfile is written by its package manager, never by hand. A formatter
/// run over the whole repo can still re-indent one, which turns a small
/// change into a diff of thousands of lines with no meaning. A staged
/// lockfile whose only change is whitespace is put back as it was.
fn restore_reformatted_lockfiles(dir: &Path) {
    let Ok(staged) = git(dir, &["diff", "--cached", "--name-only", "--diff-filter=M"]) else { return };
    for path in staged.lines().filter(|p| is_lockfile(p)) {
        let (whitespace_only, _, _) =
            git_raw(dir, &["diff", "--cached", "--quiet", "--ignore-all-space", "--ignore-blank-lines", "--", path])
                .unwrap_or((false, String::new(), String::new()));
        if whitespace_only {
            let _ = git_raw(dir, &["restore", "--staged", "--worktree", "--source=HEAD", "--", path]);
        }
    }
}

/// Files a package manager writes: `Cargo.lock`, `package-lock.json`,
/// `pnpm-lock.yaml`, `packages.lock.json`, `go.sum` and the like.
pub(crate) fn is_lockfile(path: &str) -> bool {
    let name = path.rsplit('/').next().unwrap_or(path).to_ascii_lowercase();
    name.ends_with(".lock")
        || name.contains("-lock.")
        || name.contains(".lock.")
        || matches!(name.as_str(), "go.sum" | "npm-shrinkwrap.json")
}

/// Is a merge started and not yet committed in `dir`?
pub fn merge_in_progress(dir: &Path) -> bool {
    git(dir, &["rev-parse", "--git-path", "MERGE_HEAD"]).is_ok_and(|p| dir.join(p.trim()).exists())
}

/// Commit only changes under `pathspec`, leaving anything else you have staged alone.
pub fn commit_path(repo: &Path, pathspec: &str, message: &str) -> Result<bool> {
    git(repo, &["add", "-A", "--", pathspec])?;
    let (clean, _, _) = git_raw(repo, &["diff", "--cached", "--quiet", "--", pathspec])?;
    if clean {
        return Ok(false);
    }
    git(repo, &["commit", "-q", "-m", message, "--", pathspec])?;
    Ok(true)
}

/// Changes on `branch` since it forked from `base`.
pub fn diff(repo: &Path, base: &str, branch: &str) -> Result<String> {
    git(repo, &["diff", &format!("{base}...{branch}")])
}

/// A unified diff with each kept or added line prefixed by its line number
/// in the new file, so a reviewer can cite `file:line` exactly (removed lines
/// get no number). Headers pass through unchanged.
pub fn number_diff(diff: &str) -> String {
    let mut out = String::with_capacity(diff.len() + diff.len() / 4);
    let mut line_no = 0u32;
    let mut in_hunk = false;
    for l in diff.lines() {
        if l.starts_with("diff --git ") {
            in_hunk = false;
        } else if let Some(rest) = l.strip_prefix("@@ ") {
            // "@@ -a,b +c,d @@ context": the new side starts at c.
            line_no = rest
                .split_whitespace()
                .find_map(|p| p.strip_prefix('+'))
                .and_then(|p| p.split(',').next()?.parse().ok())
                .unwrap_or(1);
            in_hunk = true;
            out.push_str(l);
            out.push('\n');
            continue;
        }
        if !in_hunk {
            out.push_str(l);
            out.push('\n');
        } else if l.starts_with('-') || l.starts_with('\\') {
            out.push_str(&format!("      {l}\n"));
        } else {
            out.push_str(&format!("{line_no:>5} {l}\n"));
            line_no += 1;
        }
    }
    out
}

/// Fit a diff into `max` bytes by leaving out whole files, largest first,
/// instead of cutting one off mid-hunk. Left-out files are named at the end.
pub fn fit_diff(diff: &str, max: usize) -> String {
    if diff.len() <= max {
        return diff.to_string();
    }
    let mut files: Vec<&str> = vec![];
    let mut start = 0;
    for (i, _) in diff.match_indices("diff --git ") {
        if i > start && diff.as_bytes()[i - 1] == b'\n' {
            files.push(&diff[start..i]);
            start = i;
        }
    }
    files.push(&diff[start..]);
    let name = |f: &str| f.lines().next().and_then(|l| l.rsplit(" b/").next()).unwrap_or("?").to_string();
    let mut order: Vec<usize> = (0..files.len()).collect();
    order.sort_by_key(|&i| std::cmp::Reverse(files[i].len()));
    let mut dropped = vec![false; files.len()];
    let mut total = diff.len();
    for i in order {
        // Leave room for the note naming what was left out.
        let note = 200 + 80 * dropped.iter().filter(|d| **d).count();
        if total + note <= max {
            break;
        }
        dropped[i] = true;
        total -= files[i].len();
    }
    let mut out: String = files.iter().zip(&dropped).filter(|(_, d)| !**d).map(|(f, _)| *f).collect();
    let left_out: Vec<String> = files
        .iter()
        .zip(&dropped)
        .filter(|(_, d)| **d)
        .map(|(f, _)| format!("- {} ({} lines of diff)", name(f), f.lines().count()))
        .collect();
    if !left_out.is_empty() {
        out.push_str(&format!(
            "\n(Left out to fit: read these with read_file or `git diff` if they matter.)\n{}\n",
            left_out.join("\n")
        ));
    }
    crate::tools::truncate(&out, max)
}

/// The branch's "files changed" overview: one line per file with +/- counts.
pub fn diff_stat(repo: &Path, base: &str, branch: &str) -> Result<String> {
    git(repo, &["diff", "--stat=120", &format!("{base}...{branch}")])
}

/// The paths a branch changes since it forked from `base`.
pub fn changed_files(repo: &Path, base: &str, branch: &str) -> Result<Vec<String>> {
    Ok(git(repo, &["diff", "--name-only", &format!("{base}...{branch}")])?
        .lines()
        .map(|l| l.trim().trim_matches('"').to_string())
        .filter(|l| !l.is_empty())
        .collect())
}

/// Lines a branch adds plus removes since it forked from `base` (binary files count 0).
pub fn lines_changed(repo: &Path, base: &str, branch: &str) -> Result<usize> {
    Ok(git(repo, &["diff", "--numstat", &format!("{base}...{branch}")])?
        .lines()
        .flat_map(|l| l.split('\t').take(2).filter_map(|n| n.parse::<usize>().ok()))
        .sum())
}

/// The paths a branch deletes since it forked from `base`.
pub fn deleted_files(repo: &Path, base: &str, branch: &str) -> Result<Vec<String>> {
    Ok(git(repo, &["diff", "--name-only", "--diff-filter=D", &format!("{base}...{branch}")])?
        .lines()
        .map(|l| l.trim().trim_matches('"').to_string())
        .filter(|l| !l.is_empty())
        .collect())
}

/// Uncommitted changes in the checkout, ignoring paths under `except`.
pub fn dirty_files(repo: &Path, except: &str) -> Result<Vec<String>> {
    Ok(git(repo, &["status", "--porcelain"])?
        .lines()
        .filter_map(|l| l.get(3..))
        .map(|p| p.trim_matches('"').to_string())
        .filter(|p| !p.starts_with(except))
        .collect())
}

/// Committed files that differ in `dir` now (untracked files don't count),
/// ignoring paths under `except`.
pub fn modified_tracked(dir: &Path, except: &str) -> Result<Vec<String>> {
    let status = git(dir, &["status", "--porcelain=v1", "-z", "--untracked-files=no"])?;
    let mut out = vec![];
    let mut entries = status.split('\0').filter(|e| e.len() > 3);
    while let Some(e) = entries.next() {
        if matches!(e.as_bytes()[0], b'R' | b'C') {
            entries.next();
        }
        if !e[3..].starts_with(except) {
            out.push(e[3..].to_string());
        }
    }
    Ok(out)
}

/// What a merge into the checkout at `repo` would run into: the checkout's
/// own state, not the code.
#[derive(Debug, Default, PartialEq)]
pub struct CheckoutState {
    /// Local edits that already match what the merge brings in. They were put
    /// back to the committed copy, which loses nothing: the merge writes the
    /// same content again.
    pub cleaned: Vec<String>,
    /// Local edits the merge would overwrite, staged changes (git won't merge
    /// over those), or the checkout being on another branch.
    pub blockers: Vec<String>,
}

/// Get the checkout at `repo` ready to merge `branch` into, without losing
/// anything in it. Edits to files the branch doesn't change stay where they
/// are: git merges around them. An edit to a file the branch changes is
/// harmless when the file already holds exactly what the merge will write
/// (the base hasn't touched it since the branch forked, and the edit equals
/// the branch's copy): it is put back and the merge writes it again. Any
/// other edit there, and anything staged, blocks. Paths under `except` are
/// Dibber's own and committed before merging, so they are left alone.
pub fn prepare_checkout(repo: &Path, base: &str, branch: &str, except: &str) -> Result<CheckoutState> {
    let mut state = CheckoutState::default();
    let current = current_branch(repo)?;
    if current != base {
        state.blockers.push(format!("your checkout is on '{current}', not '{base}'"));
        return Ok(state);
    }
    let status = git(repo, &["status", "--porcelain=v1", "-z", "--untracked-files=all"])?;
    let mut entries = status.split('\0').filter(|e| e.len() > 3);
    let mut dirty: Vec<(char, String)> = vec![];
    while let Some(e) = entries.next() {
        let staged = e.as_bytes()[0] as char;
        let path = e[3..].to_string();
        if matches!(staged, 'R' | 'C') {
            entries.next(); // the path it was renamed or copied from
        }
        if !path.starts_with(except) {
            dirty.push((staged, path));
        }
    }
    if dirty.is_empty() {
        return Ok(state);
    }
    let touched: HashSet<String> = changed_files(repo, "HEAD", branch)?.into_iter().collect();
    let fork = git(repo, &["merge-base", "HEAD", branch])?.trim().to_string();
    let blob = |rev: &str, path: &str| -> Option<String> {
        let (ok, out, _) = git_raw(repo, &["rev-parse", "--verify", "--quiet", &format!("{rev}:{path}")]).ok()?;
        ok.then(|| out.trim().to_string())
    };
    for (staged, path) in dirty {
        if !matches!(staged, ' ' | '?') {
            state.blockers.push(format!("{path} is staged"));
            continue;
        }
        if !touched.contains(&path) {
            continue;
        }
        let file = repo.join(&path);
        let have =
            if file.is_file() { Some(git(repo, &["hash-object", "--", &path])?.trim().to_string()) } else { None };
        let lossless = blob("HEAD", &path) == blob(&fork, &path) && have == blob(branch, &path);
        if !lossless {
            state.blockers.push(format!("{path} has edits the merge would overwrite"));
        } else if staged == '?' {
            std::fs::remove_file(&file).with_context(|| format!("removing {path}"))?;
            state.cleaned.push(path);
        } else {
            git(repo, &["checkout", "HEAD", "--", &path])?;
            state.cleaned.push(path);
        }
    }
    Ok(state)
}

/// Did git refuse to merge because of the checkout's local files (rather than
/// a conflict in the code)?
pub fn refused_for_local_files(git_output: &str) -> bool {
    [
        "would be overwritten by merge",
        "Your local changes to the following files",
        "untracked working tree files would be",
        "commit your changes or stash them",
    ]
    .iter()
    .any(|m| git_output.contains(m))
}

/// Files with unresolved conflicts in `dir`.
fn unmerged(dir: &Path) -> Vec<String> {
    git(dir, &["diff", "--name-only", "--diff-filter=U"]).unwrap_or_default().lines().map(str::to_string).collect()
}

/// Is every one of these files Dibber's own bookkeeping (and is there one)?
fn only_state_files(files: &[String]) -> bool {
    let prefix = format!("{DIBBER_DIR}/");
    !files.is_empty() && files.iter().all(|f| f.starts_with(&prefix))
}

/// Bring `rev` (the base branch) into the branch checked out in `worktree`,
/// with a merge commit. Ok(Ok(true)) merged, Ok(Ok(false)) already up to date,
/// Ok(Err(files)) conflicted in these files.
///
/// A conflict is left open: the files hold conflict markers and the merge is
/// in progress, for the coder to resolve by editing files. Git stays on this
/// side: the coder's container has the files, not the history. `commit_work`
/// finishes the merge when the coder submits.
///
/// `.dibber/` is the base branch's: a conflict in those files is settled by
/// taking the base's copy, and a branch that carries changes to them (from
/// before they were kept off ticket branches) has them reset to the base's.
pub fn merge_into_worktree(worktree: &Path, rev: &str) -> Result<std::result::Result<bool, Vec<String>>> {
    let before = git(worktree, &["rev-parse", "HEAD"])?;
    let (ok, out, err) = git_raw(worktree, &["merge", "--no-edit", rev])?;
    if !ok {
        let files = unmerged(worktree);
        if files.is_empty() {
            let _ = git_raw(worktree, &["merge", "--abort"]);
            bail!("git merge {rev} failed: {}", format!("{out}\n{err}").trim());
        }
        if files.iter().any(|f| f.starts_with(&format!("{DIBBER_DIR}/"))) {
            git(worktree, &["checkout", rev, "--", DIBBER_DIR])?;
        }
        let code = unmerged(worktree);
        if !code.is_empty() {
            return Ok(Err(code));
        }
        git(worktree, &["commit", "-q", "--no-edit"])?;
    }
    let (same, _, _) = git_raw(worktree, &["diff", "--quiet", rev, "--", DIBBER_DIR])?;
    if !same {
        git(worktree, &["checkout", rev, "--", DIBBER_DIR])?;
        git(worktree, &["commit", "-q", "-m", "Reset Dibber's files to the base branch"])?;
    }
    Ok(Ok(git(worktree, &["rev-parse", "HEAD"])? != before))
}

/// A rebase, cherry-pick or revert left half done in `dir`, or conflict
/// markers in tracked files: committing now would save a broken state. (A merge
/// in progress is fine: Dibber started it, and `commit_work` finishes it.)
pub fn unfinished_operation(dir: &Path) -> Result<Option<String>> {
    for (marker, what) in [
        ("rebase-merge", "a rebase"),
        ("rebase-apply", "a rebase"),
        ("CHERRY_PICK_HEAD", "a cherry-pick"),
        ("REVERT_HEAD", "a revert"),
    ] {
        let path = git(dir, &["rev-parse", "--git-path", marker])?;
        let path = dir.join(path.trim());
        if path.exists() {
            return Ok(Some(format!("{what} is still in progress")));
        }
    }
    let (_, out, _) = git_raw(dir, &["grep", "-l", "-E", "^(<<<<<<<|>>>>>>>)( |$)"])?;
    let files: Vec<&str> = out.lines().collect();
    if !files.is_empty() {
        return Ok(Some(format!("conflict markers are left in {}", files.join(", "))));
    }
    Ok(None)
}

/// Take out the ignore rules in `dir`'s own files that hide `.dibber/` from
/// git, and say which, as `.gitignore:22:.dibber/`. Dibber commits ticket work
/// with `.dibber/` excluded, which git refuses once the folder is ignored, and
/// an ignored board can't take new tickets: an agent that adds such a rule (to
/// quiet a linter, say) breaks every commit. Rules from outside the checkout
/// (your global excludes) aren't the agent's and stay.
pub fn unhide_dibber(dir: &Path) -> Result<Vec<String>> {
    let mut removed = vec![];
    while let Some((source, line, rule)) = dibber_ignore_rule(dir) {
        let path = dir.join(&source);
        let text = std::fs::read_to_string(&path)?;
        let kept: String =
            text.split_inclusive('\n').enumerate().filter(|(i, _)| i + 1 != line).map(|(_, l)| l).collect();
        if kept == text || removed.len() >= 10 {
            bail!("couldn't take the rule {rule} out of {source}");
        }
        std::fs::write(&path, kept)?;
        removed.push(rule);
    }
    Ok(removed)
}

/// The rule that hides `.dibber/`, if it is in a file of `dir`'s: (file, line, `file:line:pattern`).
fn dibber_ignore_rule(dir: &Path) -> Option<(String, usize, String)> {
    let probe = format!("{DIBBER_DIR}/tickets/T-0.md");
    let (ignored, out, _) = git_raw(dir, &["check-ignore", "-v", "--no-index", &probe]).ok()?;
    let rule = out.split('\t').next()?.trim();
    let mut parts = rule.splitn(3, ':');
    let (source, line, pattern) = (parts.next()?, parts.next()?.parse().ok()?, parts.next()?);
    let in_checkout = !source.is_empty()
        && !pattern.starts_with('!')
        && !Path::new(source).is_absolute()
        && !source.starts_with(".git/")
        && dir.join(source).is_file();
    (ignored && in_checkout).then(|| (source.to_string(), line, rule.to_string()))
}

/// `git merge --no-ff`. Ok(Ok(sha)) merged, Ok(Err(text)) conflicted (and aborted).
/// A conflict only in `.dibber/` is settled by keeping this checkout's copy:
/// the base branch owns those files.
pub fn merge_no_ff(repo: &Path, branch: &str, message: &str) -> Result<std::result::Result<String, String>> {
    let (ok, out, err) = git_raw(repo, &["merge", "--no-ff", "-m", message, branch])?;
    if !ok && only_state_files(&unmerged(repo)) {
        git(repo, &["checkout", "HEAD", "--", DIBBER_DIR])?;
        git(repo, &["commit", "-q", "--no-edit"])?;
    } else if !ok {
        let _ = git_raw(repo, &["merge", "--abort"]);
        return Ok(Err(format!("{out}\n{err}").trim().to_string()));
    }
    let sha = git(repo, &["rev-parse", "--short", "HEAD"])?;
    Ok(Ok(sha.trim().to_string()))
}

fn git_idx(dir: &Path, index: &Path, args: &[&str]) -> Result<String> {
    let (ok, out, err) = git_with_index(dir, args, Some(index))?;
    if !ok {
        bail!("git {} failed: {}", args.join(" "), err.trim());
    }
    Ok(out)
}

/// Write the files of `rev` into `dest` (not a worktree: no `.git`, nothing
/// registered in the repo). Read-only on the repo apart from a scratch index
/// inside `dest`, so it's safe from worker threads.
pub fn export_tree(repo: &Path, rev: &str, dest: &Path) -> Result<()> {
    if dest.exists() {
        std::fs::remove_dir_all(dest).with_context(|| format!("clearing {}", dest.display()))?;
    }
    std::fs::create_dir_all(dest)?;
    let index = dest.join(".dibber-export-index");
    git_idx(repo, &index, &["read-tree", rev])?;
    let mut prefix = dest.to_string_lossy().replace('\\', "/");
    prefix.push('/');
    git_idx(repo, &index, &["checkout-index", "-a", "-f", &format!("--prefix={prefix}")])?;
    let _ = std::fs::remove_file(index);
    Ok(())
}

/// Commit `files` (path in the tree, file on disk) on top of `<remote>/<branch>`
/// without any checkout, and push it. For screenshots on an orphan branch
/// (`dibber/assets`) that PR descriptions link to. Returns the commit sha.
pub fn publish_files(
    repo: &Path,
    remote: &str,
    branch: &str,
    files: &[(String, PathBuf)],
    message: &str,
) -> Result<String> {
    let tracking = format!("refs/remotes/{remote}/{branch}");
    // Missing on the remote the first time: then this is the branch's first commit.
    let _ = git_raw(repo, &["fetch", "-q", remote, &format!("+refs/heads/{branch}:{tracking}")]);
    let parent = ref_exists(repo, &tracking).then(|| tracking.clone());

    // Unique per call: two projects open in one app share the process id.
    static CALLS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let n = CALLS.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let index = std::env::temp_dir().join(format!("dibber-assets-index-{}-{n}", std::process::id()));
    let _ = std::fs::remove_file(&index);
    match &parent {
        Some(p) => git_idx(repo, &index, &["read-tree", p])?,
        None => git_idx(repo, &index, &["read-tree", "--empty"])?,
    };
    for (path, file) in files {
        let sha = git(repo, &["hash-object", "-w", &file.to_string_lossy()])?;
        git_idx(repo, &index, &["update-index", "--add", "--cacheinfo", &format!("100644,{},{path}", sha.trim())])?;
    }
    let tree = git_idx(repo, &index, &["write-tree"])?;
    let _ = std::fs::remove_file(&index);
    let mut args = vec!["commit-tree", tree.trim(), "-m", message];
    if let Some(p) = &parent {
        args.extend(["-p", p]);
    }
    let commit = git(repo, &args)?.trim().to_string();
    git(repo, &["push", "-q", remote, &format!("{commit}:refs/heads/{branch}")])?;
    git(repo, &["update-ref", &tracking, &commit])?;
    Ok(commit)
}

/// Does any file on `rev` contain `word`? Notes and Dibber's own files don't count.
pub fn code_names(repo: &Path, rev: &str, word: &str) -> bool {
    let look = ["grep", "-l", "-w", "-F", "-e", word, rev, "--", ".", ":!.dibber", ":!.agents", ":!*.md"];
    git(repo, &look).is_ok() // finding nothing is a failure to git
}

#[cfg(test)]
pub mod testutil {
    use std::path::PathBuf;

    use super::git;

    /// A fresh repo with one commit on `main`.
    pub fn temp_repo(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("dibber-git-{name}-{}", std::process::id()));
        if dir.exists() {
            let _ = std::fs::remove_dir_all(&dir);
        }
        std::fs::create_dir_all(&dir).unwrap();
        git(&dir, &["init", "-q", "-b", "main"]).unwrap();
        git(&dir, &["config", "user.email", "dibber@example.invalid"]).unwrap();
        git(&dir, &["config", "user.name", "Dibber Test"]).unwrap();
        git(&dir, &["config", "core.autocrlf", "false"]).unwrap();
        std::fs::write(dir.join("README.md"), "test\n").unwrap();
        git(&dir, &["add", "-A"]).unwrap();
        git(&dir, &["commit", "-q", "-m", "init"]).unwrap();
        dir
    }
}

#[cfg(test)]
mod tests {
    use super::testutil::temp_repo;
    use super::*;

    #[test]
    fn code_that_names_a_word_is_found_but_notes_are_not_code() {
        let repo = temp_repo("names");
        std::fs::write(repo.join("app.js"), "load('art/tree.png')\n").unwrap();
        std::fs::write(repo.join("NOTES.md"), "rock.png is a rock\n").unwrap();
        git(&repo, &["add", "-A"]).unwrap();
        git(&repo, &["commit", "-q", "-m", "app"]).unwrap();
        assert!(code_names(&repo, "main", "tree"));
        assert!(!code_names(&repo, "main", "rock") && !code_names(&repo, "main", "tre"));
        let _ = std::fs::remove_dir_all(repo);
    }

    /// A repo whose `feature` branch changes `lock.json` and adds `new.txt`,
    /// with `main` checked out again.
    fn repo_with_feature(name: &str) -> PathBuf {
        let repo = temp_repo(name);
        std::fs::write(repo.join("lock.json"), "{}\n").unwrap();
        std::fs::write(repo.join("app.js"), "app\n").unwrap();
        git(&repo, &["add", "-A"]).unwrap();
        git(&repo, &["commit", "-q", "-m", "base"]).unwrap();
        git(&repo, &["checkout", "-q", "-b", "feature"]).unwrap();
        std::fs::write(repo.join("lock.json"), "{\"install\": true}\n").unwrap();
        std::fs::write(repo.join("new.txt"), "new\n").unwrap();
        git(&repo, &["add", "-A"]).unwrap();
        git(&repo, &["commit", "-q", "-m", "feature"]).unwrap();
        git(&repo, &["checkout", "-q", "main"]).unwrap();
        repo
    }

    #[test]
    fn edits_the_merge_does_not_touch_stay_and_do_not_block() {
        let repo = repo_with_feature("prep-untouched");
        std::fs::write(repo.join("app.js"), "my edit\n").unwrap();
        let s = prepare_checkout(&repo, "main", "feature", ".dibber/").unwrap();
        assert_eq!(s, CheckoutState::default());
        assert!(merge_no_ff(&repo, "feature", "merge").unwrap().is_ok());
        assert_eq!(std::fs::read_to_string(repo.join("app.js")).unwrap(), "my edit\n", "your edit survives");
    }

    #[test]
    fn an_edit_identical_to_the_branch_is_put_back_and_merged() {
        let repo = repo_with_feature("prep-identical");
        // What a stray `npm install` does: the same change the fix branch commits.
        std::fs::write(repo.join("lock.json"), "{\"install\": true}\n").unwrap();
        std::fs::write(repo.join("new.txt"), "new\n").unwrap();
        let s = prepare_checkout(&repo, "main", "feature", ".dibber/").unwrap();
        assert!(s.blockers.is_empty(), "{s:?}");
        assert_eq!(s.cleaned.len(), 2, "{s:?}");
        assert!(merge_no_ff(&repo, "feature", "merge").unwrap().is_ok());
        assert_eq!(std::fs::read_to_string(repo.join("lock.json")).unwrap(), "{\"install\": true}\n");
        assert!(dirty_files(&repo, ".dibber/").unwrap().is_empty());
    }

    #[test]
    fn an_edit_the_merge_would_overwrite_blocks() {
        let repo = repo_with_feature("prep-differs");
        std::fs::write(repo.join("lock.json"), "{\"mine\": 1}\n").unwrap();
        std::fs::write(repo.join("new.txt"), "mine\n").unwrap();
        let s = prepare_checkout(&repo, "main", "feature", ".dibber/").unwrap();
        assert!(s.cleaned.is_empty());
        assert_eq!(s.blockers.len(), 2, "{s:?}");
        assert_eq!(std::fs::read_to_string(repo.join("lock.json")).unwrap(), "{\"mine\": 1}\n", "nothing lost");
    }

    #[test]
    fn identical_edit_still_blocks_when_the_base_changed_the_file_since() {
        let repo = repo_with_feature("prep-base-moved");
        std::fs::write(repo.join("lock.json"), "{\"base\": 2}\n").unwrap();
        git(&repo, &["commit", "-q", "-am", "base moves"]).unwrap();
        // Equal to the branch's copy, but the merge result is a 3-way mix: not lossless.
        std::fs::write(repo.join("lock.json"), "{\"install\": true}\n").unwrap();
        let s = prepare_checkout(&repo, "main", "feature", ".dibber/").unwrap();
        assert_eq!(s.blockers.len(), 1, "{s:?}");
    }

    #[test]
    fn staged_changes_and_another_branch_block() {
        let repo = repo_with_feature("prep-staged");
        std::fs::write(repo.join("app.js"), "staged\n").unwrap();
        git(&repo, &["add", "app.js"]).unwrap();
        let s = prepare_checkout(&repo, "main", "feature", ".dibber/").unwrap();
        assert_eq!(s.blockers, ["app.js is staged"]);
        git(&repo, &["reset", "-q"]).unwrap();
        git(&repo, &["checkout", "-q", "-b", "elsewhere"]).unwrap();
        let s = prepare_checkout(&repo, "main", "feature", ".dibber/").unwrap();
        assert!(s.blockers[0].contains("on 'elsewhere'"), "{s:?}");
    }

    #[test]
    fn modified_tracked_ignores_untracked_and_excluded() {
        let repo = repo_with_feature("modified-tracked");
        std::fs::write(repo.join("lock.json"), "{\"drift\": 1}\n").unwrap();
        std::fs::write(repo.join("build.out"), "x\n").unwrap();
        std::fs::create_dir_all(repo.join(".dibber")).unwrap();
        assert_eq!(modified_tracked(&repo, ".dibber/").unwrap(), ["lock.json"]);
    }

    #[test]
    fn git_refusing_for_local_files_is_recognised() {
        let repo = repo_with_feature("prep-refused");
        std::fs::write(repo.join("lock.json"), "{\"mine\": 1}\n").unwrap();
        let Err(text) = merge_no_ff(&repo, "feature", "merge").unwrap() else { panic!("merged over an edit") };
        assert!(refused_for_local_files(&text), "{text}");
        assert!(!refused_for_local_files("CONFLICT (content): Merge conflict in a.txt"));
    }

    #[test]
    fn lists_ticket_ids_on_another_ref() {
        let repo = temp_repo("ticketfiles");
        assert!(ticket_files_at(&repo, "main").is_empty(), "no board yet");
        assert!(ticket_files_at(&repo, "nope/main").is_empty(), "missing ref");
        std::fs::create_dir_all(repo.join(".dibber/tickets")).unwrap();
        std::fs::write(repo.join(".dibber/tickets/T-012-upvotes.md"), "x").unwrap();
        std::fs::write(repo.join(".dibber/tickets/R-003-games-site.md"), "x").unwrap();
        std::fs::write(repo.join(".dibber/tickets/notes.txt"), "x").unwrap();
        git(&repo, &["add", "-A"]).unwrap();
        git(&repo, &["commit", "-q", "-m", "board"]).unwrap();
        let mut ids: Vec<String> = ticket_files_at(&repo, "main").into_iter().map(|(id, _)| id).collect();
        ids.sort();
        assert_eq!(ids, ["R-003", "T-012"]);
    }

    #[test]
    fn diff_lines_get_new_file_numbers() {
        let d = [
            "diff --git a/g.js b/g.js",
            "index 1..2 100644",
            "--- a/g.js",
            "+++ b/g.js",
            "@@ -10,3 +10,4 @@ fn x",
            " keep",
            "-old",
            "+new",
            "+more",
            " tail",
            "@@ -40 +41 @@",
            "-x",
            "+y",
            "",
        ]
        .join("\n");
        let want = [
            "diff --git a/g.js b/g.js",
            "index 1..2 100644",
            "--- a/g.js",
            "+++ b/g.js",
            "@@ -10,3 +10,4 @@ fn x",
            "   10  keep",
            "      -old",
            "   11 +new",
            "   12 +more",
            "   13  tail",
            "@@ -40 +41 @@",
            "      -x",
            "   41 +y",
            "",
        ]
        .join("\n");
        assert_eq!(number_diff(&d), want);
    }

    #[test]
    fn big_diffs_leave_out_whole_files_largest_first() {
        let file = |name: &str, n: usize| format!("diff --git a/{name} b/{name}\n@@ -1 +1 @@\n{}", "+line\n".repeat(n));
        let d = format!("{}{}{}", file("a.js", 2), file("big.js", 400), file("c.js", 2));
        let fit = fit_diff(&d, 1000);
        assert!(fit.contains("a/a.js") && fit.contains("a/c.js") && !fit.contains("a/big.js b/"), "{fit}");
        assert!(fit.contains("- big.js (402 lines of diff)"), "{fit}");
        assert_eq!(fit_diff(&d, 100_000), d);
    }

    #[test]
    fn worktree_commit_diff_merge_cleanup() {
        let repo = temp_repo("flow");
        let wt = std::env::temp_dir().join(format!("dibber-git-flow-wt-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&wt);

        ensure_worktree(&repo, &wt, "dibber/T-001", "main").unwrap();
        ensure_worktree(&repo, &wt, "dibber/T-001", "main").unwrap(); // idempotent
        std::fs::write(wt.join("hello.txt"), "hi\n").unwrap();
        assert!(commit_all(&wt, "T-001: hello").unwrap());
        assert!(!commit_all(&wt, "nothing").unwrap());
        assert!(diff(&repo, "main", "dibber/T-001").unwrap().contains("+hi"));
        let stat = diff_stat(&repo, "main", "dibber/T-001").unwrap();
        assert!(stat.contains("hello.txt") && stat.contains("1 file changed"), "{stat}");

        // Uncommitted ticket edits don't block a merge, other edits are reported.
        std::fs::create_dir_all(repo.join(".dibber")).unwrap();
        std::fs::write(repo.join(".dibber/x.md"), "x").unwrap();
        assert!(dirty_files(&repo, ".dibber/").unwrap().is_empty());
        assert!(commit_path(&repo, ".dibber", "dibber: tickets").unwrap());

        let sha = merge_no_ff(&repo, "dibber/T-001", "Merge T-001").unwrap().unwrap();
        assert!(!sha.is_empty());
        assert!(repo.join("hello.txt").exists());

        remove_worktree(&repo, &wt, "dibber/T-001").unwrap();
        assert!(!wt.exists());
        assert!(!branch_exists(&repo, "dibber/T-001"));
        let _ = std::fs::remove_dir_all(&repo);
    }

    /// What T-014 hit: a removal that deleted the files and the `.git` pointer
    /// but not the folder (a process was running in it). Retrying must finish
    /// the job, not fail with "is not a working tree"; and a new worktree must
    /// be creatable over what's left.
    #[test]
    fn half_finished_removal_is_finished() {
        let repo = temp_repo("half");
        let wt = std::env::temp_dir().join(format!("dibber-git-half-wt-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&wt);
        ensure_worktree(&repo, &wt, "dibber/T-001", "main").unwrap();

        // Pointer gone, folder and git's registration left behind.
        std::fs::remove_file(wt.join(".git")).unwrap();
        std::fs::write(wt.join("leftover.txt"), "x").unwrap();
        ensure_worktree(&repo, &wt, "dibber/T-001", "main").unwrap();
        assert!(wt.join(".git").exists() && !wt.join("leftover.txt").exists());

        std::fs::remove_file(wt.join(".git")).unwrap();
        remove_worktree(&repo, &wt, "dibber/T-001").unwrap();
        assert!(!wt.exists());
        assert!(!branch_exists(&repo, "dibber/T-001"));
        assert!(!git(&repo, &["worktree", "list"]).unwrap().contains("dibber-git-half-wt"));
        remove_worktree(&repo, &wt, "dibber/T-001").unwrap(); // and again: nothing to do
        let _ = std::fs::remove_dir_all(&repo);
    }

    /// The repo was deleted and re-created at the same path: the old ticket
    /// folder's `.git` points nowhere. It must be replaced, not reused.
    #[test]
    fn stale_worktree_from_an_earlier_repo_is_replaced() {
        let repo = temp_repo("stale");
        let wt = std::env::temp_dir().join(format!("dibber-git-stale-wt-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&wt);
        ensure_worktree(&repo, &wt, "dibber/T-001", "main").unwrap();
        std::fs::write(wt.join("old.txt"), "from the old repo\n").unwrap();

        std::fs::remove_dir_all(&repo).unwrap();
        let repo = temp_repo("stale");
        assert!(wt.join(".git").exists());
        ensure_worktree(&repo, &wt, "dibber/T-001", "main").unwrap();
        assert!(!wt.join("old.txt").exists(), "old files must not leak into the new ticket");
        std::fs::write(wt.join("new.txt"), "hi\n").unwrap();
        assert!(commit_all(&wt, "T-001: new").unwrap());

        remove_worktree(&repo, &wt, "dibber/T-001").unwrap();
        let _ = std::fs::remove_dir_all(&repo);
    }

    #[test]
    fn export_tree_writes_files_without_a_worktree() {
        let repo = temp_repo("export");
        std::fs::create_dir_all(repo.join("src")).unwrap();
        std::fs::write(repo.join("src/a.txt"), "old\n").unwrap();
        commit_all(&repo, "a").unwrap();
        std::fs::write(repo.join("src/a.txt"), "new\n").unwrap();
        commit_all(&repo, "b").unwrap();

        let dest = std::env::temp_dir().join(format!("dibber-git-export-out-{}", std::process::id()));
        export_tree(&repo, "HEAD~1", &dest).unwrap();
        assert_eq!(std::fs::read_to_string(dest.join("src/a.txt")).unwrap(), "old\n");
        assert!(!dest.join(".git").exists());
        assert!(git(&repo, &["worktree", "list"]).unwrap().lines().count() == 1);
        assert!(dirty_files(&repo, "nothing").unwrap().is_empty(), "real index untouched");
        let _ = std::fs::remove_dir_all(&dest);
        let _ = std::fs::remove_dir_all(&repo);
    }

    #[test]
    fn publishes_files_to_an_orphan_branch() {
        let repo = temp_repo("assets");
        let remote = std::env::temp_dir().join(format!("dibber-git-assets-remote-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&remote);
        git(&std::env::temp_dir(), &["init", "-q", "--bare", &remote.to_string_lossy()]).unwrap();
        git(&repo, &["remote", "add", "origin", &remote.to_string_lossy()]).unwrap();

        let png = repo.join("shot.png");
        std::fs::write(&png, b"\x89PNG fake").unwrap();
        let first = publish_files(&repo, "origin", "dibber/assets", &[("T-001/r1/a.png".into(), png.clone())], "T-001")
            .unwrap();
        let second =
            publish_files(&repo, "origin", "dibber/assets", &[("T-002/r1/b.png".into(), png.clone())], "T-002")
                .unwrap();

        let files = git(&remote, &["ls-tree", "-r", "--name-only", "dibber/assets"]).unwrap();
        assert!(files.contains("T-001/r1/a.png") && files.contains("T-002/r1/b.png"), "{files}");
        assert_eq!(git(&remote, &["rev-parse", "dibber/assets"]).unwrap().trim(), second);
        assert_eq!(git(&remote, &["rev-parse", "dibber/assets~1"]).unwrap().trim(), first);
        // The checkout and its branch never moved.
        assert_eq!(current_branch(&repo).unwrap(), "main");
        assert!(!git(&repo, &["ls-files"]).unwrap().contains("a.png"));
        let _ = std::fs::remove_dir_all(&repo);
        let _ = std::fs::remove_dir_all(&remote);
    }

    #[test]
    fn base_merges_into_a_worktree_and_conflicts_are_named() {
        let repo = temp_repo("mergewt");
        let wt = repo.with_extension("wt");
        let _ = std::fs::remove_dir_all(&wt);
        ensure_worktree(&repo, &wt, "dibber/T-1", "main").unwrap();
        std::fs::write(wt.join("README.md"), "branch\n").unwrap();
        commit_all(&wt, "branch edit").unwrap();

        // Only ticket files moved on main: that's not new code.
        std::fs::create_dir_all(repo.join(".dibber")).unwrap();
        std::fs::write(repo.join(".dibber/t.md"), "x").unwrap();
        commit_all(&repo, "board").unwrap();
        assert!(!base_moved(&repo, "main", "dibber/T-1", ".dibber"));

        std::fs::write(repo.join("README.md"), "main\n").unwrap();
        commit_all(&repo, "main edit").unwrap();
        assert!(base_moved(&repo, "main", "dibber/T-1", ".dibber"));
        assert_eq!(merge_into_worktree(&wt, "main").unwrap(), Err(vec!["README.md".to_string()]));

        // The conflict is left open for the coder, markers in the file; the
        // merge being in progress is fine, the markers are what blocks a submit.
        assert!(merge_in_progress(&wt));
        assert!(std::fs::read_to_string(wt.join("README.md")).unwrap().contains("<<<<<<<"));
        assert!(unfinished_operation(&wt).unwrap().unwrap().contains("README.md"));
        std::fs::write(wt.join("README.md"), "branch\nmain\n").unwrap();
        assert_eq!(unfinished_operation(&wt).unwrap(), None);
        assert!(commit_work(&wt, "T-1: resolved").unwrap(), "finishes the merge");
        assert!(!merge_in_progress(&wt));
        assert_eq!(git(&wt, &["rev-list", "--parents", "-n1", "HEAD"]).unwrap().split_whitespace().count(), 3);
        assert!(git(&wt, &["log", "-1", "--format=%s"]).unwrap().starts_with("Merge"), "its own message");
        assert_eq!(merge_into_worktree(&wt, "main").unwrap(), Ok(false), "up to date now");
        std::fs::write(wt.join("x.txt"), "<<<<<<< HEAD\na\n=======\nb\n>>>>>>> main\n").unwrap();
        git(&wt, &["add", "x.txt"]).unwrap();
        assert!(unfinished_operation(&wt).unwrap().unwrap().contains("x.txt"));

        let _ = remove_worktree(&repo, &wt, "dibber/T-1");
        let _ = std::fs::remove_dir_all(&repo);
    }

    /// What wedged a real project: the coder ignored `.dibber/` to quiet a
    /// linter, and every commit of the ticket failed after that.
    #[test]
    fn an_ignore_rule_hiding_the_board_is_taken_out_before_the_commit() {
        let (repo, wt) = repo_with_ticket_branch("unhide");
        std::fs::write(wt.join(".gitignore"), "target/\r\n.dibber/\r\nout/\r\n").unwrap();
        std::fs::write(wt.join("app.rs"), "fn main() {}\n").unwrap();
        assert!(commit_work(&wt, "T-1: app").is_err(), "git refuses the commit while the board is ignored");

        assert_eq!(unhide_dibber(&wt).unwrap(), vec![".gitignore:2:.dibber/".to_string()]);
        assert_eq!(std::fs::read_to_string(wt.join(".gitignore")).unwrap(), "target/\r\nout/\r\n", "only that line");
        assert!(commit_work(&wt, "T-1: app").unwrap());
        assert!(unhide_dibber(&wt).unwrap().is_empty(), "nothing left to take out");

        let _ = remove_worktree(&repo, &wt, "dibber/T-1");
        let _ = std::fs::remove_dir_all(&repo);
    }

    /// The coffee store's T-002: Biome re-indented package-lock.json, an
    /// 8,583-line diff with no meaning. A real dependency change stays.
    #[test]
    fn what_landed_beside_a_branch_is_known_after_the_base_came_in() {
        let repo = temp_repo("landed");
        let commit = |file: &str, subject: &str| {
            std::fs::create_dir_all(repo.join(file).parent().unwrap()).unwrap();
            std::fs::write(repo.join(file), subject).unwrap();
            git(&repo, &["add", "-A"]).unwrap();
            git(&repo, &["commit", "-q", "-m", subject]).unwrap();
        };
        git(&repo, &["checkout", "-q", "-b", "mine"]).unwrap();
        assert_eq!(first_fork(&repo, "main", "mine"), None, "no work on it yet");
        commit("mine.txt", "mine");
        git(&repo, &["checkout", "-q", "-b", "theirs", "main"]).unwrap();
        commit("theirs.txt", "theirs");
        git(&repo, &["checkout", "-q", "main"]).unwrap();
        commit(".dibber/note.md", "board");
        git(&repo, &["merge", "-q", "--no-ff", "-m", "Merge T-001: Theirs", "theirs"]).unwrap();
        git(&repo, &["checkout", "-q", "mine"]).unwrap();
        git(&repo, &["merge", "-q", "-m", "base", "main"]).unwrap();
        let fork = first_fork(&repo, "main", "mine").unwrap();
        let expected = Landed { subject: "Merge T-001: Theirs".into(), files: vec!["theirs.txt".into()] };
        assert_eq!(landed(&repo, &fork, "main", ".dibber").unwrap(), vec![expected]);
    }

    #[test]
    fn a_reformatted_lockfile_is_put_back_but_a_real_change_stays() {
        let (repo, wt) = repo_with_ticket_branch("lockfmt");
        std::fs::write(wt.join("package-lock.json"), "{\n  \"a\": 1\n}\n").unwrap();
        std::fs::write(wt.join("Cargo.lock"), "a = 1\n").unwrap();
        assert!(commit_work(&wt, "T-1: deps").unwrap());
        std::fs::write(wt.join("package-lock.json"), "{\n\t\"a\": 1\n}\n").unwrap();
        std::fs::write(wt.join("Cargo.lock"), "a = 2\n").unwrap();
        std::fs::write(wt.join("app.js"), "x\n").unwrap();
        assert!(commit_work(&wt, "T-1: app").unwrap());
        let changed = git(&wt, &["show", "--name-only", "--format=", "HEAD"]).unwrap();
        assert_eq!(changed.lines().collect::<Vec<_>>(), vec!["Cargo.lock", "app.js"]);
        assert_eq!(std::fs::read_to_string(wt.join("package-lock.json")).unwrap(), "{\n  \"a\": 1\n}\n");
        // Repairing the base is different: three rounds of review failed because
        // the re-indented lockfile, all there was to fix, never got committed.
        std::fs::write(wt.join("package-lock.json"), "{\n\t\"a\": 1\n}\n").unwrap();
        assert!(commit_trunk_fix(&wt, "T-1: lockfile").unwrap());
        assert_eq!(git(&wt, &["show", "HEAD:package-lock.json"]).unwrap().trim(), "{\n\t\"a\": 1\n}");
        assert!(is_lockfile("web/pnpm-lock.yaml") && is_lockfile("go.sum") && !is_lockfile("src/lock.rs"));
        let _ = remove_worktree(&repo, &wt, "dibber/T-1");
        let _ = std::fs::remove_dir_all(&repo);
    }

    /// A repo with a ticket file, and a ticket worktree on `dibber/T-1`.
    fn repo_with_ticket_branch(name: &str) -> (PathBuf, PathBuf) {
        let repo = temp_repo(name);
        std::fs::create_dir_all(repo.join(".dibber/tickets")).unwrap();
        std::fs::write(repo.join(".dibber/tickets/T-1.md"), "---\nstatus: todo\n  nested: 1\n---\n").unwrap();
        commit_all(&repo, "board").unwrap();
        let wt = repo.with_extension("wt");
        let _ = std::fs::remove_dir_all(&wt);
        ensure_worktree(&repo, &wt, "dibber/T-1", "main").unwrap();
        (repo, wt)
    }

    /// What a formatter run over the whole repo did to the games-portal's
    /// ticket files: the branch's commit rewrote them, and the base kept
    /// committing status changes to the same files, so the merge conflicted.
    #[test]
    fn a_tool_rewriting_ticket_files_does_not_land_on_the_ticket_branch() {
        let (repo, wt) = repo_with_ticket_branch("state-commit");
        std::fs::write(wt.join(".dibber/tickets/T-1.md"), "---\nstatus: todo\nnested: 1\n---\n").unwrap();
        std::fs::write(wt.join("app.rs"), "fn main() {}\n").unwrap();
        assert!(commit_work(&wt, "T-1: app").unwrap());

        let files = git(&wt, &["show", "--name-only", "--format=", "HEAD"]).unwrap();
        assert_eq!(files.trim(), "app.rs", "only the work is committed");
        assert!(dirty_files(&wt, "nothing").unwrap().is_empty(), "the rewrite is put back, so the base can merge in");

        // The base moves the same ticket file on; the branch still merges.
        std::fs::write(repo.join(".dibber/tickets/T-1.md"), "---\nstatus: review\n  nested: 1\n---\n").unwrap();
        commit_all(&repo, "T-1 review").unwrap();
        assert!(merge_into_worktree(&wt, "main").unwrap().is_ok());
        merge_no_ff(&repo, "dibber/T-1", "merge").unwrap().unwrap();
        assert!(std::fs::read_to_string(repo.join(".dibber/tickets/T-1.md")).unwrap().contains("status: review"));
        assert!(repo.join("app.rs").exists());

        // Nothing but state files changed: nothing to commit.
        std::fs::write(wt.join(".dibber/tickets/T-1.md"), "junk").unwrap();
        assert!(!commit_work(&wt, "empty").unwrap());

        let _ = remove_worktree(&repo, &wt, "dibber/T-1");
        let _ = std::fs::remove_dir_all(&repo);
    }

    /// A branch that already carries a rewritten ticket file (committed before
    /// state files were kept off ticket branches) still updates and merges:
    /// the conflict is only Dibber's own bookkeeping, and the base's copy wins.
    #[test]
    fn a_branch_with_rewritten_state_files_merges_and_is_reset() {
        let (repo, wt) = repo_with_ticket_branch("state-old");
        std::fs::write(wt.join(".dibber/tickets/T-1.md"), "---\nstatus: todo\nnested: 1\n---\n").unwrap();
        std::fs::write(wt.join("app.rs"), "fn main() {}\n").unwrap();
        commit_all(&wt, "T-1: app").unwrap(); // the old behavior
        std::fs::write(repo.join(".dibber/tickets/T-1.md"), "---\nstatus: review\n  nested: 1\n---\n").unwrap();
        commit_all(&repo, "T-1 review").unwrap();
        std::fs::write(repo.join("other.rs"), "\n").unwrap();
        commit_all(&repo, "other ticket").unwrap();

        assert_eq!(merge_into_worktree(&wt, "main").unwrap(), Ok(true));
        assert_eq!(unfinished_operation(&wt).unwrap(), None);
        let main_copy = git(&repo, &["show", "main:.dibber/tickets/T-1.md"]).unwrap();
        assert_eq!(std::fs::read_to_string(wt.join(".dibber/tickets/T-1.md")).unwrap(), main_copy);
        assert!(wt.join("app.rs").exists() && wt.join("other.rs").exists());

        // The base only moved a state file: no update is needed, and the merge
        // into the base still settles the conflict in the base's favor.
        std::fs::write(repo.join(".dibber/tickets/T-1.md"), "---\nstatus: merging\n---\n").unwrap();
        commit_all(&repo, "T-1 merging").unwrap();
        merge_no_ff(&repo, "dibber/T-1", "merge T-1").unwrap().unwrap();
        assert!(std::fs::read_to_string(repo.join(".dibber/tickets/T-1.md")).unwrap().contains("status: merging"));
        assert!(repo.join("app.rs").exists());

        let _ = remove_worktree(&repo, &wt, "dibber/T-1");
        let _ = std::fs::remove_dir_all(&repo);
    }

    /// Real code conflicts still come back as conflicts, without the state files.
    #[test]
    fn code_conflicts_are_still_reported_and_state_files_are_left_out() {
        let (repo, wt) = repo_with_ticket_branch("state-mixed");
        std::fs::write(wt.join(".dibber/tickets/T-1.md"), "branch\n").unwrap();
        std::fs::write(wt.join("README.md"), "branch\n").unwrap();
        commit_all(&wt, "T-1: edit").unwrap();
        std::fs::write(repo.join(".dibber/tickets/T-1.md"), "main\n").unwrap();
        std::fs::write(repo.join("README.md"), "main\n").unwrap();
        commit_all(&repo, "main edit").unwrap();

        assert_eq!(merge_into_worktree(&wt, "main").unwrap(), Err(vec!["README.md".to_string()]));
        assert!(merge_in_progress(&wt), "left open for the coder");
        assert_eq!(git(&wt, &["diff", "--name-only", "--diff-filter=U"]).unwrap().trim(), "README.md");
        git(&wt, &["merge", "--abort"]).unwrap();
        assert!(merge_no_ff(&repo, "dibber/T-1", "m").unwrap().is_err());
        assert_eq!(unfinished_operation(&repo).unwrap(), None, "aborted");

        let _ = remove_worktree(&repo, &wt, "dibber/T-1");
        let _ = std::fs::remove_dir_all(&repo);
    }
}
