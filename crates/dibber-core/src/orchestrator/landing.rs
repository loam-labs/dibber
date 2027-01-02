//! Pull requests: polling, GitHub reviews and CI, merge steps, and worktree cleanup.

use super::*;

impl Orchestrator {
    /// Ticket in `merging` and a PR to wait on?
    pub(super) fn awaiting_prs(&self) -> bool {
        self.board.with_status(Status::Merging).any(|t| t.meta.pr.is_some())
    }

    /// Check every open PR once.
    pub(super) fn poll_prs(&mut self) {
        self.next_pr_poll = Instant::now() + Duration::from_secs(self.cfg.project.github.poll_secs.max(5));
        let waiting: Vec<Ticket> = self
            .board
            .with_status(Status::Merging)
            .filter(|t| t.meta.pr.is_some() && !self.checking.contains(t.id()))
            .cloned()
            .collect();
        for mut t in waiting {
            // Your review on GitHub first: a request for changes beats a merge state check.
            if self.read_pr_reviews(&mut t) {
                continue;
            }
            match self.check_pr(&mut t) {
                // Offline or logged out: keep waiting, say so once, try again next poll.
                Err(e) => {
                    if !self.pr_poll_failing {
                        self.emit(Event::Error(format!(
                            "Couldn't check {}'s pull request. Dibber keeps trying. {e:#}",
                            t.id()
                        )));
                    }
                    self.pr_poll_failing = true;
                }
                step => {
                    self.pr_poll_failing = false;
                    self.after_attempt(t, true, step);
                }
            }
        }
    }

    /// PR mode: handle the PM's new reviews on GitHub, oldest first. Returns
    /// true when the ticket left `merging` (changes requested), so the
    /// caller skips the state check. Trouble reading reviews is not worth a
    /// warning: the state check next to it reports a broken `gh`.
    pub(super) fn read_pr_reviews(&mut self, t: &mut Ticket) -> bool {
        let Some(url) = t.meta.pr.clone() else { return false };
        let Ok(reviews) = self.cfg.code_host.reviews(&self.cfg.repo, &url) else { return false };
        let mut changed = false;
        let mut approved = false;
        let seen = t.meta.pr_review_seen;
        for r in reviews.iter().filter(|r| r.id > seen) {
            match workflow::apply_pr_review(t, r) {
                Ok(true) => approved = true,
                Ok(false) => {}
                Err(e) => self.emit(Event::Error(format!("{}: {e:#}", t.id()))),
            }
            changed = true;
            if t.meta.status != Status::Merging {
                break; // the coder has it now; later reviews wait for the next round
            }
        }
        if !changed {
            return false;
        }
        let left = t.meta.status != Status::Merging;
        let id = t.id().to_string();
        if let Err(e) = self.save(t.clone(), Some(Status::Merging), "dibber", None) {
            self.emit(Event::Error(format!("{id}: {e:#}")));
        }
        if approved
            && !left
            && let Err(e) = self.cfg.code_host.merge_pr(&self.cfg.repo, &url)
        {
            self.emit(Event::Error(format!(
                "{id}: you approved {url}, but Dibber couldn't merge it. Merge it on GitHub. {e:#}"
            )));
        }
        left
    }

    /// Save what a merge attempt did. Err = something the human must fix.
    pub(super) fn apply_merge_step(&mut self, mut t: Ticket, step: Result<MergeStep>) {
        let id = t.id().to_string();
        let merged = matches!(step, Ok(MergeStep::Merged(_)));
        let fix = t.meta.trunk_fix;
        if !matches!(step, Ok(MergeStep::Waiting)) {
            self.updated.remove(&id); // this attempt is over, one way or another
        }
        let step = match step {
            Ok(MergeStep::Closed(why)) => Err(anyhow::anyhow!(why)),
            other => other,
        };
        if merged && fix && !self.cfg.project.checks.is_empty() {
            // Merges keep waiting until the check says the fix worked.
            // The marker on the fix makes a restart ask the check again.
            self.trunk_verifying = Some(id.clone());
            t.meta.checks_owed = Some(TRUNK.to_string());
        }
        if let Ok(MergeStep::Blocked(why)) = step {
            return self.hold_merge(&id, why);
        }
        self.unblock_merge(&id);
        let res = match step {
            Ok(MergeStep::Merged(note)) => workflow::apply_merge_result(&mut t, Ok(note), &self.rules),
            Ok(step @ (MergeStep::Conflict(_) | MergeStep::CiFailed(_))) => {
                if matches!(step, MergeStep::CiFailed(_)) {
                    t.meta.approval = None; // the fix may be anything, so you look again
                }
                let (MergeStep::Conflict(text) | MergeStep::CiFailed(text)) = step else { unreachable!() };
                workflow::apply_merge_result(&mut t, Err(text), &self.rules)
            }
            Ok(MergeStep::Waiting | MergeStep::Closed(_) | MergeStep::Blocked(_)) => Ok(()),
            Err(problem) => workflow::escalate(
                &mut t,
                Status::MergeReview,
                Escalation::system(
                    format!("Merging didn't happen: {problem:#}"),
                    "Fix the problem, then approve the merge again?",
                    vec![Choice::new("Back to merge review", "Approve again once fixed", None)],
                ),
            ),
        };
        match res {
            Ok(()) => {
                if let Err(e) = self.save(t, Some(Status::Merging), "dibber", None) {
                    self.emit(Event::Error(format!("{id}: {e:#}")));
                }
            }
            Err(e) => self.emit(Event::Error(format!("{id}: {e:#}"))),
        }
        if merged {
            self.ci_reported.remove(&id);
            // Its setup files may have changed (a walking skeleton, a new manifest): look again.
            self.setup_fp = None;
            // e.g. a local merge means the remote is now behind: warn with steps.
            self.check_setup();
            self.recheck_conflicts();
            // The base branch changed: does it still pass?
            self.check_trunk(&id);
        }
    }

    pub(super) fn merge_locally(&mut self, t: &Ticket) -> Result<MergeStep> {
        let repo = self.cfg.repo.clone();
        let base = self.cfg.project.base_branch.clone();
        let branch = t.meta.branch.clone().context("ticket has no branch")?;
        let state = git::prepare_checkout(&repo, &base, &branch, &format!("{DIBBER_DIR}/"))?;
        if !state.cleaned.is_empty() {
            self.emit(Event::Info(format!(
                "{}: your checkout already held exactly what {} changes in {}, so Dibber reset {} and merged.",
                t.id(),
                t.id(),
                state.cleaned.join(", "),
                if state.cleaned.len() == 1 { "it" } else { "them" }
            )));
        }
        if !state.blockers.is_empty() {
            return Ok(MergeStep::Blocked(state.blockers.join("; ")));
        }
        // Make sure ticket history is committed before merging code.
        self.commit_board(&format!("dibber: {} before merge", t.id()));
        let msg = format!("Merge {}: {}", t.id(), t.meta.title);
        Ok(match git::merge_no_ff(&repo, &branch, &msg)? {
            Ok(sha) => {
                self.cleanup_worktree(t.id(), &branch);
                MergeStep::Merged(format!("{sha} into {base}"))
            }
            // Git saw local files in the way that the check above didn't: still the checkout, not the code.
            Err(text) if git::refused_for_local_files(&text) => {
                MergeStep::Blocked(format!("git won't merge over files in your checkout: {}", text.trim()))
            }
            Err(conflict) => MergeStep::Conflict(conflict),
        })
    }

    /// A local merge waits for your checkout. It stays in `merging`, the
    /// banner says what's in the way, and Dibber looks again every
    /// `BLOCKED_RETRY`: it merges by itself once you commit or undo the edits.
    pub(super) fn hold_merge(&mut self, id: &str, why: String) {
        if self.blocked.get(id) != Some(&why) {
            self.emit(Event::Info(format!("{id} waits to merge: {why}.")));
            self.blocked.insert(id.to_string(), why);
        }
        self.next_blocked_retry = Some(Instant::now() + BLOCKED_RETRY);
        self.sync_blocked();
    }

    /// This ticket's merge got past your checkout, one way or another.
    pub(super) fn unblock_merge(&mut self, id: &str) {
        if self.blocked.remove(id).is_some() {
            self.sync_blocked();
        }
    }

    /// Tell the app what merges wait for, when that changes.
    pub(super) fn sync_blocked(&mut self) {
        if self.blocked.is_empty() {
            self.next_blocked_retry = None;
        }
        let now = blocked_banner(&self.blocked);
        if now != self.blocked_banner {
            if now.is_none() && self.blocked_banner.is_some() {
                self.emit(Event::Info("Your checkout is clear. Merges go ahead.".into()));
            }
            self.blocked_banner = now.clone();
            self.emit(Event::MergesWait(now));
        }
    }

    /// Merges that waited for your checkout look again.
    pub(super) fn retry_blocked_merges(&mut self) {
        self.next_blocked_retry = None;
        let ids: Vec<String> = self.blocked.keys().cloned().collect();
        for id in ids {
            let merging = self.board.get(&id).is_some_and(|t| t.meta.status == Status::Merging);
            if !merging {
                self.unblock_merge(&id);
            } else if !self.checking.contains(&id) {
                self.merge(&id);
            }
        }
        // Some waited elsewhere this time (the trunk, their checks): keep looking.
        if !self.blocked.is_empty() && self.next_blocked_retry.is_none() {
            self.next_blocked_retry = Some(Instant::now() + BLOCKED_RETRY);
        }
    }

    /// Before merges waited for your checkout by themselves, a dirty checkout
    /// sent every merging ticket to Needs human, and answering only went
    /// round again. Put those back in line: they merge, or wait, by themselves now.
    pub(super) fn requeue_checkout_escalations(&mut self) {
        let stuck: Vec<Ticket> = self
            .board
            .with_status(Status::NeedsHuman)
            .filter(|t| t.meta.resume_status == Some(Status::MergeReview))
            .filter(|t| t.meta.escalation.as_ref().is_some_and(|e| e.summary.starts_with(OLD_CHECKOUT_ESCALATION)))
            .cloned()
            .collect();
        for mut t in stuck {
            let note = "Dibber now waits for your checkout by itself, so this needs nothing from you.";
            match workflow::retry_merge(&mut t, note, &self.rules) {
                Ok(_) => {
                    let id = t.id().to_string();
                    if let Err(e) = self.save(t, Some(Status::NeedsHuman), "dibber", None) {
                        self.emit(Event::Error(format!("{id}: {e:#}")));
                    }
                }
                Err(e) => self.emit(Event::Error(format!("{e:#}"))),
            }
        }
    }

    /// After a merge: remove the ticket's worktree and branch. The merge has
    /// happened, so a failure here is a warning, not a reason to un-merge the
    /// ticket. The message names the process holding the folder; Dibber
    /// retries every `STUCK_RETRY` (and at the next start, `sweep_worktrees`).
    pub(super) fn cleanup_worktree(&mut self, id: &str, branch: &str) {
        if let Err(e) = git::remove_worktree(&self.cfg.repo, &self.worktree_path(id), branch) {
            self.emit(Event::Error(format!(
                "{id} is merged, but its worktree couldn't be removed. Dibber keeps trying. {e:#}"
            )));
            if !self.stuck_worktrees.iter().any(|(s, _)| s == id) {
                self.stuck_worktrees.push((id.to_string(), branch.to_string()));
            }
            self.next_stuck_retry = Some(Instant::now() + STUCK_RETRY);
        }
    }

    /// Try again the worktrees that couldn't be removed. Quiet: the failure
    /// was reported once; success is just a folder gone.
    pub(super) fn retry_stuck_worktrees(&mut self) {
        let stuck = std::mem::take(&mut self.stuck_worktrees);
        for (id, branch) in stuck {
            if git::remove_worktree(&self.cfg.repo, &self.worktree_path(&id), &branch).is_err() {
                self.stuck_worktrees.push((id, branch));
            }
        }
        self.next_stuck_retry = (!self.stuck_worktrees.is_empty()).then(|| Instant::now() + STUCK_RETRY);
    }

    /// At startup: remove worktrees left behind by done tickets (a cleanup
    /// that failed, a crash mid-merge). Anything else keeps its worktree and
    /// branch: unmerged work is never deleted here.
    pub(super) fn sweep_worktrees(&self) {
        let _ = git::git(&self.cfg.repo, &["worktree", "prune"]);
        let Ok(entries) = std::fs::read_dir(&self.cfg.worktrees_dir) else { return };
        for e in entries.flatten() {
            let id = e.file_name().to_string_lossy().into_owned();
            let Some(t) = self.board.get(&id).filter(|t| t.meta.status == Status::Done) else { continue };
            let branch = t.meta.branch.clone().unwrap_or_else(|| format!("dibber/{id}"));
            if let Err(e) = git::remove_worktree(&self.cfg.repo, &e.path(), &branch) {
                self.emit(Event::Error(format!("Couldn't remove {id}'s leftover worktree: {e:#}")));
            }
        }
    }

    /// The main checkout must be on the base branch with no stray edits.
    pub(super) fn check_main_checkout(&self) -> Result<()> {
        let base = &self.cfg.project.base_branch;
        let current = git::current_branch(&self.cfg.repo)?;
        if &current != base {
            anyhow::bail!("your main checkout is on '{current}', not '{base}'");
        }
        let dirty = git::dirty_files(&self.cfg.repo, &format!("{DIBBER_DIR}/"))?;
        if !dirty.is_empty() {
            anyhow::bail!("your main checkout has uncommitted changes: {}", dirty.join(", "));
        }
        Ok(())
    }

    /// Push the branch (again: a fix round may have added commits), open a PR
    /// if there isn't one, and check it once right away.
    pub(super) fn open_pr(&mut self, t: &mut Ticket) -> Result<MergeStep> {
        let repo = self.cfg.repo.clone();
        let branch = t.meta.branch.clone().context("ticket has no branch")?;
        git::push_branch(&repo, &self.cfg.project.github.remote, &branch)?;
        let assets = self.publish_shots(t);
        let body = pr_body(t, assets.as_deref());
        match t.meta.pr.clone() {
            None => {
                let url = self.cfg.code_host.open_pr(
                    &repo,
                    &NewPr { branch: &branch, base: &self.cfg.project.base_branch, title: &t.meta.title, body: &body },
                )?;
                t.append_section(sections::SUMMARY, &format!("Opened pull request: {url}"));
                t.meta.pr = Some(url);
            }
            // A fix round: show the new screenshots on the same PR.
            Some(url) if latest_shots(t).is_some() => {
                if let Err(e) = self.cfg.code_host.update_pr_body(&repo, &url, &body) {
                    self.emit(Event::Error(format!("{}: couldn't update the PR description: {e:#}", t.id())));
                }
            }
            Some(_) => {}
        }
        self.check_pr(t)
    }

    /// Push the latest round's screenshots to the `dibber/assets` branch so
    /// the PR can show them. Returns the base URL to link files under
    /// (`.../raw/<commit>`), or None (no shots, not GitHub, push failed: warned).
    pub(super) fn publish_shots(&self, t: &Ticket) -> Option<String> {
        let (round, shots) = latest_shots(t)?;
        let repo = &self.cfg.repo;
        let remote = &self.cfg.project.github.remote;
        let remote_url = git::git(repo, &["remote", "get-url", remote]).ok()?;
        let slug = crate::github::repo_slug(remote_url.trim())?;
        let files: Vec<(String, PathBuf)> = shots
            .iter()
            .flat_map(|s| [&s.before, &s.after])
            .flatten()
            .filter(|p| repo.join(p).is_file())
            .map(|p| (asset_path(t.id(), round, p), repo.join(p)))
            .collect();
        if files.is_empty() {
            return None;
        }
        match git::publish_files(
            repo,
            remote,
            ASSETS_BRANCH,
            &files,
            &format!("{}: screenshots, round {round}", t.id()),
        ) {
            Ok(sha) => Some(format!("https://github.com/{slug}/raw/{sha}")),
            Err(e) => {
                self.emit(Event::Error(format!("{}: couldn't upload screenshots for the PR: {e:#}", t.id())));
                None
            }
        }
    }

    pub(super) fn check_pr(&mut self, t: &mut Ticket) -> Result<MergeStep> {
        let url = t.meta.pr.clone().context("ticket has no pull request")?;
        let base = self.cfg.project.base_branch.clone();
        Ok(match self.cfg.code_host.pr_state(&self.cfg.repo, &url)? {
            PrState::Open { conflicting: false, checks: Checks::None | Checks::Pending | Checks::Passing } => {
                MergeStep::Waiting
            }
            PrState::Open { conflicting: false, checks: Checks::Failing(failed) } => self.ci_failure(t, &url, &failed),
            PrState::Open { conflicting: true, .. } => MergeStep::Conflict(format!(
                "{url} conflicts with {remote}/{base}. In your worktree run `git fetch {remote} {base}` and \
                 `git merge {remote}/{base}`, resolve the conflicts, and run the checks again.",
                remote = self.cfg.project.github.remote
            )),
            PrState::Closed => {
                // Approving the merge again opens a fresh PR.
                t.meta.pr = None;
                MergeStep::Closed(format!("{url} was closed without merging"))
            }
            PrState::Merged { commit } => {
                let branch = t.meta.branch.clone().unwrap_or_default();
                self.cleanup_worktree(t.id(), &branch);
                self.sync_base();
                let commit = commit.map(|c| format!(" as {c}")).unwrap_or_default();
                MergeStep::Merged(format!("{url}{commit} into {base}"))
            }
        })
    }

    /// CI failed on a PR: back to the coder with what failed, once per failure.
    pub(super) fn ci_failure(&mut self, t: &Ticket, url: &str, failed: &[crate::github::FailedCheck]) -> MergeStep {
        // A new push starts new runs, so their links differ. Until they show
        // up the host may still report the old failure: that's not news.
        let key: Vec<&str> =
            failed.iter().map(|f| if f.link.is_empty() { f.name.as_str() } else { f.link.as_str() }).collect();
        let key = key.join(" ");
        if self.ci_reported.get(t.id()) == Some(&key) {
            return MergeStep::Waiting;
        }
        self.ci_reported.insert(t.id().to_string(), key);
        let mut note = format!("Not a conflict: the CI checks on {url} fail.\n");
        for f in failed {
            note.push_str(&format!("\n- `{}` {}", f.name, f.link));
        }
        for f in failed.iter().take(3) {
            if let Ok(Some(log)) = self.cfg.code_host.failed_log(&self.cfg.repo, f) {
                note.push_str(&format!("\n\nEnd of the log of `{}`:\n\n```\n{}\n```", f.name, log.trim_end()));
            }
        }
        note.push_str(
            "\n\nFix the cause on your branch and run the project's checks yourself before submitting again.",
        );
        MergeStep::CiFailed(note)
    }

    /// Best effort: bring merged PRs into the local base branch so you see
    /// the code locally. New tickets fork from the remote anyway, so if this
    /// can't happen (you're on another branch, offline...) nothing breaks.
    pub(super) fn sync_base(&mut self) {
        let remote = self.cfg.project.github.remote.clone();
        let base = self.cfg.project.base_branch.clone();
        if self.check_main_checkout().is_err() || git::fetch(&self.cfg.repo, &remote, &base).is_err() {
            return;
        }
        self.note_remote_board();
        self.commit_board("dibber: tickets before syncing");
        if let Ok(Err(conflict)) = git::merge_upstream(&self.cfg.repo, &format!("{remote}/{base}")) {
            self.emit(Event::Error(format!("Couldn't merge {remote}/{base} into your local {base}: {conflict}")));
        }
    }
}

/// How older versions of Dibber escalated a merge that a dirty checkout stopped.
const OLD_CHECKOUT_ESCALATION: &str = "Merging didn't happen: your main checkout";

/// The banner for merges waiting on your checkout: what is in the way, and which tickets wait.
fn blocked_banner(blocked: &BTreeMap<String, String>) -> Option<String> {
    if blocked.is_empty() {
        return None;
    }
    let mut why: Vec<&str> = blocked.values().flat_map(|w| w.split("; ")).collect();
    why.sort();
    why.dedup();
    let ids: Vec<&str> = blocked.keys().map(String::as_str).collect();
    Some(format!(
        "{} wait{} to merge because of your checkout: {}. Commit or undo that and the merge goes ahead by itself.",
        ids.join(", "),
        if ids.len() == 1 { "s" } else { "" },
        why.join("; ")
    ))
}
