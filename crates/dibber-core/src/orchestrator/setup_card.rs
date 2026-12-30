//! Onboarding: the one setup run of a new project and the card you approve.

use super::*;

impl Orchestrator {
    // ---------------- onboarding ----------------

    /// Time for the setup run to start by itself, and why? Git is usable, no
    /// setup run, card or setup-fix ticket is in flight, a failed run's
    /// backoff has passed, and the base branch needs it (`onboarding::due`).
    /// Can't start the setup run on its own now: off, no code, already going,
    /// backing off, or something already waits for you or the agents.
    pub(super) fn onboarding_held(&self) -> bool {
        !self.cfg.onboard
            || !self.setup.code_ready
            || self.onboarding_busy
            || self.running.contains_key(ONBOARD)
            || self.onboard_next.is_some_and(|t| Instant::now() < t)
            || self.setup_card_waiting()
            || self
                .board
                .all()
                .any(|t| t.meta.setup_fix.is_some() && !matches!(t.meta.status, Status::Done | Status::Dismissed))
    }

    pub(super) fn onboarding_due(&mut self) -> Option<onboarding::Why> {
        if self.onboarding_held() {
            return None;
        }
        let fp = self.setup_fingerprint();
        match onboarding::due(&self.cfg.project, &fp) {
            onboarding::Due::Run(why) => Some(why),
            onboarding::Due::No => None,
            onboarding::Due::Baseline => {
                self.mark_onboarded(&fp);
                None
            }
        }
    }

    /// Is a setup card waiting for you?
    pub(super) fn setup_card_waiting(&self) -> bool {
        self.board.all().any(|t| t.meta.status == Status::Backlog && t.meta.setup.is_some())
    }

    /// The base branch's setup fingerprint, read again when it is stale.
    pub(super) fn setup_fingerprint(&mut self) -> onboarding::Fingerprint {
        if let Some((at, fp)) = &self.setup_fp
            && at.elapsed() < SETUP_FP_TTL
        {
            return fp.clone();
        }
        let fp = onboarding::fingerprint(&self.cfg.repo, &self.base_ref());
        self.setup_fp = Some((Instant::now(), fp.clone()));
        fp
    }

    /// Remember the base the setup run looked at: it starts again by itself
    /// only when the setup files change from this.
    pub(super) fn mark_onboarded(&mut self, fp: &onboarding::Fingerprint) {
        match onboarding::mark_done(&self.cfg.repo, &fp.hash) {
            Ok(()) => {
                self.cfg.project.onboarding.done = chrono::Local::now().format("%Y-%m-%d").to_string();
                self.cfg.project.onboarding.fingerprint = fp.hash.clone();
                self.commit_board("dibber: project setup recorded");
            }
            Err(e) => self.emit(Event::Error(format!("couldn't record that the setup ran: {e:#}"))),
        }
    }

    /// The setup run ended well (a card, or nothing new): record its base, reset the retries.
    pub(super) fn setup_succeeded(&mut self) {
        self.onboard_failures.clear();
        self.onboard_next = None;
        if let Some((_, fp)) = self.onboard_run.take() {
            self.mark_onboarded(&fp);
        }
        // The trunk may have been red for want of a tool the setup now provides.
        if self.trunk_banner.is_some() {
            self.check_trunk("the setup run");
        }
    }

    /// The setup run failed (or couldn't start). Retry with backoff; when it
    /// keeps failing, hand it to the agents as one setup-fix ticket. Never a
    /// "try again" button: nothing here is yours to do.
    pub(super) fn setup_failed(&mut self, why: String) {
        let looked_at = self.onboard_run.take().map(|(_, fp)| fp);
        self.onboard_failures.push(why.clone());
        let tries = u32::try_from(self.onboard_failures.len()).unwrap_or(u32::MAX);
        if let Some(wait) = onboarding::retry_after(tries) {
            self.onboard_next = Some(Instant::now() + wait);
            let mins = wait.as_secs().div_ceil(60);
            self.emit(Event::Info(format!(
                "The project setup run failed: {why}. Dibber tries again in {mins} min, attempt {tries} of {}.",
                onboarding::TRIES
            )));
            return;
        }
        let errors = std::mem::take(&mut self.onboard_failures);
        self.onboard_next = None;
        let fp = looked_at.unwrap_or_else(|| self.setup_fingerprint());
        let fixes = self.board.all().filter_map(|t| {
            t.meta.setup_fix.as_deref().map(|h| (h, !matches!(t.meta.status, Status::Done | Status::Dismissed), t.id()))
        });
        match onboarding::fix_for(&fp.hash, fixes) {
            onboarding::Fix::File => {
                let id = self.board.next_id(Kind::Task);
                let t = onboarding::fix_ticket(id.clone(), &fp.hash, &errors);
                match self.save(t, None, "dibber", None) {
                    Ok(()) => self.emit(Event::Info(format!(
                        "The project setup run failed {tries} times: {id} asks the agents to make the project's \
                         setup work. Setup runs again when it merges."
                    ))),
                    Err(e) => self.emit(Event::Error(format!("couldn't file the setup-fix ticket: {e:#}"))),
                }
            }
            onboarding::Fix::Open(_) => {}
            onboarding::Fix::GiveUp => {
                // The agents already tried: no rerun until the setup files change,
                // and you decide whether they try again (once per tree).
                self.mark_onboarded(&fp);
                if self
                    .board
                    .all()
                    .any(|t| t.meta.setup_fix.as_deref() == Some(&fp.hash) && t.meta.escalation.is_some())
                {
                    return;
                }
                let id = self.board.next_id(Kind::Task);
                let t = onboarding::fix_decision(id.clone(), &fp.hash, &errors);
                if let Err(e) = self.save(t, None, "dibber", None) {
                    self.emit(Event::Error(format!("couldn't file the setup decision: {e:#}")));
                }
            }
        }
    }

    /// Start the setup run: a read-only look at the main checkout (plus the
    /// web) that ends in a proposal. Its commands are run after it ends.
    pub(super) fn start_onboarding(&mut self, why: onboarding::Why) -> Result<()> {
        self.ensure_model_up()?;
        if self.running.contains_key(ONBOARD) || self.onboarding_busy {
            anyhow::bail!("the setup run is already going");
        }
        if self.setup_card_waiting() {
            anyhow::bail!("a setup proposal is already waiting for you: decide on it first (it is in your Inbox)");
        }
        let fp = self.setup_fingerprint();
        self.onboard_run = Some((why, fp));
        let repo = self.cfg.repo.clone();
        let project = &self.cfg.project;
        let spec = roles::build(Role::Onboarder, &repo, project)?;
        let provider = (self.cfg.providers)(&ModelPick::Role { role: Role::Onboarder, ticket_tier: None })?;
        let model = provider.model_name();
        let cancel = Arc::new(AtomicBool::new(false));
        let mut ctx = self.tool_ctx(repo.clone(), None);
        ctx.cancel = cancel.clone();
        let job = Job {
            input: RunInput {
                ticket_markdown: onboarding::brief(&repo, project),
                attachments: vec![],
                images: vec![],
                open_items: vec![],
                red_green: None,
            },
            max_turns: project.max_turns.get(Role::Onboarder.as_str()).copied().unwrap_or(onboarding::TURNS),
            spec,
            provider,
            model: model.clone(),
            ctx,
            transcript: repo
                .join(DIBBER_DIR)
                .join("runs")
                .join(ONBOARD)
                .join(format!("{}-onboarder.jsonl", Utc::now().format("%Y%m%d-%H%M%S"))),
            images: None,
            first_look: None,
        };
        let run = self.track(ONBOARD, Role::Onboarder, cancel);
        self.emit(Event::RunStarted { ticket: ONBOARD.to_string(), role: Role::Onboarder, model });
        self.emit(Event::Info(
            "Setting up the project: reading the repository to propose its checks and how to run it.".into(),
        ));
        std::thread::Builder::new().name("dibber-onboarding".into()).spawn({
            let tx = self.tx.clone();
            move || job.run(ONBOARD.to_string(), run, tx)
        })?;
        Ok(())
    }

    /// The setup run ended. A proposal gets its commands run (on a helper
    /// thread, in a clean copy of the base branch) before it becomes a card.
    pub(super) fn finish_onboarding(&mut self, outcome: Outcome, usage: Usage, model: String) -> Result<()> {
        let running = self.running.remove(ONBOARD);
        let outcome_text = outcome_name(&outcome);
        self.emit(Event::RunFinished { ticket: ONBOARD.to_string(), role: Role::Onboarder, outcome: outcome_text });
        match outcome {
            // Not run: it is due again once the model server is back.
            Outcome::ModelProblem { .. } => self.onboard_run = None,
            Outcome::ProposeSetup(draft) => {
                let draft = *draft;
                self.onboarding_busy = true;
                self.emit(Event::Info(
                    "Running the proposed setup and checks in a clean copy of the base branch...".into(),
                ));
                let repo = self.cfg.repo.clone();
                let tree = self.cfg.worktrees_dir.join(ONBOARD_TREE);
                let base = self.base_ref();
                // The scrubbed environment, like the trunk check. No services: the card says so.
                let mut ctx = self.tool_ctx(tree.clone(), None);
                let slug = self.project_slug();
                let tx = self.tx.clone();
                let spawned = std::thread::Builder::new().name("dibber-onboarding-verify".into()).spawn({
                    let (draft, model, usage, tx) = (draft.clone(), model, usage, tx.clone());
                    move || {
                        let ran = match git::detached_worktree(&repo, &tree, &base) {
                            Ok(_) => {
                                // The base's own dev container, or the proposed one (no services here).
                                onboarding::stage_devcontainer(&draft, &tree);
                                ctx.find_toolchain(&slug, ONBOARD_TREE);
                                let _ = ctx.start_services();
                                onboarding::verify(&draft, &ctx)
                            }
                            Err(e) => onboarding::not_verified(
                                &draft,
                                &format!("not run: no clean copy to run it in ({e:#})"),
                            ),
                        };
                        let _ = tx.send(Input::SetupVerified { draft: Box::new(draft), ran, model, usage });
                    }
                });
                if let Err(e) = spawned {
                    // Still worth showing: the proposal, with nothing verified.
                    self.onboarding_busy = false;
                    let ran =
                        onboarding::not_verified(&draft, &format!("not run: couldn't start a helper thread ({e})"));
                    self.setup_verified(draft, ran, String::new(), Usage::default())?;
                }
            }
            Outcome::Cancelled => match running {
                // Stopped by you: that is an answer. It runs again when the setup files change.
                Some(r) if r.by_user => {
                    self.setup_succeeded();
                    self.emit(Event::Info(
                        "The setup run was stopped. It runs again when the project's setup files change.".into(),
                    ));
                }
                Some(r) if r.stalled.is_some() => {
                    let why = r.stalled.map(|(w, _)| w).unwrap_or_default();
                    self.setup_failed(format!("stopped by the watchdog: {why}"));
                }
                // Shutting down: it is due again next time.
                _ => self.onboard_run = None,
            },
            Outcome::Failed { error } => self.setup_failed(error),
            other => self.setup_failed(format!("it ended without a proposal ({})", outcome_name(&other))),
        }
        Ok(())
    }

    /// The proposed commands have been run: the whole setup becomes one card.
    pub(super) fn setup_verified(
        &mut self,
        draft: onboarding::SetupDraft,
        ran: Vec<onboarding::Ran>,
        model: String,
        usage: Usage,
    ) -> Result<()> {
        self.onboarding_busy = false;
        let rerun = matches!(self.onboard_run, Some((onboarding::Why::Changed | onboarding::Why::Broken, _)));
        if rerun && !onboarding::worth_a_card(&self.cfg.repo, &self.cfg.project, &draft, &ran) {
            self.setup_succeeded();
            self.emit(Event::Info(
                "The setup files changed. Setup found nothing to update, and everything passes.".into(),
            ));
            return Ok(());
        }
        // Right after the walking skeleton, the stack is the one you chose and
        // every command just passed: nothing is left to decide, so it applies.
        let after_skeleton = matches!(self.onboard_run, Some((onboarding::Why::New, _)))
            && self.board.all().any(|t| roles::is_skeleton(t) && t.meta.status == Status::Done)
            && !ran.is_empty()
            && ran.iter().all(|r| r.verdict == onboarding::Verdict::Passed);
        // Code diagnostics for agents change nothing that runs: no need to ask.
        let tooling_only = rerun && onboarding::only_agent_tooling(&self.cfg.repo, &self.cfg.project, &draft, &ran);
        let id = self.board.next_id(Kind::Proposal);
        let card = onboarding::card(&self.cfg.repo, id.clone(), &self.cfg.project, &draft, &ran);
        self.save(card.clone(), None, "agent:onboarder", Some((&model, &usage)))?;
        self.setup_succeeded();
        if tooling_only {
            let mut t = card;
            t.append_section(
                sections::SUMMARY,
                "Applied automatically because it only gives agents code diagnostics and changes nothing that runs.",
            );
            workflow::move_to(&mut t, Status::Merging)?;
            self.apply_setup(&mut t)?;
            self.save(t, Some(Status::Backlog), "dibber", None)?;
            self.emit(Event::Info(format!(
                "{id}: agents now get code diagnostics as they edit. Change this in Settings."
            )));
            return Ok(());
        }
        if after_skeleton {
            let mut t = card;
            t.append_section(
                sections::SUMMARY,
                "Applied automatically because the walking skeleton merged and every command passed.",
            );
            workflow::move_to(&mut t, Status::Merging)?;
            self.apply_setup(&mut t)?;
            self.save(t, Some(Status::Backlog), "dibber", None)?;
            self.emit(Event::Info(format!(
                "{id}: the project's checks and Run button are set up. Change them in Settings."
            )));
            return Ok(());
        }
        self.emit(Event::Info(format!("{id}: the project's setup is waiting for you in the Inbox.")));
        Ok(())
    }

    /// You approved the setup card (now `merging`): write its settings to
    /// project.toml and file the AGENTS.md chore, then finish the card. The
    /// chore is a normal ticket, so the file is built on a branch and merged.
    pub(super) fn apply_setup(&mut self, t: &mut Ticket) -> Result<()> {
        let draft = t.meta.setup.clone().context("this ticket has no setup to apply")?;
        let repo = self.cfg.repo.clone();
        let said = onboarding::apply(&repo, &draft)?;
        t.append_section(sections::SUMMARY, &said);
        // What the agents and the Run button use from now on.
        let fresh = ProjectConfig::load(&repo)?;
        self.cfg.project.checks = fresh.checks;
        self.cfg.project.preview = fresh.preview;
        self.cfg.project.services = fresh.services;
        self.cfg.project.format = fresh.format;
        self.cfg.project.lsp = fresh.lsp;
        self.emit_app(self.app_state.clone()); // the Run button may work now
        if onboarding::wants_agents_chore(&repo, &draft, self.board.all()) {
            let chore_id = self.board.next_id(Kind::Chore);
            self.save(onboarding::agents_chore(chore_id.clone(), &draft), None, "dibber", None)?;
            t.append_section(
                sections::SUMMARY,
                &format!(
                    "Filed {chore_id}: {}. Agents add it on a branch and it merges like any change.",
                    onboarding::AGENTS_TITLE
                ),
            );
        }
        if onboarding::wants_devcontainer_chore(&repo, &draft, self.board.all()) {
            let chore_id = self.board.next_id(Kind::Chore);
            self.save(onboarding::devcontainer_chore(chore_id.clone(), &draft), None, "dibber", None)?;
            t.append_section(
                sections::SUMMARY,
                &format!(
                    "Filed {chore_id}: {}. Agents add it on a branch and it merges like any change.",
                    onboarding::DEVCONTAINER_TITLE
                ),
            );
        }
        workflow::move_to(t, Status::Done)
    }
}
