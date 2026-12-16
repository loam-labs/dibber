//! Trunk health: checking the base branch after merges and holding merges while it is red.

use super::*;

impl Orchestrator {
    // ---------------- trunk health ----------------
    //
    // A merge can land green and still leave the base branch red (checks that
    // only fail together, a flaky test, a stale lockfile). After every merge
    // the project's checks run on the base branch, in a worktree of their own.
    // Red files one bug ticket at the top of To do; until it merges, other
    // tickets wait in `merging`. The hold is "an open trunk-fix ticket", so it
    // survives a restart without a state file of its own.

    /// The trunk-fix ticket merges wait for: the open one, or the one that
    /// just merged and whose check hasn't answered.
    pub(super) fn trunk_hold(&self) -> Option<String> {
        self.board
            .all()
            .find(|t| t.meta.trunk_fix && !matches!(t.meta.status, Status::Done | Status::Dismissed))
            .map(|t| t.id().to_string())
            .or_else(|| self.trunk_verifying.clone())
    }

    /// Tell the app when the hold starts or ends; when it ends, merges that waited retry.
    pub(super) fn sync_trunk(&mut self) {
        let now = self.trunk_hold().and_then(|fix| {
            let title = self.board.get(&fix)?.meta.title.clone();
            Some(TrunkRed { fix, title })
        });
        if now == self.trunk_banner {
            return;
        }
        if now.is_none() {
            self.held.clear();
            self.trunk_retry = true;
            self.emit(Event::Info("The base branch passes its checks again. Merges resume.".into()));
        }
        self.trunk_banner = now.clone();
        self.emit(Event::Trunk(now));
    }

    /// Merging tickets that waited for the trunk try again (not from inside `save`).
    pub(super) fn retry_held_merges(&mut self) {
        if !std::mem::take(&mut self.trunk_retry) {
            return;
        }
        let waiting: Vec<String> = self
            .board
            .with_status(Status::Merging)
            .filter(|t| t.meta.pr.is_none())
            .map(|t| t.id().to_string())
            .collect();
        for id in waiting {
            self.merge(&id);
        }
    }

    /// Run the checks on the newest base branch (a merge by `after` just landed).
    /// One at a time: a merge that lands meanwhile only asks for one more run.
    pub(super) fn check_trunk(&mut self, after: &str) {
        if self.cfg.project.checks.is_empty() {
            return;
        }
        if self.trunk_running {
            self.trunk_next = Some(after.to_string());
            return;
        }
        let wt = self.cfg.worktrees_dir.join(TRUNK);
        let base = self.base_ref();
        let commit = match git::detached_worktree(&self.cfg.repo, &wt, &base) {
            Ok(c) => c,
            Err(e) => {
                self.trunk_verifying = None; // no answer is coming
                return self.emit(Event::Error(format!("Couldn't check the base branch after {after}: {e:#}")));
            }
        };
        self.trunk_running = true;
        let mut ctx = self.tool_ctx(wt.clone(), Some(TRUNK));
        // The project's setup (e.g. `npm ci`) first: without dependencies the
        // checks would fail on a perfectly good base.
        let setup = self.cfg.project.preview.setup.trim().to_string();
        let checks: Vec<String> =
            (!setup.is_empty()).then_some(setup).into_iter().chain(self.cfg.project.checks.iter().cloned()).collect();
        let (tx, after_id) = (self.tx.clone(), after.to_string());
        let spawned = std::thread::Builder::new().name("dibber-trunk-checks".into()).spawn(move || {
            let (mut passed, mut report) = match ctx.start_services() {
                Ok(_) => crate::agent::run_project_checks(&checks, &ctx),
                Err(e) => (false, format!("The checks need the project's services, which didn't start: {e:#}")),
            };
            // Green, but a fresh checkout doesn't stay as committed (a lockfile
            // that doesn't match its manifest, a generated file out of date):
            // every install would leave the same edit behind, so it's a red trunk too.
            let drift = git::modified_tracked(&wt, &format!("{DIBBER_DIR}/")).unwrap_or_default();
            if passed && !drift.is_empty() {
                passed = false;
                report = drift_report(&drift);
            }
            let _ = tx.send(Input::TrunkChecked { after: after_id, commit, passed, report });
        });
        if let Err(e) = spawned {
            self.trunk_running = false;
            self.trunk_verifying = None;
            self.emit(Event::Error(format!("Couldn't run the checks on the base branch: {e}")));
        }
    }

    pub(super) fn trunk_checked(&mut self, after: &str, commit: &str, passed: bool, report: String) {
        self.trunk_running = false;
        self.services_down(TRUNK);
        if let Some(next) = self.trunk_next.take() {
            return self.check_trunk(&next); // this answer is about an older base
        }
        let verified = self.trunk_verifying.take();
        let open =
            self.board.all().find(|t| t.meta.trunk_fix && !matches!(t.meta.status, Status::Done | Status::Dismissed));
        let open = open.map(|t| t.id().to_string());
        let res = match (passed, open) {
            (true, Some(fix)) => self.trunk_fixed_elsewhere(&fix, commit),
            (true, None) => Ok(()),
            (false, open) => self.trunk_red(after, commit, &report, open),
        };
        if let Err(e) = res {
            self.emit(Event::Error(format!("Trunk check after {after}: {e:#}")));
        }
        self.sync_trunk();
        // The check answered, so a restart needn't ask again (after the hold is settled above).
        if let Some(mut fix) = verified.and_then(|id| self.board.get(&id).cloned())
            && fix.meta.checks_owed.take().is_some()
            && let Err(e) = self.save(fix, Some(Status::Done), "dibber", None)
        {
            self.emit(Event::Error(format!("Couldn't clear the trunk check marker: {e:#}")));
        }
    }

    /// Green while a fix ticket is still open (someone fixed the base by hand).
    /// Not started yet: dismiss it. Already in flight: leave it, merges keep
    /// waiting until it lands or you dismiss it.
    pub(super) fn trunk_fixed_elsewhere(&mut self, fix: &str, commit: &str) -> Result<()> {
        let Some(mut t) = self.board.get(fix).cloned() else { return Ok(()) };
        let from = t.meta.status;
        if !matches!(from, Status::Todo | Status::Backlog) || self.running.contains_key(fix) {
            self.emit(Event::Info(format!(
                "The base branch passes its checks again at {commit}, but {fix} is already under way. Merges wait until it lands or you dismiss it."
            )));
            return Ok(());
        }
        let reason = format!("the base branch passes its checks again at {commit} without it");
        workflow::apply_human(&mut t, HumanAction::Dismiss { reason }, &self.rules)?;
        self.save(t, Some(from), "dibber", None)
    }

    /// The base is red: file the fix ticket, or add the new report to the open one.
    pub(super) fn trunk_red(&mut self, after: &str, commit: &str, report: &str, open: Option<String>) -> Result<()> {
        let base = self.cfg.project.base_branch.clone();
        if let Some(mut t) = open.and_then(|id| self.board.get(&id).cloned()) {
            let from = t.meta.status;
            t.append_section(
                sections::CONTEXT,
                &format!("**Still red after {after}** (`{base}` at {commit}):\n\n{}", report.trim()),
            );
            return self.save(t, Some(from), "dibber", None);
        }
        // Red after a merge Dibber approved for you: its gate trusted too much.
        let auto = self
            .board
            .get(after)
            .and_then(|t| t.section(sections::REVIEW_LOG))
            .is_some_and(|log| log.contains("Approved by Dibber for you"));
        if auto {
            self.record_trust(trust::GateKind::Merge, after, trust::Outcome::Red);
            self.tighten_gate(
                trust::GateKind::Merge,
                &format!("the base branch went red after {after}, which Dibber approved for you"),
            );
        }
        let id = self.board.next_id(Kind::Task);
        let mut t = Ticket::new(&id, format!("Checks fail on the base branch after {after}"), Kind::Task, Status::Todo);
        t.meta.trunk_fix = true;
        t.meta.size = Some(crate::ticket::Size::S);
        // Top of To do: a manual rank beats every score, and agents take To do tickets as they are.
        t.meta.priority = Some(Priority {
            value: 5,
            risk: 5,
            confidence: 1.0,
            rank_override: Some(0),
            class: Some(PriorityClass::Bug),
        });
        t.set_section(
            sections::GOAL,
            format!(
                "The project's checks fail on `{base}` (at {commit}) after {after} merged. Make them pass again. \
                 Other merges wait until this one lands."
            ),
        );
        t.set_section(
            sections::ACCEPTANCE,
            format!("- GIVEN `{base}` with your change WHEN the project's checks run THEN they all pass"),
        );
        t.set_section(
            sections::CONTEXT,
            format!(
                "Dibber ran the checks on `{base}` right after {after} merged:\n\n{}\n\n\
                 Find out why (the merge of {after} is the first suspect, but a flaky or environment-dependent \
                 check is possible) and fix the cause. Don't weaken or delete a check to make it pass.",
                report.trim()
            ),
        );
        // A missing tool is setup's business: rerun it too. Whichever lands
        // first turns the trunk green, and the other finds nothing to do.
        let setup = onboarding::missing_tool(report) && !self.onboarding_held();
        if setup {
            t.append_section(
                sections::CONTEXT,
                "This looks like a missing tool or dependency, not a code bug: Dibber is running the project \
                 setup again too. If the fix is an install step, put it in the project's setup.",
            );
        }
        self.save(t, None, "dibber", None)?;
        self.emit(Event::Info(format!(
            "Checks fail on the base branch after {after}. {id} is at the top of To do, and merges wait for it."
        )));
        if setup && let Err(e) = self.start_onboarding(onboarding::Why::Broken) {
            self.emit(Event::Info(format!("Couldn't start the setup run for the red trunk: {e:#}")));
        }
        Ok(())
    }
}

/// What the trunk-fix ticket is told when the checks pass but a fresh
/// checkout doesn't stay as committed.
fn drift_report(files: &[String]) -> String {
    format!(
        "The checks pass, but running the project's setup and checks on a fresh checkout changes files that \
         are committed: {}. Every install leaves the same edit behind, in every checkout. Commit the version the \
         setup produces, for example a lockfile regenerated to match its manifest, so a fresh checkout stays clean. \
         Don't add the files to .gitignore.",
        files.join(", ")
    )
}
