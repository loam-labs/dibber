//! Commands from the UI: what each one does, plus pausing.

use super::*;

impl Orchestrator {
    // ---------------- dismissing ----------------

    /// A dismissed ticket's worktree goes, but its work stays on its branch:
    /// anything uncommitted is committed first, and the branch is kept, so
    /// bringing the ticket back picks up where it was.
    fn park_worktree(&mut self, id: &str) {
        let path = self.worktree_path(id);
        if !path.join(".git").exists() {
            return;
        }
        let msg = format!("{id}: work in progress when it was dismissed\n\nAssisted-by: Dibber");
        let result =
            git::commit_work(&path, &msg).and_then(|_| git::remove_worktree(&self.cfg.repo, &path, "dibber/_none"));
        if let Err(e) = result {
            self.emit(Event::Error(format!("{id} is dismissed, but its worktree is still there: {e:#}")));
        }
    }

    /// Dismiss a request and file what you first asked as a new one.
    fn ask_again(&mut self, id: &str) -> Result<()> {
        let t = self.board.get(id).cloned().context("no such ticket")?;
        if t.meta.kind != Kind::Request {
            anyhow::bail!("{id} is not a request");
        }
        let asked = t
            .section(sections::CONVERSATION)
            .and_then(|c| c.split("**You:**").nth(1))
            .map(|first| first.split("\n**").next().unwrap_or(first).trim().to_string())
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| t.meta.title.clone());
        let reason = "Dismissed to ask again from the start.".to_string();
        self.command(Command::Human { ticket: id.to_string(), action: HumanAction::Dismiss { reason } })?;
        self.command(Command::NewRequest { title: t.meta.title.clone(), text: asked })
    }

    // ---------------- commands from the UI ----------------

    pub(super) fn command(&mut self, c: Command) -> Result<()> {
        match c {
            Command::NewRequest { title, text } => {
                let text = crate::ticket::clean_pasted(&text);
                let title = if title.trim().is_empty() { crate::ticket::request_title(&text) } else { title };
                let mut t = Ticket::new(self.board.next_id(Kind::Request), title.trim(), Kind::Request, Status::Intake);
                t.append_section(sections::CONVERSATION, &format!("**You:** {text}"));
                self.save(t, None, "human", None)?;
            }
            Command::Human { ticket, action } => {
                if self.running.contains_key(&ticket) {
                    anyhow::bail!("{ticket} is being worked on by an agent; stop it first");
                }
                // A request goes with its open tickets: check them all before anything moves.
                let dismissing = matches!(action, HumanAction::Dismiss { .. });
                let kids = if dismissing {
                    workflow::open_children(&ticket, self.board.all(), |k| self.running.contains_key(k))?
                } else {
                    vec![]
                };
                let mut t = self.board.get(&ticket).cloned().context("no such ticket")?;
                let from = t.meta.status;
                let decision = decisions::from_action(&t, &action, Utc::now());
                let effect = workflow::apply_human(&mut t, action, &self.rules)?;
                // Kept for the docs gardener's ADRs; a failed write never blocks the decision.
                if let Some(d) = decision
                    && let Err(e) = decisions::append(&self.cfg.repo, &d)
                {
                    self.emit(Event::Error(format!("recording the decision failed: {e:#}")));
                }
                // Change the skills before the ticket moves on: if that fails,
                // the proposal stays in the backlog.
                if let Effect::ApplySkill(change) = &effect {
                    self.apply_skill(&mut t, change)?;
                }
                // Same for a setup card: project.toml is written first, the ticket is done after.
                if effect == Effect::ApplySetup {
                    self.apply_setup(&mut t)?;
                }
                // A reply to a walkthrough: file the follow-up first, so the request can name it.
                if let Effect::FollowUp(reply) = &effect {
                    let follow = self.file_follow_up(&t, reply)?;
                    t.append_section(sections::WALKTHROUGH, &format!("Follow-up filed as {follow}."));
                }
                if let Effect::ApplyTrust(p) = &effect {
                    self.apply_trust(&mut t, p)?;
                }
                let declined = t.meta.trust.clone().filter(|_| t.meta.status == Status::Dismissed);
                let sampled = t.section(sections::REVIEW_LOG).is_some_and(|s| s.contains(workflow::SAMPLED_NOTE))
                    || t.section(sections::CONVERSATION).is_some_and(|s| s.contains(workflow::SAMPLED_NOTE));
                self.save(t, Some(from), "human", None)?;
                if let Some(p) = declined {
                    self.record_trust(p.gate, &ticket, trust::Outcome::Declined);
                }
                self.review_trust(&ticket, from, sampled);
                self.effect(&ticket, effect)?;
                if dismissing {
                    self.park_worktree(&ticket);
                    // After the request, so closing its last ticket doesn't close it as done.
                    for kid in kids {
                        let reason = format!("Its request {ticket} was dismissed.");
                        self.command(Command::Human { ticket: kid, action: HumanAction::Dismiss { reason } })?;
                    }
                }
            }
            Command::AskAgain { ticket } => self.ask_again(&ticket)?,
            Command::ReviewAssumption { id, confirm } => self.review_assumption(&id, confirm)?,
            Command::Cancel { ticket } => {
                if let Some(r) = self.running.get_mut(&ticket) {
                    r.by_user = true;
                    r.cancel.store(true, Ordering::Relaxed);
                }
            }
            Command::SetPaused(p) => self.set_paused(p),
            Command::RunCeremony { name } => self.start_ceremony(&name, true)?,
            Command::SetCeremonyEnabled { name, enabled } => {
                let c = self.ceremonies.get_mut(&name).context("no such ceremony")?;
                c.enabled = enabled;
                self.save_ceremonies(&format!("dibber: ceremony {name} {}", if enabled { "on" } else { "off" }))?;
            }
            Command::SaveCeremony { name, ceremony, instructions } => {
                if !ceremonies::is_builtin(&name) {
                    ceremonies::check_name(&name)?;
                }
                // Instructions live with the role prompts; only write them when
                // they differ, so an untouched built-in keeps tracking upgrades.
                let current = roles::load_prompt(&name, &self.cfg.repo).unwrap_or_default();
                if instructions.trim() != current.trim() {
                    let path = self.cfg.repo.join(DIBBER_DIR).join("roles").join(format!("{name}.md"));
                    std::fs::create_dir_all(path.parent().unwrap())?;
                    std::fs::write(path, instructions.trim().to_string() + "\n")?;
                }
                self.ceremonies.insert(name.clone(), ceremony);
                self.save_ceremonies(&format!("dibber: ceremony {name} saved"))?;
            }
            Command::DeleteCeremony { name } => {
                if ceremonies::is_builtin(&name) {
                    anyhow::bail!("{name} is built in; turn it off instead");
                }
                self.ceremonies.remove(&name).context("no such ceremony")?;
                let _ = std::fs::remove_file(self.cfg.repo.join(DIBBER_DIR).join("roles").join(format!("{name}.md")));
                self.ceremony_runs.remove(&name);
                let _ = ceremonies::save_state(&self.cfg.repo, &self.ceremony_runs);
                self.save_ceremonies(&format!("dibber: ceremony {name} removed"))?;
            }
            Command::CheckSetup => self.check_setup(),
            Command::CheckModel => self.check_model(true),
            Command::StopNow => {
                self.set_paused(true);
                // Not `by_user`: these tickets just go back to the queue.
                for r in self.running.values() {
                    r.cancel.store(true, Ordering::Relaxed);
                }
            }
            Command::ReloadConfig => {
                if !self.cfg.reloadable {
                    anyhow::bail!("this orchestrator's config can't be reloaded");
                }
                let fresh = OrchestratorConfig::from_disk(&self.cfg.repo)?;
                self.rules = fresh.project.rules();
                self.cfg = fresh;
                self.board = Board::load(&self.cfg.repo)?;
                self.note_remote_board();
                self.ceremonies = ceremonies::load(&self.cfg.repo)?;
                self.emit(Event::Snapshot(self.board.all().cloned().collect()));
                self.emit_ceremonies();
                self.emit(Event::Info("Reloaded models, settings, ceremonies and tickets from disk.".into()));
                self.check_setup();
                self.emit_app(self.app_state.clone()); // `[preview]` may have changed
                self.check_model_configured(); // the first-run card picked a model
            }
            Command::Reload => {
                self.setup_fp = None;
                self.board = Board::load(&self.cfg.repo)?;
                self.note_remote_board();
                self.emit(Event::Snapshot(self.board.all().cloned().collect()));
                self.poll_prs();
            }
            Command::SetRanks(ranks) => self.set_ranks(ranks)?,
            Command::Restore { ticket } => self.restore(&ticket)?,
            Command::RunApp { ticket } => self.run_app(ticket.as_deref())?,
            Command::StopApp => {
                if let Some(stop) = &self.app {
                    stop.store(true, Ordering::Relaxed);
                }
            }
            Command::Ask { question, history } => {
                if self.model_down.is_some() {
                    // Answered when the server is back (`run_queued`).
                    self.queued_ask = Some((question, history));
                    self.emit(Event::Asking(QUEUED.into()));
                } else {
                    self.start_ask(question, history);
                }
            }
            Command::StopAsking => {
                if self.queued_ask.take().is_some() {
                    let error = Some("stopped before the model server was back".to_string());
                    self.emit(Event::Answer(crate::ask::Reply { error, ..Default::default() }));
                }
                if let Some(stop) = self.asking.take() {
                    stop.store(true, Ordering::Relaxed);
                }
            }
            Command::RunOnboarding => {
                // Asked for: a fresh start, whatever the backoff said.
                self.onboard_failures.clear();
                self.onboard_next = None;
                self.start_onboarding(onboarding::Why::Asked)?
            }
            Command::Shutdown => unreachable!("handled in run()"),
        }
        Ok(())
    }

    /// Start the project chat's run. It waits for an answer: a run that can't
    /// start is one.
    pub(super) fn start_ask(&mut self, question: String, history: Vec<crate::ask::Turn>) {
        if let Err(e) = self.ask(question, history) {
            self.asking = None;
            self.emit(Event::Answer(crate::ask::Reply { error: Some(format!("{e:#}")), ..Default::default() }));
        }
    }

    /// The model server is back: answer what was asked while it was down.
    pub(super) fn run_queued(&mut self) {
        if let Some((question, history)) = self.queued_ask.take() {
            self.start_ask(question, history);
        }
        for id in std::mem::take(&mut self.queued_chats) {
            if let Err(e) = self.start_chat(&id) {
                self.emit(Event::Error(format!("{id}: {e:#}")));
            }
        }
    }

    /// The project keeps agent instructions in Dibber-only files: file the
    /// chore that moves them onto AGENTS.md and `.agents/skills/`, once. (A
    /// dismissed one counts: that was your answer.)
    pub(super) fn file_adoption(&mut self) {
        let filed = self.board.all().any(|t| t.meta.kind == Kind::Chore && t.meta.title == setup::ADOPT_TITLE);
        if filed || !setup::has_legacy_instructions(&self.cfg.repo) {
            return;
        }
        let id = self.board.next_id(Kind::Chore);
        let mut t = Ticket::new(&id, setup::ADOPT_TITLE, Kind::Chore, Status::Todo);
        t.meta.size = Some(crate::ticket::Size::S);
        t.set_section(sections::GOAL, setup::adopt_ask(&self.cfg.repo));
        t.set_section(
            sections::ACCEPTANCE,
            "- GIVEN any agent tool opens the repo WHEN it looks for instructions THEN `AGENTS.md` at the root \
             says who the users are, the stack, and how to build and test\n\
             - GIVEN the project had skills in `.dibber/skills/` WHEN the change is merged THEN each one is \
             `.agents/skills/<name>/SKILL.md` whose `name` matches its folder",
        );
        match self.save(t, None, "dibber", None) {
            Ok(()) => self.emit(Event::Info(format!(
                "{id}: this project keeps agent instructions in Dibber-only files. Agents move them to AGENTS.md \
                 and .agents/skills/, the open standards every agent tool reads."
            ))),
            Err(e) => self.emit(Event::Error(format!("couldn't file the AGENTS.md chore: {e:#}"))),
        }
    }

    /// Make a new project usable, then decide where merges go and what the
    /// human should fix (shown as a banner with steps).
    pub(super) fn check_setup(&mut self) {
        let repo = self.cfg.repo.clone();
        match setup::bootstrap(&repo, &self.cfg.project.base_branch) {
            Ok(Some(note)) => self.emit(Event::Info(note)),
            Ok(None) => {}
            Err(e) => self.emit(Event::Error(format!("setting up git failed: {e:#}"))),
        }
        self.setup = setup::detect(&repo, &self.cfg.project, self.cfg.code_host.as_ref());
        self.note_remote_board();
        // Declared services need Docker: hold code work until it's there,
        // rather than failing every run.
        if !self.cfg.project.services.is_empty()
            && let Err(issue) = services::docker_status()
        {
            self.setup.code_ready = false;
            self.setup.issues.push(setup::Issue { problem: issue.problem(), steps: issue.steps() });
        }
        if self.setup.code_ready {
            self.file_adoption();
        }
        // Something to fix: look again every minute, so nobody has to press Recheck.
        self.next_setup_check = (!self.setup.issues.is_empty()).then(|| Instant::now() + SETUP_RECHECK);
        self.emit(Event::Setup(self.setup.clone()));
    }

    pub(super) fn set_paused(&mut self, p: bool) {
        self.paused = p;
        let marker = paused_marker(&self.cfg.repo);
        let _ = if p { std::fs::write(&marker, "") } else { std::fs::remove_file(&marker) };
        self.emit(Event::Paused(p));
    }
}
