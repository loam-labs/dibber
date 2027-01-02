//! Scheduling, starting and finishing worker runs, and the worker side (`Job`, `Transcript`).

use super::art::{ImageStep, Look, PICTURES, choosing};
use super::*;
use crate::assets;
use crate::assets::desk::{RequestAsset, SendBackAsset};
use crate::assets::ledger::State;
use crate::llm::{ChatResponse, Msg, ToolSpec};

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
        // A request waiting for its walkthrough comes first: it is finished work that
        // only needs showing. One at a time (they share the `_walkthrough` checkout),
        // and not while the base is red (the walkthrough would show the breakage).
        let mut free = free;
        if self.setup.code_ready
            && self.trunk_hold().is_none()
            && !self.running.values().any(|r| r.role == Role::Tester)
        {
            let next = self
                .board
                .all()
                .filter(|t| {
                    t.meta.kind == Kind::Request && t.meta.status == Status::Acceptance && t.meta.walkthrough.is_none()
                })
                .filter(|t| !self.running.contains_key(t.id()))
                .min_by_key(|t| t.meta.updated)
                .map(|t| t.id().to_string());
            if let Some(id) = next {
                match self.start_walkthrough(&id) {
                    Ok(()) => free -= 1,
                    // Not started, and retrying every pass wouldn't help: the card says why.
                    Err(e) => self.walkthrough_failed(&id, &format!("{e:#}")),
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
            .filter(|t| match workflow::claim_for(t) {
                Some((Role::Artist, _)) => false, // made together, see `art.rs`
                Some((Role::Refiner, _)) => true,
                Some(_) => self.setup.code_ready && !(setup_running && t.meta.status == Status::Todo),
                None => false,
            })
            .filter(|t| !self.running.contains_key(t.id()))
            .filter(|t| self.board.deps_done(t) || choosing(t))
            .map(|t| (rank(t.meta.status), t))
            .collect();
        ready.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| priority::order(a.1, b.1, prio)));
        let ready: Vec<String> = ready.into_iter().map(|(_, t)| t.id().to_string()).collect();
        if self.schedule_images(&ready) {
            return;
        }
        let free = self.cfg.project.max_parallel.saturating_sub(self.running.len()).min(free);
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

    /// The request a ticket comes from, in the product manager's own words, so
    /// the reviewer can hold the coder's assumptions against it.
    fn asked_for(&self, t: &Ticket) -> Option<String> {
        let request = self.board.get(t.meta.parent.as_deref()?)?;
        let said = request.section(sections::CONVERSATION).unwrap_or("").trim();
        (!said.is_empty())
            .then(|| format!("{}: {}\n\n{}", request.id(), request.meta.title, crate::tools::truncate(said, 6000)))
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
        if role == Role::Reviewer && t.meta.kind != Kind::Asset {
            self.review_on_latest(&mut t);
        }
        self.save(t.clone(), Some(from), "dibber", None)?;

        let cancel = Arc::new(AtomicBool::new(false));
        let run = self.track(id, role, cancel.clone());

        let look = t.meta.kind == Kind::Asset && role == Role::Reviewer;
        let job = if look { self.prepare_look(&t, cancel) } else { self.prepare(&t, role, cancel) };
        match job {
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
        let mut newer_work = None;
        let root = match role {
            Role::Coder | Role::Reviewer => {
                let path = self.worktree_path(t.id());
                let branch = t.meta.branch.clone().context("ticket has no branch")?;
                git::ensure_worktree(&repo, &path, &branch, &base_ref)?;
                if role == Role::Coder && t.meta.claimed_from == Some(Status::ChangesRequested) {
                    newer_work = self.start_from_latest(t.id(), &path, &base_ref);
                }
                if role == Role::Coder {
                    self.place_placeholders(t.id(), &path)?;
                }
                path
            }
            _ => repo.clone(),
        };
        let mut attachments: Vec<(String, String)> =
            newer_work.map(|text| ("Newer work in your branch".to_string(), text)).into_iter().collect();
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
            let landed = git::first_fork(&repo, &base_ref, branch).map(|fork| self.landed_beside(t, &fork));
            if let Some(landed) = landed.filter(|l| !l.is_empty()) {
                attachments.push(("Merged meanwhile".to_string(), landed.join("\n")));
            }
            // Numbered by new-file line, so findings can cite `file:line`.
            attachments.push(("Diff".to_string(), git::fit_diff(&git::number_diff(&diff), 60_000)));
            if let Some(words) = self.asked_for(t) {
                attachments.push(("What the product manager asked for".to_string(), words));
            }
            if let Some((text, pngs)) = screenshots_for_review(t, &repo) {
                attachments.push(("Screenshots".to_string(), text));
                images = pngs;
            }
        }
        if code_role && let Some(said) = self.said_on_related(t) {
            attachments.push(("What the product manager said on related tickets".to_string(), said));
        }
        if role == Role::Refiner {
            if self.cfg.assets.is_some() {
                attachments.push(("Pictures".to_string(), PICTURES.to_string()));
            }
            let hist = metrics::histories(&metrics::load(&repo).unwrap_or_default(), Utc::now());
            let title = |id: &str| self.board.get(id).map(|t| t.meta.title.as_str());
            if let Some(text) = metrics::sizing_reference(&hist, title, 15) {
                attachments.push(("Recently finished tickets (to size new work by comparison)".to_string(), text));
            }
        }
        let provider = (self.cfg.providers)(&ModelPick::Role { role, ticket_tier: t.meta.tier.clone() })?;
        let model = provider.model_name();
        self.emit(Event::RunStarted { ticket: t.id().to_string(), role, model: model.clone() });

        let mut ctx = self.tool_ctx(root, code_role.then_some(t.id()));
        ctx.cancel = cancel;
        ctx.shots_dir = Some(repo.join(DIBBER_DIR).join("shots").join(t.id()).join("scratch"));
        // The coder's named pages get captured before/after when it submits.
        ctx.shots = (role == Role::Coder).then(|| {
            Arc::new(shots::Plan {
                requests: vec![],
                repo: repo.clone(),
                ticket: t.id().to_string(),
                round: t.meta.review_round,
                after_root: ctx.root.clone(),
                base_ref: base_ref.clone(),
                before_root: self.cfg.worktrees_dir.join(format!("{}-before", t.id())),
                preview: project.preview.clone(),
                shell: project.shell_prefix(),
                env: vec![], // filled in at submit, once the services are up
                base_env: self.base_env(),
                project: self.project_slug(),
                toolchain: None, // likewise the dev container
            })
        });
        // A new project's stack is chosen once: later requests build on the unmerged skeleton.
        let skeleton = (role == Role::Refiner)
            .then(|| roles::open_skeleton(self.board.all()).map(roles::skeleton_summary))
            .flatten();
        let mut step = (role == Role::Refiner).then(|| self.image_planning(t)).flatten().map(ImageStep::Plan);
        let mut spec = roles::build_with_skeleton(role, &repo, project, skeleton.as_deref())?;
        if let Some(desk) = code_role.then(|| self.desk(t.id())).flatten() {
            if let Some(list) = desk.placeholders() {
                attachments.push(("Images still to come".to_string(), list));
            }
            if role == Role::Coder {
                spec.toolbox = spec.toolbox.with(RequestAsset(desk.clone()));
            }
            if desk.correctable().next().is_some() {
                if role == Role::Reviewer {
                    let prompt = roles::load_prompt("asset_in_place", &repo)?;
                    step = Some(ImageStep::InPlace { desk: desk.clone(), prompt });
                }
                spec.toolbox = spec.toolbox.with(SendBackAsset(desk));
            }
        }
        Ok(Job {
            spec,
            input: RunInput {
                ticket_markdown: t.to_markdown(),
                attachments,
                images,
                open_items: if role == Role::Coder { t.meta.open_items.clone() } else { vec![] },
                red_green: (role == Role::Coder && project.tdd.red_green && !project.checks.is_empty()).then(|| {
                    let mut config = project.tdd.clone();
                    if config.setup.trim().is_empty() {
                        config.setup = project.preview.setup.clone();
                    }
                    tdd::Plan {
                        config,
                        base_ref: base_ref.clone(),
                        red_root: self.cfg.worktrees_dir.join(format!("{}-red", t.id())),
                    }
                }),
            },
            provider,
            model,
            ctx,
            max_turns: project.turns_for(role),
            transcript: self.transcript_path(t.id(), role),
            images: step,
            first_look: (role == Role::Reviewer).then(|| roles::load_prompt("review_look", &repo)).transpose()?,
        })
    }

    /// Changes the product manager asked for on the request's other tickets.
    /// This ticket was written before they said it, and may state the old rule.
    fn said_on_related(&self, t: &Ticket) -> Option<String> {
        let parent = t.meta.parent.as_deref()?;
        let related = self.board.all().filter(|r| r.meta.parent.as_deref() == Some(parent) && r.id() != t.id());
        let said: Vec<String> = related
            .flat_map(|r| {
                workflow::pm_requests(r).into_iter().map(move |text| format!("{}, {}:\n{text}", r.id(), r.meta.title))
            })
            .collect();
        (!said.is_empty()).then(|| {
            format!(
                "Written after this ticket was. Where one changes a rule that this ticket also uses, the product \
                 manager's words win over the ticket.\n\n{}",
                crate::tools::truncate(&said.join("\n\n"), 4000)
            )
        })
    }

    /// A fix round starts from the base as it is now, so the coder fixes, and
    /// you see, the app as it will ship. What the coder should know about it,
    /// if anything came in. Work left by an earlier run is not touched.
    fn start_from_latest(&self, id: &str, worktree: &Path, base: &str) -> Option<String> {
        if !git::dirty_files(worktree, &format!("{DIBBER_DIR}/")).is_ok_and(|d| d.is_empty()) {
            return None;
        }
        match git::merge_into_worktree(worktree, base) {
            Ok(Ok(false)) => None,
            Ok(Ok(true)) => {
                self.emit(Event::Info(format!("{id}: merged {base} into the branch before the next round")));
                Some(format!(
                    "Dibber merged `{base}` into your branch: other tickets landed since your last round, and \
                     their work is in your files now. Nothing conflicted. Read again what you change, and look \
                     at the screens it shares with them."
                ))
            }
            Ok(Err(files)) => {
                self.emit(Event::Info(format!(
                    "{id}: the next round starts with newer work from {base}, which conflicts in {}",
                    files.join(", ")
                )));
                Some(format!(
                    "Other tickets landed since your last round. Dibber started the merge of `{base}` in your \
                     worktree and left conflict markers in: {}. Resolve them first, by editing the files (skill \
                     `merge-conflicts`), then do what the review asks. Dibber finishes the merge when you submit.",
                    files.join(", ")
                ))
            }
            // The merge step tries again and says what is wrong.
            Err(e) => {
                self.emit(Event::Info(format!("{id}: couldn't bring {base} into the branch yet: {e:#}")));
                None
            }
        }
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
        if self.running.get(id).is_some_and(|r| r.role == Role::Tester) {
            return self.finish_walkthrough(id, outcome, usage, model);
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
            let trunk_fix = self.board.get(id).is_some_and(|t| t.meta.trunk_fix);
            let commit = if trunk_fix { git::commit_trunk_fix } else { git::commit_work };
            if let Err(e) = commit(&self.worktree_path(id), &msg) {
                outcome = Outcome::Failed { error: format!("committing the work failed: {e:#}") };
            }
        }

        // Every image is decided: they go on the branch before you or the merge see it.
        if let Outcome::Images(set) = &outcome
            && role == Some(Role::Reviewer)
            && set.settled()
            && let Err(e) = self.place_images(id, set)
        {
            outcome = Outcome::Failed { error: format!("adding the images to the branch failed: {e:#}") };
        }

        let t = self.board.get(id).cloned().context("ticket vanished")?;
        let from = t.meta.status;
        let summary = outcome_name(&outcome);
        let mut next = t.clone();
        let assumed = assumptions::in_outcome(&outcome);
        let new_draft = matches!(outcome, Outcome::ProposeSpec(_));
        let effect = match workflow::apply_outcome(&mut next, outcome, &self.rules) {
            Ok(fx) => {
                // Before the gate, which counts what you haven't reviewed.
                if let Some(role) = role {
                    if new_draft {
                        self.drop_draft_assumptions(&mut next, role);
                    }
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
        let handed_in = matches!(role, Some(Role::Coder | Role::Reviewer))
            && t.meta.kind != Kind::Asset
            && matches!(summary.as_str(), "submit_for_review" | "approve" | "request_changes");
        let actor = role.map_or("dibber".to_string(), |r| format!("agent:{}", r.as_str()));
        self.save(next, Some(from), &actor, Some((&model, &usage)))?;
        // Before the effect, which may merge this and finish its request.
        if handed_in && let Err(e) = self.file_asked(id) {
            self.emit(Event::Error(format!("{id}: the images it asked for could not be filed: {e:#}")));
        }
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
        let mut new = vec![];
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
                if let Ok((risks, _)) = &risks
                    && t.meta.kind != Kind::Asset
                {
                    let bugs = t.meta.follow_ups.iter().filter(|l| l.kind == LeadKind::Bug && !l.risk);
                    let now = Approval {
                        risks: autonomy::lasting(risks)
                            .into_iter()
                            .chain(bugs.map(|l| format!("the {} noted a bug: {}", l.from, l.title)))
                            .collect(),
                        assumptions: assumptions::ids(&assumptions::load(&self.cfg.repo), t.id()),
                        given: false,
                    };
                    match workflow::approval_stands(t, now, &self.rules) {
                        Ok(fx) => return fx,
                        Err(why) => new = why,
                    }
                }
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
        if !new.is_empty() {
            workflow::note_waiting(t, &[format!("this is new since you approved it: {}", new.join("; "))]);
            return effect;
        }
        if gate == Gate::Always {
            return effect;
        }
        // Nobody has seen these: the chat model can't, so you do.
        if t.meta.kind == Kind::Asset && t.meta.assets.as_ref().is_some_and(|s| s.unseen) {
            workflow::note_waiting(t, &["the chat model can't see images, so nobody has looked at these".into()]);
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
    /// What the run does about images, if anything (`art.rs`).
    pub(super) images: Option<ImageStep>,
    /// The reviewer: the prompt for a look at the screenshots before it starts.
    pub(super) first_look: Option<String>,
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
        let outcome = match services {
            Ok(()) if matches!(self.images, Some(ImageStep::Look(_))) => self.look_at_images(&mut on_event),
            Ok(()) => {
                if let Some(seen) = self.first_look(&mut on_event) {
                    self.input.attachments.push(("First look at the screenshots".to_string(), seen));
                }
                let outcome = agent::run(
                    &self.spec,
                    &self.input,
                    self.provider.as_ref(),
                    &self.ctx,
                    self.max_turns,
                    &mut on_event,
                );
                self.look_in_place(&outcome, &mut on_event);
                let outcome = self.look_at_screens(outcome, &mut on_event);
                self.plan_images(outcome, &mut on_event)
            }
            Err(e) => Outcome::Failed { error: format!("The project's services didn't start: {e:#}") },
        };
        self.ctx.close();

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

impl Job {
    /// Ask the model as an agent run would: wait for a turn, retry, count tokens.
    fn ask(
        &self,
        msgs: &[Msg],
        tools: &[ToolSpec],
        on_event: &mut dyn FnMut(AgentEvent),
    ) -> Result<ChatResponse, Box<Outcome>> {
        let reply = agent::ask_model(&self.spec, self.provider.as_ref(), msgs, tools, &self.ctx, on_event)?;
        on_event(AgentEvent::Usage(reply.usage.clone()));
        Ok(reply)
    }

    /// The refiner proposed a spec: plan its images while the model is warm.
    /// Without a plan the spec still stands, and the log says why.
    fn plan_images(&self, mut outcome: Outcome, on_event: &mut dyn FnMut(AgentEvent)) -> Outcome {
        let (Some(ImageStep::Plan(p)), Outcome::ProposeSpec(spec)) = (&self.images, &mut outcome) else {
            return outcome;
        };
        if spec.tickets.is_empty() {
            return outcome;
        }
        on_event(AgentEvent::Text { text: "\nPlanning the images it needs...\n".into() });
        let references = if self.provider.vision() { assets::references::load(&p.references) } else { vec![] };
        if !references.is_empty() {
            on_event(AgentEvent::Text {
                text: format!("Looking at the reference pictures you gave ({})...\n", references.len()),
            });
        }
        let mut ask = |m: &[Msg], t: &[ToolSpec]| self.ask(m, t, on_event);
        let planned = assets::plan::plan(&p.prompt, &p.request, spec, &p.project, &mut ask).and_then(|images| {
            let Some(mut set) = images else { return Ok(None) };
            match &p.style {
                Some(style) => set.style = style.clone(),
                None => match assets::styles::offer(&mut set, &p.styles_prompt, &p.request, references, &mut ask) {
                    Ok(()) => {}
                    // The plan is fine without looks to choose from.
                    Err(e) if matches!(*e, Outcome::Failed { .. }) => {}
                    Err(e) => return Err(e),
                },
            }
            Ok(Some(set))
        });
        match planned {
            Ok(images) => spec.images = images,
            Err(e) => match *e {
                Outcome::Failed { error } => {
                    let text = format!("No images are planned, because the plan couldn't be read: {error}\n");
                    on_event(AgentEvent::Text { text });
                }
                stopped => return stopped,
            },
        }
        outcome
    }

    /// Before the review: what somebody who hasn't read the ticket notices on
    /// the screenshots. The reviewer decides what to make of it. Asked on its
    /// own because a reviewer with scenarios to check approved labels that
    /// didn't fit their value and pictures shrunk to thumbnails, whatever its
    /// prompt said.
    fn first_look(&self, on_event: &mut dyn FnMut(AgentEvent)) -> Option<String> {
        let prompt = self.first_look.as_ref()?;
        if self.input.images.is_empty() || !self.provider.vision() {
            return None;
        }
        on_event(AgentEvent::Text { text: "Taking a first look at the screenshots...\n".into() });
        let title = self.input.ticket_markdown.lines().find_map(|l| l.strip_prefix("# ")).unwrap_or_default();
        let (names, shots): (Vec<_>, Vec<_>) = self.input.images.iter().cloned().unzip();
        let text = format!("The change: {title}\n\nScreenshots, in order: {}", names.join(", "));
        let mut ask = |m: &[Msg], t: &[ToolSpec]| self.ask(m, t, on_event);
        // Without an answer the review goes on as it is.
        let seen = crate::walkthrough::look(shots, prompt, text, &mut ask).unwrap_or_default();
        if seen.is_empty() {
            return None;
        }
        let list: String =
            seen.iter().map(|d| format!("- {}: {}. Should be: {}\n", d.place, d.sees, d.should)).collect();
        on_event(AgentEvent::Text { text: list.clone() });
        Some(format!(
            "Somebody who had read neither the ticket nor the code noticed this. Check each one yourself. If it is \
             there and a user would find it wrong, it is blocking, even when no scenario mentions it. If you let one \
             go, say why in your notes.\n\n{list}"
        ))
    }

    /// The reviewer approved: look once more at the generated images on its
    /// screenshots, and send back what doesn't work there. Never holds up the
    /// ticket: the correction comes after it.
    fn look_in_place(&self, outcome: &Outcome, on_event: &mut dyn FnMut(AgentEvent)) {
        let (Some(ImageStep::InPlace { desk, prompt }), Outcome::Approve { .. }) = (&self.images, outcome) else {
            return;
        };
        let asked = desk.asked().unwrap_or_default();
        let images: Vec<_> = desk
            .correctable()
            .filter(|a| !asked.iter().any(|x| x.asset.path == a.path))
            .filter_map(|a| Some((a, std::fs::read(self.ctx.root.join(&a.path)).ok()?)))
            .collect();
        let shots: Vec<Vec<u8>> =
            self.input.images.iter().filter(|(name, _)| !name.ends_with("(before)")).map(|(_, b)| b.clone()).collect();
        if images.is_empty() || shots.is_empty() || !self.provider.vision() {
            return;
        }
        on_event(AgentEvent::Text { text: "\nLooking at the generated images on the screenshots...\n".into() });
        let mut ask = |m: &[Msg], t: &[ToolSpec]| self.ask(m, t, on_event);
        let back = assets::judge::in_place(&images, shots, prompt, &mut ask).unwrap_or_default();
        for (path, problem, change) in back {
            let text = match desk.send_back(&path, &problem, &change, None) {
                Ok(()) => format!("`{path}` goes back: {problem}\n"),
                Err(e) => format!("{e:#}\n"),
            };
            on_event(AgentEvent::Text { text });
        }
    }

    /// The walkthrough is done: look at its screenshots with nothing else in mind.
    /// With scenarios to answer it walked past enemies wider than their road.
    fn look_at_screens(&self, mut outcome: Outcome, on_event: &mut dyn FnMut(AgentEvent)) -> Outcome {
        let (
            Some(ImageStep::Screens { prompt, doubts, request, pictures }),
            Outcome::SubmitWalkthrough { summary, defects, .. },
        ) = (&self.images, &mut outcome)
        else {
            return outcome;
        };
        let shots = self.ctx.shots_dir.as_deref().map(walkthrough::screens).unwrap_or_default();
        if shots.is_empty() || !self.provider.vision() {
            return outcome;
        }
        on_event(AgentEvent::Text { text: "\nLooking at the screenshots as a whole...\n".into() });
        let mut ask = |m: &[Msg], t: &[ToolSpec]| self.ask(m, t, on_event);
        // Without an answer the walkthrough still stands.
        let seen = walkthrough::first_look(shots.clone(), prompt, request, defects, &mut ask).unwrap_or_default();
        let (seen, unsure) =
            walkthrough::settle(shots, doubts, seen.clone(), pictures, &mut ask).unwrap_or((seen, vec![]));
        summary.push_str(&walkthrough::doubts(&unsure));
        for d in &seen {
            on_event(AgentEvent::Text { text: format!("{}: {}\n", d.place, d.sees) });
        }
        defects.extend(seen);
        outcome
    }

    fn look_at_images(&mut self, on_event: &mut dyn FnMut(AgentEvent)) -> Outcome {
        let Some(ImageStep::Look(look)) = self.images.take() else {
            return Outcome::Cancelled;
        };
        let Look { mut set, folder, prompt, set_prompt, others, styles_prompt, request, references } = look;
        let sees = self.provider.vision();
        let events = std::cell::RefCell::new(on_event);
        let mut ask = |m: &[Msg], t: &[ToolSpec]| self.ask(m, t, &mut |e| (events.borrow_mut())(e));
        let mut say = |text: String| (events.borrow_mut())(AgentEvent::Text { text });
        if set.choosing().is_some() {
            say("Writing other looks...\n".into());
            let references = if sees { assets::references::load(&references) } else { vec![] };
            return match assets::styles::offer(&mut set, &styles_prompt, &request, references, &mut ask) {
                Ok(()) => Outcome::Images(Box::new(set)),
                Err(outcome) => *outcome,
            };
        }
        let made: Vec<String> = set.items.iter().filter(|a| a.state == State::Made).map(|a| a.path.clone()).collect();
        let looked = assets::judge::judge(&mut set, &folder, &prompt, sees, &mut ask, &mut say).and_then(|()| {
            if !sees {
                return Ok(());
            }
            let others: Vec<(String, Vec<u8>)> =
                others.into_iter().filter_map(|(path, file)| Some((path, std::fs::read(file).ok()?))).collect();
            assets::judge::compare(&mut set, &made, &others, &folder, &set_prompt, &mut ask, &mut say)
        });
        match looked {
            Ok(()) => Outcome::Images(Box::new(set)),
            Err(outcome) => *outcome,
        }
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
