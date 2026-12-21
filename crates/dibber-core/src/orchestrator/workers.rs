//! Scheduling, starting and finishing worker runs, and the worker side (`Job`, `Transcript`).

use super::*;

impl Orchestrator {
    // ---------------- scheduling and workers ----------------

    /// Claim actionable tickets up to `max_parallel`. Finishing work in
    /// flight (reviews, fixes) comes before starting new work.
    pub(super) fn schedule(&mut self) {
        if self.model_down.is_some() {
            return; // the banner says why; running workers carry on
        }
        let free = self.cfg.project.max_parallel.saturating_sub(self.running.len());
        if free == 0 {
            return;
        }
        // A request waiting for its demo comes first: it is finished work that
        // only needs showing. One at a time (they share the `_demo` checkout),
        // and not while the base is red (the demo would show the breakage).
        let mut free = free;
        if self.setup.code_ready && self.trunk_hold().is_none() && !self.running.values().any(|r| r.role == Role::Demo)
        {
            let next = self
                .board
                .all()
                .filter(|t| {
                    t.meta.kind == Kind::Request && t.meta.status == Status::Acceptance && t.meta.demo.is_none()
                })
                .filter(|t| !self.running.contains_key(t.id()))
                .min_by_key(|t| t.meta.updated)
                .map(|t| t.id().to_string());
            if let Some(id) = next {
                match self.start_demo(&id) {
                    Ok(()) => free -= 1,
                    // Not started, and retrying every pass wouldn't help: the card says why.
                    Err(e) => self.demo_failed(&id, &format!("{e:#}")),
                }
            }
        }
        if free == 0 {
            return;
        }
        // The setup run comes before new code work. A ticket started without
        // the project's checks and preview is built and judged blind: the
        // coffee store's T-002 started while setup waited for its slot, so no
        // check ran and no page could be opened. Work already in flight goes on.
        if let Some(why) = self.onboarding_due() {
            match self.start_onboarding(why) {
                Ok(()) => free -= 1,
                Err(e) => self.setup_failed(format!("it could not start: {e:#}")),
            }
        }
        let setup_running = self.running.contains_key(ONBOARD) || self.onboarding_busy;
        let rank = |s: Status| match s {
            Status::Review => 0,
            Status::ChangesRequested => 1,
            Status::Todo => 2,
            _ => 3,
        };
        let prio = &self.cfg.project.priority;
        let mut ready: Vec<(u8, &Ticket)> = self
            .board
            .all()
            // Refining needs no git; code work waits until git is usable.
            .filter(|t| match workflow::claim(t.meta.status) {
                Some((Role::Refiner, _)) => true,
                Some(_) => self.setup.code_ready && !(setup_running && t.meta.status == Status::Todo),
                None => false,
            })
            .filter(|t| !self.running.contains_key(t.id()))
            .filter(|t| self.board.deps_done(t))
            .map(|t| (rank(t.meta.status), t))
            .collect();
        ready.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| priority::order(a.1, b.1, prio)));
        let ready: Vec<String> = ready.into_iter().map(|(_, t)| t.id().to_string()).collect();
        let idle = ready.is_empty() && !self.running.keys().any(|k| !k.starts_with(CEREMONY));
        let tickets = ready.len().min(free);
        let free = free - tickets;
        for id in ready.into_iter().take(tickets) {
            if let Err(e) = self.start(&id) {
                self.emit(Event::Error(format!("{id}: could not start: {e:#}")));
            }
        }
        // Ceremonies only get slots no ticket wanted.
        if free > 0 {
            self.schedule_ceremonies(free, idle);
        }
    }

    pub(super) fn github(&self) -> bool {
        self.setup.merge == MergeMode::GithubPr
    }

    /// What ticket branches fork from and are diffed against: the local base
    /// branch, or with PRs the remote's (fetched fresh), so PRs only carry
    /// code and never the local `.dibber/` ticket commits.
    pub(super) fn base_ref(&self) -> String {
        let base = &self.cfg.project.base_branch;
        if !self.github() {
            return base.clone();
        }
        let remote = &self.cfg.project.github.remote;
        // Offline is fine as long as we fetched before; ensure_worktree says if not.
        let _ = git::fetch(&self.cfg.repo, remote, base);
        format!("{remote}/{base}")
    }

    pub(super) fn worktree_path(&self, id: &str) -> PathBuf {
        self.cfg.worktrees_dir.join(id)
    }

    pub(super) fn start(&mut self, id: &str) -> Result<()> {
        self.ensure_model_up()?;
        let mut t = self.board.get(id).cloned().context("no such ticket")?;
        let from = t.meta.status;
        let role = workflow::start_claim(&mut t)?;
        if matches!(role, Role::Coder | Role::Reviewer) && t.meta.branch.is_none() {
            t.meta.branch = Some(format!("dibber/{id}"));
        }
        self.save(t.clone(), Some(from), "dibber", None)?;

        let cancel = Arc::new(AtomicBool::new(false));
        let run = self.track(id, role, cancel.clone());

        match self.prepare(&t, role, cancel) {
            Ok(job) => {
                let tx = self.tx.clone();
                let ticket = id.to_string();
                std::thread::Builder::new().name(format!("dibber-{id}")).spawn(move || job.run(ticket, run, tx))?;
            }
            Err(e) => {
                // Setup failed (no worktree, no model...): the human needs to know.
                self.finish(id, Outcome::Failed { error: format!("{e:#}") }, Usage::default(), String::new())?;
            }
        }
        Ok(())
    }

    /// Gather everything a worker needs, as owned data.
    pub(super) fn prepare(&mut self, t: &Ticket, role: Role, cancel: Arc<AtomicBool>) -> Result<Job> {
        let repo = self.cfg.repo.clone();
        let code_role = matches!(role, Role::Coder | Role::Reviewer);
        let base_ref = if code_role { self.base_ref() } else { String::new() };
        let project = &self.cfg.project;
        let root = match role {
            Role::Coder | Role::Reviewer => {
                let path = self.worktree_path(t.id());
                let branch = t.meta.branch.clone().context("ticket has no branch")?;
                git::ensure_worktree(&repo, &path, &branch, &base_ref)?;
                path
            }
            _ => repo.clone(),
        };
        let mut attachments = vec![];
        let mut images = vec![];
        if role == Role::Reviewer {
            let branch = t.meta.branch.as_deref().unwrap_or_default();
            let diff = git::diff(&repo, &base_ref, branch)?;
            let diff = if diff.trim().is_empty() { "(no changes)".to_string() } else { diff };
            // Like a PR's "files changed" tab: the shape of the change before its lines.
            if let Ok(stat) = git::diff_stat(&repo, &base_ref, branch)
                && !stat.trim().is_empty()
            {
                attachments.push(("Files changed".to_string(), stat));
            }
            // Numbered by new-file line, so findings can cite `file:line`.
            attachments.push(("Diff".to_string(), git::fit_diff(&git::number_diff(&diff), 60_000)));
            if let Some((text, pngs)) = screenshots_for_review(t, &repo) {
                attachments.push(("Screenshots".to_string(), text));
                images = pngs;
            }
        }
        if role == Role::Refiner {
            let hist = metrics::histories(&metrics::load(&repo).unwrap_or_default(), Utc::now());
            let title = |id: &str| self.board.get(id).map(|t| t.meta.title.as_str());
            if let Some(text) = metrics::sizing_reference(&hist, title, 15) {
                attachments.push(("Recently finished tickets (to size new work by comparison)".to_string(), text));
            }
        }
        // The coder's named pages get captured before/after once it submits.
        let shots = (role == Role::Coder).then(|| shots::Plan {
            requests: vec![],
            repo: repo.clone(),
            ticket: t.id().to_string(),
            round: t.meta.review_round,
            after_root: root.clone(),
            base_ref: base_ref.clone(),
            before_root: self.cfg.worktrees_dir.join(format!("{}-before", t.id())),
            preview: project.preview.clone(),
            shell: project.shell_prefix(),
            env: vec![], // the services' env, once the worker has started them
            base_env: self.base_env(),
            project: self.project_slug(),
            toolchain: None, // likewise the dev container
        });
        let provider = (self.cfg.providers)(&ModelPick::Role { role, ticket_tier: t.meta.tier.clone() })?;
        let model = provider.model_name();
        self.emit(Event::RunStarted { ticket: t.id().to_string(), role, model: model.clone() });

        let mut ctx = self.tool_ctx(root, code_role.then_some(t.id()));
        ctx.cancel = cancel;
        ctx.shots_dir = Some(repo.join(DIBBER_DIR).join("shots").join(t.id()).join("scratch"));
        // A new project's stack is chosen once: later requests build on the unmerged skeleton.
        let skeleton = (role == Role::Refiner)
            .then(|| roles::open_skeleton(self.board.all()).map(roles::skeleton_summary))
            .flatten();
        Ok(Job {
            spec: roles::build_with_skeleton(role, &repo, project, skeleton.as_deref())?,
            input: RunInput {
                ticket_markdown: t.to_markdown(),
                attachments,
                images,
                open_items: if role == Role::Coder { t.meta.open_items.clone() } else { vec![] },
                red_green: (role == Role::Coder && project.tdd.red_green && !project.checks.is_empty()).then(|| {
                    tdd::Plan {
                        config: project.tdd.clone(),
                        base_ref: base_ref.clone(),
                        red_root: self.cfg.worktrees_dir.join(format!("{}-red", t.id())),
                    }
                }),
            },
            shots,
            provider,
            model,
            ctx,
            max_turns: project.turns_for(role),
            transcript: repo.join(DIBBER_DIR).join("runs").join(t.id()).join(format!(
                "{}-{}.jsonl",
                Utc::now().format("%Y%m%d-%H%M%S"),
                role.as_str()
            )),
        })
    }

    /// A worker reported back: apply its outcome through the rails.
    pub(super) fn finish(&mut self, id: &str, outcome: Outcome, usage: Usage, model: String) -> Result<()> {
        if id.starts_with(CEREMONY) {
            return self.finish_ceremony(id, outcome, usage, model);
        }
        if id == ONBOARD {
            return self.finish_onboarding(outcome, usage, model);
        }
        if self.running.get(id).is_some_and(|r| r.chat) {
            return self.finish_chat(id, outcome, usage, model);
        }
        if self.running.get(id).is_some_and(|r| r.role == Role::Demo) {
            return self.finish_demo(id, outcome, usage, model);
        }
        let running = self.running.remove(id);
        let role = running.as_ref().map(|r| r.role);
        let mut outcome = outcome;

        if outcome == Outcome::Cancelled
            && let Some((why, _)) = running.as_ref().and_then(|r| r.stalled.clone())
        {
            outcome = Outcome::Escalate(Escalation::system(
                why,
                "What should happen to this ticket? If it stalls again, look at its run log for the last step.",
                vec![
                    Choice::new("Resume", "Queue it again as it was", None),
                    Choice::new("Move to backlog", "Park it for later", Some(Status::Backlog)),
                ],
            ));
        } else if outcome == Outcome::Cancelled && running.as_ref().is_some_and(|r| r.by_user) {
            outcome = Outcome::Escalate(Escalation::system(
                "You stopped this run.",
                "What should happen to this ticket?",
                vec![
                    Choice::new("Resume", "Queue it again as it was", None),
                    Choice::new("Move to backlog", "Park it for later", Some(Status::Backlog)),
                ],
            ));
        }

        // A coder that ran out of turns with work in its tree carries on by
        // itself, a couple of times, instead of asking you for one more round.
        if role == Some(Role::Coder)
            && running.as_ref().is_some_and(|r| r.near_budget)
            && let Outcome::Escalate(e) = &outcome
            && e.raised_by.is_some()
            && git::dirty_files(&self.worktree_path(id), &format!("{DIBBER_DIR}/")).is_ok_and(|d| !d.is_empty())
            && let Some(t) = self.board.get(id).cloned()
        {
            let from = t.meta.status;
            let mut next = t;
            if workflow::continue_after_budget(&mut next, &e.summary).is_ok() {
                let n = next.meta.continuations;
                self.save(next, Some(from), "agent:coder", Some((&model, &usage)))?;
                self.emit(Event::RunFinished {
                    ticket: id.to_string(),
                    role: Role::Coder,
                    outcome: "out of turns".into(),
                });
                self.emit(Event::Info(format!(
                    "{id}: the coder ran out of turns with work in progress, so it carries on in a fresh run. \
                     That is {n} of {} before you are asked.",
                    workflow::MAX_CONTINUATIONS
                )));
                return Ok(());
            }
        }

        // The coder's work becomes a commit on the ticket branch before review.
        if let Outcome::SubmitForReview { work_log, .. } = &mut outcome {
            // An ignore rule hiding `.dibber/` would break this commit and the
            // board: Dibber takes it out itself and tells the reviewer.
            match git::unhide_dibber(&self.worktree_path(id)) {
                Ok(rules) if !rules.is_empty() => work_log.push_str(&format!(
                    "\n\nDibber removed the ignore rule {} because it hid Dibber's tickets in `.dibber/` from git.",
                    rules.iter().map(|r| format!("`{r}`")).collect::<Vec<_>>().join(", ")
                )),
                Ok(_) => {}
                Err(e) => self.emit(Event::Info(format!("{id}: {e:#}"))),
            }
            // The trailer says an agent wrote it (the kernel's `Assisted-by` convention).
            let msg = format!(
                "{id}: {}\n\nAssisted-by: Dibber",
                self.board.get(id).map(|t| t.meta.title.as_str()).unwrap_or("")
            );
            if let Err(e) = git::commit_work(&self.worktree_path(id), &msg) {
                outcome = Outcome::Failed { error: format!("committing the work failed: {e:#}") };
            }
        }

        let t = self.board.get(id).cloned().context("ticket vanished")?;
        let from = t.meta.status;
        let summary = outcome_name(&outcome);
        let mut next = t.clone();
        let assumed = assumptions::in_outcome(&outcome);
        let effect = match workflow::apply_outcome(&mut next, outcome, &self.rules) {
            Ok(fx) => {
                // Before the gate, which counts what you haven't reviewed.
                if let Some(role) = role {
                    self.record_assumptions(&mut next, role, &assumed);
                }
                fx
            }
            Err(e) => {
                next = t.clone();
                workflow::apply_outcome(&mut next, Outcome::Failed { error: format!("{e:#}") }, &self.rules)?
            }
        };
        let effect = self.autonomy_gate(&mut next, effect);
        let actor = role.map_or("dibber".to_string(), |r| format!("agent:{}", r.as_str()));
        self.save(next, Some(from), &actor, Some((&model, &usage)))?;
        if let Some(role) = role {
            self.emit(Event::RunFinished { ticket: id.to_string(), role, outcome: summary });
        }
        self.effect(id, effect)
    }

    /// A ticket just reached spec or merge review: let the autonomy dial
    /// approve it for you when nothing about it is risky (`autonomy.rs`).
    /// Runs before the save, so you're only notified when it really waits.
    pub(super) fn autonomy_gate(&self, t: &mut Ticket, effect: Effect) -> Effect {
        let a = &self.cfg.project.autonomy;
        let x = crate::review::ticket_signals(&self.cfg.repo, t);
        let (gate, mut risks) = match t.meta.status {
            Status::SpecReview => (
                a.spec_review,
                match workflow::parse_proposal(t) {
                    Ok(drafts) => autonomy::spec_risks(t, &drafts, &x, a),
                    Err(e) => vec![format!("its proposal couldn't be read ({e:#})")],
                },
            ),
            Status::MergeReview => {
                let branch = t.meta.branch.clone().unwrap_or_default();
                let has_checks = !self.cfg.project.checks.is_empty();
                let risks = crate::review::merge_risks(&self.cfg.repo, &self.base_ref(), &branch, t, x, has_checks, a);
                (
                    a.merge_review,
                    match risks {
                        Ok((risks, _)) => autonomy::grouped(&risks),
                        Err(e) => vec![format!("its changes couldn't be read ({e:#})")],
                    },
                )
            }
            _ => return effect,
        };
        if gate == Gate::Always {
            return effect;
        }
        // Whatever the gate, anything bigger than `max_size` goes to you.
        let too_big = t.meta.size.is_some_and(|s| s > a.max_size) || risks.iter().any(|r| r.starts_with("bigger than"));
        if too_big && gate == Gate::Never {
            risks.push(format!("it's bigger than {:?}", a.max_size));
        }
        if too_big || !autonomy::passes(gate, &risks) {
            workflow::note_waiting(t, &risks);
            return effect;
        }
        // A spot check: it would pass, but you look anyway, and your verdict feeds `trust.rs`.
        if trust::sampled(t.id(), a.audit_one_in) {
            workflow::note_sampled(t, a.audit_one_in);
            return effect;
        }
        let mut approved = t.clone();
        match workflow::auto_approve(&mut approved, &self.rules) {
            Ok(fx) => {
                *t = approved;
                fx
            }
            Err(e) => {
                self.emit(Event::Error(format!("{}: auto-approval failed, so it waits for you: {e:#}", t.id())));
                effect
            }
        }
    }
}

// ---------------------------------------------------------------------------
// Worker side: runs on its own thread with only owned data.
// ---------------------------------------------------------------------------

pub(super) struct Job {
    pub(super) spec: roles::RoleSpec,
    pub(super) input: RunInput,
    pub(super) provider: Box<dyn Provider>,
    pub(super) model: String,
    pub(super) ctx: ToolCtx,
    pub(super) max_turns: u32,
    pub(super) transcript: PathBuf,
    /// Coder runs: where and how to capture before/after screenshots.
    pub(super) shots: Option<shots::Plan>,
}

impl Job {
    pub(super) fn run(mut self, ticket: String, run: u64, tx: Sender<Input>) {
        let mut log = Transcript::open(&self.transcript);
        let mut usage = Usage::default();
        let mut on_event = |e: AgentEvent| {
            if let AgentEvent::Usage(u) = &e {
                usage.prompt_tokens += u.prompt_tokens;
                usage.completion_tokens += u.completion_tokens;
                usage.cached_tokens += u.cached_tokens;
            }
            log.write(&e);
            let _ = tx.send(Input::Worker { ticket: ticket.clone(), run, msg: WorkerMsg::Event(e) });
        };
        // The ticket's Docker services first: commands, checks and the app
        // all get what they expose (e.g. DATABASE_URL).
        let services = if self.ctx.services.is_some() || self.ctx.toolchain_plan.is_some() {
            let what = if self.ctx.services.is_some() { "services" } else { "dev container" };
            on_event(AgentEvent::Text { text: format!("Starting the project's {what} in Docker...\n") });
            self.ctx.start_services().map(|up| {
                let images = self.ctx.services.as_ref().map(|p| p.services.clone()).unwrap_or_default();
                let lines: Vec<String> =
                    up.iter().map(|r| r.describe(images.get(&r.name).map_or("", |s| s.image.as_str()))).collect();
                if !lines.is_empty() {
                    on_event(AgentEvent::Text { text: format!("Services ready: {}\n\n", lines.join(", ")) });
                }
                let place = match (&self.ctx.toolchain, &self.ctx.not_isolated) {
                    (Some(tc), _) => Some(format!("Commands run in the dev container: {}\n\n", tc.describe())),
                    (None, Some(why)) => Some(format!(
                        "Commands run on this machine, not isolated: the dev container didn't start ({why})\n\n"
                    )),
                    (None, None) => None,
                };
                if let Some(text) = place {
                    on_event(AgentEvent::Text { text });
                }
                if self.ctx.toolchain_plan.is_some() {
                    let _ = tx.send(Input::Isolation(self.ctx.not_isolated.clone()));
                }
            })
        } else {
            Ok(())
        };
        if let Some(plan) = &mut self.shots {
            plan.env = self.ctx.env.clone();
            plan.toolchain = self.ctx.toolchain.clone();
        }
        let mut outcome = match services {
            Ok(()) => {
                agent::run(&self.spec, &self.input, self.provider.as_ref(), &self.ctx, self.max_turns, &mut on_event)
            }
            Err(e) => Outcome::Failed { error: format!("The project's services didn't start: {e:#}") },
        };
        self.ctx.close();

        // Before/after screenshots of the pages the coder named. No model
        // involved; problems become notes on the shots.
        if let Outcome::SubmitForReview { screenshots, shots, .. } = &mut outcome {
            shots.clear(); // only Dibber fills this in
            if let Some(mut plan) = self.shots.take().filter(|_| !screenshots.is_empty()) {
                on_event(AgentEvent::Text { text: "\n\nCapturing before/after screenshots...\n".into() });
                plan.requests = screenshots.clone();
                *shots = shots::capture(&plan, &self.ctx.cancel);
            }
        }
        log.finish(&outcome);
        if let Outcome::ModelProblem { kind, error } = &outcome {
            let server = self.provider.server();
            let installed = match (kind, &server) {
                (ModelErrorKind::UnknownModel, Some(s)) => {
                    crate::llm::openai::list_models(&s.base_url, s.api_key.as_deref()).ok()
                }
                _ => None,
            };
            let down = ModelDown {
                model: self.model.clone(),
                base_url: server.as_ref().map(|s| s.base_url.clone()).unwrap_or_default(),
                kind: *kind,
                message: model_down_message(*kind, server.as_ref(), error, installed.as_deref()),
                since: Utc::now(),
            };
            let _ = tx.send(Input::ModelDown { down, server });
        }
        let _ = tx.send(Input::Worker {
            ticket,
            run,
            msg: WorkerMsg::Done { outcome: Box::new(outcome), usage, model: self.model },
        });
    }
}

/// One JSON line per event; streamed text/thinking is merged into one line each.
pub(super) struct Transcript {
    file: Option<std::io::BufWriter<std::fs::File>>,
    text: String,
    thinking: String,
}

impl Transcript {
    /// Two runs in the same second (e.g. quick chat replies) get `x.jsonl`,
    /// `x.2.jsonl`... rather than overwriting each other.
    pub(super) fn open(path: &Path) -> Self {
        let mut path = path.to_path_buf();
        let stem = path.file_stem().map(|s| s.to_string_lossy().to_string()).unwrap_or_default();
        for n in 2.. {
            if !path.exists() {
                break;
            }
            path.set_file_name(format!("{stem}.{n}.jsonl"));
        }
        let file = path
            .parent()
            .and_then(|d| std::fs::create_dir_all(d).ok())
            .and_then(|_| std::fs::File::create(&path).ok())
            .map(std::io::BufWriter::new);
        Self { file, text: String::new(), thinking: String::new() }
    }

    fn line(&mut self, v: serde_json::Value) {
        use std::io::Write;
        if let Some(f) = &mut self.file {
            let _ = writeln!(f, "{}", serde_json::json!({ "at": Utc::now(), "event": v }));
            // Whole lines on disk as they happen, so a stuck run can be read live.
            let _ = f.flush();
        }
    }

    fn flush_text(&mut self) {
        if !self.thinking.is_empty() {
            let text = std::mem::take(&mut self.thinking);
            self.line(serde_json::json!({ "type": "thinking", "text": text }));
        }
        if !self.text.is_empty() {
            let text = std::mem::take(&mut self.text);
            self.line(serde_json::json!({ "type": "text", "text": text }));
        }
    }

    pub(super) fn write(&mut self, e: &AgentEvent) {
        match e {
            AgentEvent::Thinking { text } => {
                self.thinking.push_str(text);
                return;
            }
            AgentEvent::Text { text } => {
                if !self.thinking.is_empty() {
                    self.flush_text();
                }
                self.text.push_str(text);
                return;
            }
            _ => {}
        }
        self.flush_text();
        self.line(serde_json::to_value(e).unwrap_or_default());
    }

    pub(super) fn finish(&mut self, o: &Outcome) {
        self.flush_text();
        self.line(serde_json::json!({ "type": "outcome", "outcome": o }));
        if let Some(f) = &mut self.file {
            use std::io::Write;
            let _ = f.flush();
        }
    }
}
