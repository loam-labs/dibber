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
                    "{id}: merging waits until {fix} gets the base branch checks passing again"
                )));
            }
            return;
        }
        if t.meta.pr.is_none() && self.review_together(&t) {
            return; // the reviewer's approval brings it back here
        }
        if self.format_guide(&t) {
            return; // `formatted` carries on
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
            } else if t.meta.kind == Kind::Asset && !self.cfg.project.checks.is_empty() {
                // No agent ran them on this branch, and a linter may well read
                // the art guide or measure the files.
                self.emit(Event::Info(format!("{id}: running the checks on the new images before merging")));
                Some(self.run_checks_before_merge(&t))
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

    /// Work that merged after `t` was reviewed changes the same files. Each was
    /// right alone, and passing checks don't show that they are right together,
    /// so the reviewer tries them once more. A conflict goes to the coder first.
    fn review_together(&mut self, t: &Ticket) -> bool {
        let Some(branch) = t.meta.branch.as_deref() else { return false };
        let (repo, base) = (&self.cfg.repo, self.base_ref());
        if t.meta.tried_together || t.meta.trunk_fix || t.meta.kind == Kind::Asset || t.meta.skill.is_some() {
            return false;
        }
        let Ok(fork) = git::git(repo, &["merge-base", &base, branch]) else { return false };
        let landed = self.landed_beside(t, fork.trim());
        if landed.is_empty() || !self.conflicts(t).is_empty() {
            return false;
        }
        let (id, mut t) = (t.id().to_string(), t.clone());
        let saved = workflow::review_together(&mut t, &landed.join("\n"))
            .and_then(|_| self.save(t, Some(Status::Merging), "dibber", None));
        match saved {
            Ok(_) => self.emit(Event::Info(format!(
                "{id}: newer work changed the same files, so the reviewer tries them together before it merges"
            ))),
            Err(e) => self.emit(Event::Error(format!("{id}: {e:#}"))),
        }
        true
    }

    /// What landed on the base after `from` in files that `t` changes too, one
    /// line each. Tests, lockfiles and Markdown don't count: nearly every
    /// ticket touches them, and the checks read them.
    pub(super) fn landed_beside(&self, t: &Ticket, from: &str) -> Vec<String> {
        let (repo, base) = (&self.cfg.repo, self.base_ref());
        let Some(branch) = t.meta.branch.as_deref() else { return vec![] };
        let (Ok(mine), Ok(landed)) =
            (git::changed_files(repo, &base, branch), git::landed(repo, from, &base, DIBBER_DIR))
        else {
            return vec![];
        };
        let counts =
            |f: &&String| mine.contains(f) && !autonomy::is_test_path(f) && !git::is_lockfile(f) && !f.ends_with(".md");
        landed
            .iter()
            .filter_map(|l| {
                let shared: Vec<String> = l.files.iter().filter(counts).map(|f| format!("`{f}`")).collect();
                let what = l.subject.trim_start_matches("Merge ");
                (!shared.is_empty()).then(|| format!("- {what}. Also changed {}", shared.join(", ")))
            })
            .collect()
    }

    /// Before a review: bring the base into the branch if that is clean, so the
    /// reviewer looks at the app as it will ship. The checks before the merge
    /// are then owed, because the coder ran them without the newer work.
    pub(super) fn review_on_latest(&self, t: &mut Ticket) {
        let Some(branch) = t.meta.branch.clone() else { return };
        let (repo, base, wt) = (&self.cfg.repo, self.base_ref(), self.worktree_path(t.id()));
        if !git::branch_exists(repo, &branch)
            || !git::base_moved(repo, &base, &branch, DIBBER_DIR)
            || !self.conflicts(t).is_empty()
            || git::ensure_worktree(repo, &wt, &branch, &base).is_err()
            || !git::dirty_files(&wt, &format!("{DIBBER_DIR}/")).is_ok_and(|d| d.is_empty())
        {
            return;
        }
        if matches!(git::merge_into_worktree(&wt, &base), Ok(Ok(true))) {
            t.meta.checks_owed = git::branch_head(repo, &branch);
            self.emit(Event::Info(format!("{}: merged {base} into the branch before the review", t.id())));
        }
    }

    /// Dibber wrote the art guide on this branch, and no coder ran the project's
    /// formatter over it: do that first, or a formatter that checks Markdown
    /// turns the base branch red. Runs on a helper thread, once a ticket.
    fn format_guide(&mut self, t: &Ticket) -> bool {
        let (id, format) = (t.id().to_string(), self.cfg.project.format.clone());
        if t.meta.kind != Kind::Asset || format.is_empty() || self.guide_formatted.contains(&id) {
            return false;
        }
        let Some(branch) = t.meta.branch.clone() else { return false };
        let (base, wt) = (self.base_ref(), self.worktree_path(&id));
        let guide = format!("{}/{}", crate::assets::styles::GUIDE, crate::skills::SKILL_FILE);
        let wrote = git::changed_files(&self.cfg.repo, &base, &branch)
            .is_ok_and(|files| files.iter().any(|f| f.ends_with(&guide)));
        if !wrote || git::ensure_worktree(&self.cfg.repo, &wt, &branch, &base).is_err() {
            return false;
        }
        self.guide_formatted.insert(id.clone());
        let mut ctx = self.tool_ctx(wt, Some(&id));
        let (tx, ticket) = (self.tx.clone(), id.clone());
        let spawned = std::thread::Builder::new().name(format!("dibber-{id}-format")).spawn(move || {
            if ctx.start_services().is_ok() {
                crate::agent::format_project(&format, &ctx);
            }
            let _ = tx.send(Input::Formatted { ticket });
        });
        let started = spawned.is_ok();
        if started {
            self.checking.insert(id);
        }
        started
    }

    /// The formatter is done with the art guide: commit what it changed and merge.
    pub(super) fn formatted(&mut self, id: &str) {
        self.checking.remove(id);
        if self.board.get(id).is_none_or(|t| t.meta.status != Status::Merging) {
            return;
        }
        let msg = format!("{id}: Format the art guide\n\nAssisted-by: Dibber");
        if let Err(e) = git::commit_work(&self.worktree_path(id), &msg) {
            self.emit(Event::Info(format!("{id}: the formatted art guide couldn't be committed: {e:#}")));
        }
        self.merge(id);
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
                    "{id}: merged {base} into the branch. Running the checks before merging"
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
        let images = t.meta.kind == Kind::Asset;
        let spawned = std::thread::Builder::new().name(format!("dibber-{id}-checks")).spawn(move || {
            let (passed, report) = match ctx.start_services() {
                Ok(_) => {
                    if images {
                        crate::agent::install_packages(&ctx);
                    }
                    crate::agent::run_project_checks(&checks, &ctx)
                }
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
        self.emit(Event::Info(format!("{}: running the checks that a restart interrupted, before merging", t.id())));
        self.run_checks_before_merge(t)
    }

    /// Run the checks on a branch that has the base in it already.
    fn run_checks_before_merge(&mut self, t: &Ticket) -> Update {
        self.updated.insert(t.id().to_string());
        let Some(branch) = t.meta.branch.clone() else { return Update::Retry };
        let wt = self.worktree_path(t.id());
        let base = self.cfg.project.base_branch.clone();
        if let Err(e) = git::ensure_worktree(&self.cfg.repo, &wt, &branch, &base) {
            return Update::Conflict(format!("Dibber couldn't set up the branch to run its checks: {e:#}"));
        }
        self.run_branch_checks(t, false, wt, "")
    }

    /// The files this ticket's branch would conflict in, if it merged now.
    pub(super) fn conflicts(&self, t: &Ticket) -> Vec<String> {
        let Some(branch) = t.meta.branch.as_deref() else { return vec![] };
        git::conflicts(&self.cfg.repo, &self.base_ref(), branch, DIBBER_DIR)
    }

    /// Something merged: say on the tickets that wait for your approval
    /// whether they still merge.
    pub(super) fn recheck_conflicts(&mut self) {
        let waiting: Vec<Ticket> = self.board.with_status(Status::MergeReview).cloned().collect();
        for mut t in waiting {
            let now = self.conflicts(&t);
            if now == t.meta.conflicts {
                continue;
            }
            t.meta.conflicts = now;
            let id = t.id().to_string();
            if let Err(e) = self.save(t, Some(Status::MergeReview), "dibber", None) {
                self.emit(Event::Error(format!("{id}: {e:#}")));
            }
        }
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
        } else if t.meta.kind == Kind::Asset {
            // Nobody can draw a check green, so this is for you.
            let why = format!("the project's checks fail on the branch with these images.\n\n{report}");
            self.apply_merge_step(t, Err(anyhow::anyhow!(why)));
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
