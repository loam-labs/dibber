//! Startup recovery, shutdown, the single write path (`save`), and the watchdog.

use super::*;

impl Orchestrator {
    // ---------------- startup / shutdown ----------------

    /// After a crash or restart: give interrupted claims back, resume merges.
    pub(super) fn recover(&mut self) {
        self.clean_up_pass();
        let stuck: Vec<Ticket> = self.board.all().filter(|t| workflow::is_running(t.meta.status)).cloned().collect();
        for mut t in stuck {
            let from = t.meta.status;
            if t.meta.claimed_from.is_none() {
                t.meta.claimed_from = Some(match from {
                    Status::Refining => Status::Intake,
                    Status::InReview => Status::Review,
                    _ => Status::Todo,
                });
            }
            if workflow::release_claim(&mut t).is_ok() {
                let _ = self.save(t, Some(from), "dibber", None);
            }
        }
        // A trunk fix merged but the check on the base never answered: ask again,
        // and keep merges waiting for it like before the restart.
        let unverified = self
            .board
            .all()
            .find(|t| t.meta.trunk_fix && t.meta.status == Status::Done && t.meta.checks_owed.is_some())
            .map(|t| t.id().to_string());
        if let Some(fix) = unverified.filter(|_| !self.cfg.project.checks.is_empty()) {
            self.trunk_verifying = Some(fix.clone());
            self.check_trunk(&fix);
            self.sync_trunk();
        }
        self.requeue_checkout_escalations();
        // A request whose tickets all finished while Dibber was closed, or
        // whose approved spec had none: nothing else would ever close it.
        let fanned: Vec<String> = self.board.with_status(Status::FannedOut).map(|t| t.id().to_string()).collect();
        for id in fanned {
            if let Err(e) = self.close_if_finished(&id) {
                self.emit(Event::Error(format!("{id}: {e:#}")));
            }
        }
        let merging: Vec<String> = self.board.with_status(Status::Merging).map(|t| t.id().to_string()).collect();
        for id in merging {
            self.merge(&id);
        }
        self.sweep_worktrees();
        self.sweep_services();
    }

    pub(super) fn shutdown(&mut self, inbox: &Receiver<Input>) {
        if let Some(stop) = &self.app {
            stop.store(true, Ordering::Relaxed);
        }
        for r in self.running.values() {
            r.cancel.store(true, Ordering::Relaxed);
        }
        // Let workers notice and report back, so their tickets are released cleanly.
        while !self.running.is_empty() {
            match inbox.recv_timeout(Duration::from_secs(30)) {
                Ok(Input::Worker { ticket, run, msg: WorkerMsg::Done { outcome, usage, model } })
                    if self.is_current(&ticket, run) =>
                {
                    let _ = self.finish(&ticket, *outcome, usage, model);
                }
                Ok(_) => {}
                Err(_) => break, // a stuck worker: recover() fixes its ticket next start
            }
        }
        self.wait_for_pass();
        self.flush_board();
    }

    // ---------------- persistence (the single write path) ----------------

    /// Save a ticket, record the transition, commit, and tell the UI.
    pub(super) fn save(
        &mut self,
        mut t: Ticket,
        from: Option<Status>,
        actor: &str,
        run: Option<(&str, &Usage)>,
    ) -> Result<()> {
        let id = t.id().to_string();
        let to = t.meta.status;
        if to != Status::MergeReview {
            t.meta.conflicts.clear();
        } else if from != Some(to) {
            t.meta.conflicts = self.conflicts(&t);
        }
        self.board.save(t.clone())?;

        if from != Some(to) {
            metrics::append(
                &self.cfg.repo,
                &Transition {
                    ticket: id.clone(),
                    kind: t.meta.kind,
                    size: t.meta.size,
                    from,
                    to,
                    at: Utc::now(),
                    actor: actor.to_string(),
                    model: run.map(|(m, _)| m.to_string()).filter(|m| !m.is_empty()),
                    tokens_in: run.map_or(0, |(_, u)| u.prompt_tokens),
                    tokens_out: run.map_or(0, |(_, u)| u.completion_tokens),
                    tokens_cached: run.map_or(0, |(_, u)| u.cached_tokens),
                },
            )?;
            self.forecast_dirty = true;
            let from_s = from.map_or("new".to_string(), |s| s.to_string());
            let message = format!("dibber: {id} {from_s} -> {to}");
            // Every move is in metrics.jsonl already; git gets the ones that matter
            // on their own, and the routine ones ride along with the next.
            let milestone = matches!(
                to,
                Status::Done | Status::Dismissed | Status::NeedsHuman | Status::AwaitingUser | Status::SpecReview
            ) || from == Some(Status::NeedsHuman);
            if milestone {
                self.commit_board(&message);
            } else {
                self.note_board(&message);
            }
            if matches!(to, Status::AwaitingUser | Status::SpecReview | Status::MergeReview | Status::NeedsHuman) {
                self.emit(Event::NeedsAttention { ticket: id.clone(), status: to });
            }
            if matches!(to, Status::Done | Status::Dismissed) {
                self.services_down(&id);
            }
        }
        self.emit(Event::TicketChanged(Box::new(t.clone())));
        self.sync_trunk();

        if matches!(to, Status::Done | Status::Dismissed) && from != Some(to) {
            self.close_parent_if_finished(&t)?;
        }
        // AGENTS.md and .agents/skills/ are merged: drop the old copies.
        if to == Status::Done
            && from != Some(Status::Done)
            && t.meta.kind == Kind::Chore
            && t.meta.title == setup::ADOPT_TITLE
        {
            match setup::remove_legacy_instructions(&self.cfg.repo) {
                Ok(true) => self.commit_board("dibber: instructions moved to AGENTS.md and .agents/skills"),
                Ok(false) => {}
                Err(e) => self.emit(Event::Error(format!("removing .dibber/context.md failed: {e:#}"))),
            }
            self.check_setup();
        }
        Ok(())
    }

    /// Re-run the forecast and send it to the UI. A request's first forecast
    /// (right after its tickets are created) is recorded for forecast-vs-actual.
    pub(super) fn refresh_forecast(&mut self) {
        self.forecast_dirty = false;
        let repo = self.cfg.repo.clone();
        let now = Utc::now();
        let hist = metrics::histories(&metrics::load(&repo).unwrap_or_default(), now);
        let board: Vec<Ticket> = self.board.all().cloned().collect();
        let project = &self.cfg.project;
        let mut f = forecast::forecast(&board, &hist, &project.forecast, &project.priority, project.max_parallel, now);

        let mut records = forecast::load_records(&repo);
        for r in board.iter().filter(|t| t.meta.kind == Kind::Request && t.meta.status == Status::FannedOut) {
            if let Some(e) = f.etas.get(r.id())
                && !records.iter().any(|x| x.ticket == r.id())
            {
                let rec = Record {
                    ticket: r.id().to_string(),
                    at: now,
                    p50_secs: e.p50_secs,
                    p85_secs: e.p85_secs,
                    low_confidence: f.low_confidence,
                };
                if let Err(e) = forecast::append_record(&repo, &rec) {
                    self.emit(Event::Error(format!("saving the forecast for {} failed: {e:#}", r.id())));
                }
                records.push(rec);
            }
        }
        f.checks = forecast::checks(records, &hist);
        self.emit(Event::Forecast(Box::new(f)));
    }

    /// Commit `.dibber/` on the base branch, if enabled and we're on it.
    pub(super) fn commit_board(&mut self, message: &str) {
        if !self.cfg.project.auto_commit {
            return;
        }
        let message = match self.board_pending.as_slice() {
            [] => message.to_string(),
            queued => format!(
                "{message}\n\nAlso:\n{}",
                queued.iter().map(|q| format!("- {q}")).collect::<Vec<_>>().join("\n")
            ),
        };
        let repo = &self.cfg.repo;
        match git::current_branch(repo) {
            Ok(b) if b == self.cfg.project.base_branch => {
                if let Err(e) = git::commit_path(repo, DIBBER_DIR, &message) {
                    self.emit(Event::Error(format!("auto-commit failed: {e:#}")));
                } else {
                    self.board_pending.clear();
                    self.board_dirty_since = None;
                }
            }
            Ok(b) => {
                if !self.warned_branch {
                    self.warned_branch = true;
                    self.emit(Event::Error(format!(
                        "Your checkout is on '{b}', not '{}'. Ticket changes are saved but not committed.",
                        self.cfg.project.base_branch
                    )));
                }
            }
            Err(_) => {} // not a git repo (yet): files are still saved
        }
    }

    /// Queue a routine board change: it is saved already, and the next board
    /// commit (a milestone, or `flush_board_if_stale`) takes it along.
    pub(super) fn note_board(&mut self, message: &str) {
        if !self.cfg.project.auto_commit {
            return;
        }
        self.board_pending.push(message.trim_start_matches("dibber: ").to_string());
        self.board_dirty_since.get_or_insert_with(Instant::now);
    }

    /// Commit routine changes that have waited long enough for a milestone.
    pub(super) fn flush_board_if_stale(&mut self) {
        if self.board_dirty_since.is_some_and(|t| t.elapsed() >= BOARD_FLUSH_AFTER) {
            self.flush_board();
        }
    }

    /// Commit whatever routine changes are queued.
    pub(super) fn flush_board(&mut self) {
        match self.board_pending.len() {
            0 => {}
            1 => {
                let only = format!("dibber: {}", self.board_pending.remove(0));
                self.commit_board(&only);
            }
            n => self.commit_board(&format!("dibber: {n} board updates")),
        }
    }

    /// A ticket of a request finished (done or dismissed). When it was the
    /// last one open, the request goes to acceptance, where a walkthrough shows
    /// whether it worked (the scheduler starts it). With nothing built (all
    /// dismissed) or no scenarios to walk, there is nothing to walk through: done.
    pub(super) fn close_parent_if_finished(&mut self, child: &Ticket) -> Result<()> {
        let Some(pid) = child.meta.parent.clone() else { return Ok(()) };
        self.close_if_finished(&pid)
    }

    /// Close the fanned-out request `pid` if none of its tickets is open
    /// (or it has none at all): to acceptance when something was built and
    /// there are scenarios to walk, else done.
    pub(super) fn close_if_finished(&mut self, pid: &str) -> Result<()> {
        let kids: Vec<Status> =
            self.board.all().filter(|t| t.meta.parent.as_deref() == Some(pid)).map(|t| t.meta.status).collect();
        let all_finished = kids.iter().all(|s| matches!(s, Status::Done | Status::Dismissed));
        if let Some(mut p) = self.board.get(pid).cloned()
            && all_finished
            && p.meta.status == Status::FannedOut
        {
            let scenarios = walkthrough::scenarios(p.section(sections::ACCEPTANCE).unwrap_or(""));
            let to =
                if kids.contains(&Status::Done) && !scenarios.is_empty() { Status::Acceptance } else { Status::Done };
            workflow::move_to(&mut p, to)?;
            self.save(p, Some(Status::FannedOut), "dibber", None)?;
        }
        Ok(())
    }

    // ---------------- watchdog ----------------

    /// Track a new run; returns its number for the worker's messages.
    pub(super) fn track(&mut self, key: &str, role: Role, cancel: Arc<AtomicBool>) -> u64 {
        self.next_run += 1;
        self.running.insert(key.to_string(), Running::new(role, cancel, self.next_run));
        self.next_run
    }

    /// Is `run` the live run of `key` (not one we gave up on)?
    pub(super) fn is_current(&self, key: &str, run: u64) -> bool {
        self.running.get(key).is_some_and(|r| r.run == run)
    }

    pub(super) fn stall_limit(&self) -> Duration {
        Duration::from_secs(self.cfg.project.stall_secs.max(1))
    }

    /// How often to look for stalled runs.
    pub(super) fn watch_tick(&self) -> Duration {
        (self.stall_limit() / 4).clamp(Duration::from_millis(250), Duration::from_secs(30))
    }

    /// A run that has said nothing for `stall_secs` is stuck somewhere no time
    /// limit reached (a hung model server, a tool that ignores its stop). Stop
    /// it; if it doesn't come back either, give up on its thread, so the
    /// ticket lands in front of the human instead of sitting "in progress".
    pub(super) fn watchdog(&mut self) {
        let limit = self.stall_limit();
        let mut abandon = vec![];
        let mut notes = vec![];
        for (key, r) in &mut self.running {
            match &r.stalled {
                None if r.last_seen.elapsed() > limit => {
                    let why = format!(
                        "No progress for {} while {}, so Dibber stopped the run.",
                        human_duration(limit),
                        r.doing
                    );
                    notes.push(format!("{key}: {why}"));
                    r.stalled = Some((why, Instant::now()));
                    r.cancel.store(true, Ordering::Relaxed);
                }
                Some((_, at)) if at.elapsed() > ABANDON_AFTER.min(limit) => abandon.push(key.clone()),
                _ => {}
            }
        }
        for note in notes {
            self.emit(Event::Info(note));
        }
        for key in abandon {
            // finish() removes it from `running`, so its late messages are ignored.
            if let Err(e) = self.finish(&key, Outcome::Cancelled, Usage::default(), String::new()) {
                self.emit(Event::Error(format!("{key}: {e:#}")));
            }
        }
    }
}
