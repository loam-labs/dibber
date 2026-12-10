//! Merging: the local strategy, bringing a branch up to date, and re-running its checks.

use super::*;

impl Orchestrator {
    // ---------------- merging ----------------

    /// A ticket just entered `merging` (or we restarted with it there): run
    /// the project's merge strategy. With PRs this pushes and opens the PR.
    pub(super) fn merge(&mut self, id: &str) {
        if self.checking.contains(id) {
            return; // its checks are still running; `checked` carries on
        }
        let Some(mut t) = self.board.get(id).cloned() else { return };
        // A ticket that already has a PR stays on it, whatever the mode is now.
        let pr = self.github() || t.meta.pr.is_some();
        // Trunk is red: only its fix merges. (A PR that is already open is
        // still tracked: Dibber can't stop it being merged on the host.)
        if !t.meta.trunk_fix
            && (!pr || t.meta.pr.is_none())
            && let Some(fix) = self.trunk_hold()
        {
            if self.held.insert(id.to_string()) {
                self.emit(Event::Info(format!(
                    "{id}: merging waits until the base branch is green again ({fix} fixes it)"
                )));
            }
            return;
        }
        if !pr && self.commands_in_main_checkout() {
            // A ceremony runs commands in the main checkout: merging now would
            // change files under it (or fail on what it left). Merge after it.
            if !self.deferred_merges.iter().any(|d| d == id) {
                self.deferred_merges.push(id.to_string());
                self.emit(Event::Info(format!("{id}: merging once the running ceremony finishes")));
            }
            return;
        }
        if !pr && !self.updated.contains(id) {
            let update = if self.checks_owed(&t) {
                // We stopped while the checks on this branch ran (the base is
                // already merged into it): they never answered, so run them again.
                Some(self.rerun_owed_checks(&t))
            } else if self.behind_base(&t) {
                // Other tickets landed since this branch was reviewed. Even when it
                // merges without conflicts, the two changes may not work together:
                // bring the base into the branch and run the checks there first.
                Some(self.update_branch(&t, false, ""))
            } else {
                None
            };
            match update {
                Some(Update::Checking) => return,
                Some(Update::Conflict(note)) => return self.apply_merge_step(t, Ok(MergeStep::Conflict(note))),
                Some(Update::Retry) | None => {}
            }
        }
        let step = if pr { self.open_pr(&mut t) } else { self.merge_locally(&t) };
        self.after_attempt(t, pr, step);
    }

    /// Local mode: has the base branch moved on since this branch forked?
    pub(super) fn behind_base(&self, t: &Ticket) -> bool {
        let Some(branch) = t.meta.branch.as_deref() else { return false };
        git::branch_exists(&self.cfg.repo, branch)
            && git::base_moved(&self.cfg.repo, &self.cfg.project.base_branch, branch, DIBBER_DIR)
    }

    /// A merge attempt or PR check came back. A first conflict this attempt:
    /// bring the base into the branch (a PR's conflict flag can be stale) and
    /// otherwise tell the coder exactly which files conflict.
    pub(super) fn after_attempt(&mut self, t: Ticket, pr: bool, step: Result<MergeStep>) {
        let step = match step {
            Ok(MergeStep::Conflict(text)) if !self.updated.contains(t.id()) => {
                match self.update_branch(&t, pr, &text) {
                    Update::Checking => return,
                    Update::Retry if pr => self.push_updated(&t),
                    Update::Retry => return self.merge(t.id()),
                    Update::Conflict(note) => Ok(MergeStep::Conflict(note)),
                }
            }
            other => other,
        };
        self.apply_merge_step(t, step);
    }

    /// Is a ceremony with `run_command` (run in the main checkout) running?
    pub(super) fn commands_in_main_checkout(&self) -> bool {
        self.running
            .keys()
            .filter_map(|k| k.strip_prefix(CEREMONY))
            .any(|name| self.ceremonies.get(name).is_some_and(|c| c.allow_commands))
    }

    /// Merges put off while a ceremony ran commands in the main checkout.
    pub(super) fn retry_deferred_merges(&mut self) {
        if self.commands_in_main_checkout() {
            return;
        }
        for id in std::mem::take(&mut self.deferred_merges) {
            if self.board.get(&id).is_some_and(|t| t.meta.status == Status::Merging) {
                self.merge(&id);
            }
        }
    }

    /// Merge the base into the ticket's branch (in its worktree). Clean and
    /// no checks: retry now. Clean with checks: run them on a helper thread
    /// (`Input::Checked`). Conflicts: what the coder needs to know.
    pub(super) fn update_branch(&mut self, t: &Ticket, pr: bool, conflict: &str) -> Update {
        let id = t.id().to_string();
        self.updated.insert(id.clone());
        let repo = self.cfg.repo.clone();
        let base = if pr { self.base_ref() } else { self.cfg.project.base_branch.clone() };
        let Some(branch) = t.meta.branch.clone() else { return Update::Conflict(conflict.to_string()) };
        let wt = self.worktree_path(&id);
        let merged =
            git::ensure_worktree(&repo, &wt, &branch, &base).and_then(|_| git::merge_into_worktree(&wt, &base));
        match merged {
            Err(e) => Update::Conflict(
                format!("{}\n\nDibber couldn't merge `{base}` into the branch: {e:#}", conflict.trim())
                    .trim()
                    .to_string(),
            ),
            Ok(Err(files)) => Update::Conflict(format!(
                "Work merged since this branch started changes the same lines. Dibber started the merge of \
                 `{base}` in your worktree and left conflict markers in: {}. Resolve them by editing the \
                 files (skill `merge-conflicts`); Dibber finishes the merge when you submit.",
                files.join(", ")
            )),
            // Already has the base: nothing to bring in.
            Ok(Ok(false)) if conflict.is_empty() => Update::Retry,
            Ok(Ok(false)) => Update::Conflict(conflict.to_string()),
            Ok(Ok(true)) if self.cfg.project.checks.is_empty() => Update::Retry,
            Ok(Ok(true)) => {
                self.emit(Event::Info(format!(
                    "{id}: merged {base} into the branch; running the checks before merging"
                )));
                self.run_branch_checks(t, pr, wt, conflict)
            }
        }
    }

    /// Run the project's checks in the ticket's worktree on a helper thread
    /// (`Input::Checked`). Local mode first writes down that they are owed
    /// (the branch commit, in the ticket) so a restart can't skip them.
    pub(super) fn run_branch_checks(&mut self, t: &Ticket, pr: bool, wt: PathBuf, conflict: &str) -> Update {
        let id = t.id().to_string();
        self.checking.insert(id.clone());
        if !pr && let Some(head) = t.meta.branch.as_deref().and_then(|b| git::branch_head(&self.cfg.repo, b)) {
            let mut owing = self.board.get(&id).cloned().unwrap_or_else(|| t.clone());
            owing.meta.checks_owed = Some(head);
            if let Err(e) = self.save(owing, Some(Status::Merging), "dibber", None) {
                self.emit(Event::Error(format!("{id}: couldn't note that its checks are owed: {e:#}")));
            }
        }
        let mut ctx = self.tool_ctx(wt, Some(&id));
        let checks = self.cfg.project.checks.clone();
        let tx = self.tx.clone();
        let ticket = id.clone();
        let spawned = std::thread::Builder::new().name(format!("dibber-{id}-checks")).spawn(move || {
            let (passed, report) = match ctx.start_services() {
                Ok(_) => crate::agent::run_project_checks(&checks, &ctx),
                Err(e) => (false, format!("The checks need the project's services, which didn't start: {e:#}")),
            };
            let _ = tx.send(Input::Checked { ticket, passed, report });
        });
        match spawned {
            Ok(_) => Update::Checking,
            Err(e) => {
                self.checking.remove(&id);
                Update::Conflict(
                    format!("{}\n\nDibber couldn't run the checks: {e}", conflict.trim()).trim().to_string(),
                )
            }
        }
    }

    /// Local mode: did the checks on this branch's current commit never answer
    /// (Dibber stopped while they ran)?
    pub(super) fn checks_owed(&self, t: &Ticket) -> bool {
        let (Some(owed), Some(branch)) = (t.meta.checks_owed.as_deref(), t.meta.branch.as_deref()) else {
            return false;
        };
        !self.cfg.project.checks.is_empty() && git::branch_head(&self.cfg.repo, branch).as_deref() == Some(owed)
    }

    /// Run the owed checks again on the branch as it is (the base is already in it).
    pub(super) fn rerun_owed_checks(&mut self, t: &Ticket) -> Update {
        self.updated.insert(t.id().to_string());
        let Some(branch) = t.meta.branch.clone() else { return Update::Retry };
        let wt = self.worktree_path(t.id());
        let base = self.cfg.project.base_branch.clone();
        if let Err(e) = git::ensure_worktree(&self.cfg.repo, &wt, &branch, &base) {
            return Update::Conflict(format!("Dibber couldn't set up the branch to run its checks: {e:#}"));
        }
        self.emit(Event::Info(format!("{}: running the checks that a restart interrupted, before merging", t.id())));
        self.run_branch_checks(t, false, wt, "")
    }

    /// The checks on a branch Dibber updated finished.
    pub(super) fn checked(&mut self, id: &str, passed: bool, report: String) {
        self.checking.remove(id);
        let Some(mut t) = self.board.get(id).cloned().filter(|t| t.meta.status == Status::Merging) else { return };
        if t.meta.checks_owed.take().is_some() {
            // Answered, pass or fail: nothing is owed any more.
            if let Err(e) = self.save(t.clone(), Some(Status::Merging), "dibber", None) {
                self.emit(Event::Error(format!("{id}: {e:#}")));
            }
        }
        let pr = self.github() || t.meta.pr.is_some();
        if passed && pr {
            let step = self.push_updated(&t);
            self.apply_merge_step(t, step);
        } else if passed {
            self.merge(id);
        } else {
            let base = &self.cfg.project.base_branch;
            let note = format!(
                "Dibber merged `{base}` into the branch (no conflicts, the merge commit is on the branch), \
                 but the checks fail now: the two changes don't work together. If a check fails on \
                 `{base}` too, say so when you answer M1.\n\n{report}"
            );
            self.apply_merge_step(t, Ok(MergeStep::Conflict(note)));
        }
    }

    /// PR mode: push the updated branch; GitHub re-checks it, the next poll sees.
    pub(super) fn push_updated(&mut self, t: &Ticket) -> Result<MergeStep> {
        let branch = t.meta.branch.clone().context("ticket has no branch")?;
        git::push_branch(&self.cfg.repo, &self.cfg.project.github.remote, &branch)?;
        Ok(MergeStep::Waiting)
    }
}
