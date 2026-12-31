//! Request acceptance: the demo run that walks a finished request's scenarios.

use super::art::ImageStep;
use super::*;
use crate::assets::ledger::Asset;
use crate::workflow::Defect;

/// How often a request goes back to work for what its demo found. After that
/// it is for you to say what is good enough.
const MAX_DEMO_FIXES: u32 = 2;

impl Orchestrator {
    // ---------------- request acceptance (the demo) ----------------

    /// Start the demo run of a request in acceptance: check the merged base
    /// out detached (`_demo`), with its services and preview like any run, and
    /// let the demo role walk the request's scenarios.
    pub(super) fn start_demo(&mut self, id: &str) -> Result<()> {
        self.ensure_model_up()?;
        let t = self.board.get(id).cloned().context("no such ticket")?;
        let expected = demo::scenarios(t.section(sections::ACCEPTANCE).unwrap_or(""));
        let repo = self.cfg.repo.clone();
        let base = self.base_ref();
        let wt = self.cfg.worktrees_dir.join(DEMO);
        let commit = git::detached_worktree(&repo, &wt, &base)
            .with_context(|| format!("couldn't check out `{base}` to run the demo on"))?;
        let project = &self.cfg.project;
        let spec = roles::build(Role::Demo, &repo, project)?;
        let provider = (self.cfg.providers)(&ModelPick::Role { role: Role::Demo, ticket_tier: None })?;
        let model = provider.model_name();
        let cancel = Arc::new(AtomicBool::new(false));
        let mut ctx = self.tool_ctx(wt, Some(DEMO));
        ctx.cancel = cancel.clone();
        ctx.demo_scenarios = expected.clone();
        // Screenshots stay with the request, like a ticket's (local, git-ignored).
        let shots = repo.join(DIBBER_DIR).join("shots").join(id).join("demo");
        let _ = std::fs::remove_dir_all(&shots);
        ctx.shots_dir = Some(shots);
        let numbered: Vec<String> = expected.iter().enumerate().map(|(i, s)| format!("{}. {s}", i + 1)).collect();
        let job = Job {
            input: RunInput {
                ticket_markdown: t.to_markdown(),
                attachments: vec![
                    ("Scenarios to answer".to_string(), numbered.join("\n")),
                    ("Checkout".to_string(), format!("The merged base `{base}` at {commit}, in your working folder.")),
                ]
                .into_iter()
                .chain(self.unused_pictures(id).map(|text| ("Pictures no code seems to use".to_string(), text)))
                .collect(),
                images: vec![],
                open_items: vec![],
                red_green: None,
            },
            max_turns: project.turns_for(Role::Demo),
            spec,
            provider,
            model: model.clone(),
            ctx,
            transcript: repo
                .join(DIBBER_DIR)
                .join("runs")
                .join(id)
                .join(format!("{}-demo.jsonl", Utc::now().format("%Y%m%d-%H%M%S"))),
            first_look: None,
            images: Some(ImageStep::Screens {
                prompt: roles::load_prompt("demo_screens", &repo)?,
                doubts: roles::load_prompt("demo_doubts", &repo)?,
                request: format!("{}\n\n{}", t.meta.title, t.section(sections::USER_STORY).unwrap_or("")),
                pictures: self.pictures_of(id).iter().map(|a| format!("- `{}`: {}\n", a.path, a.prompt)).collect(),
            }),
        };
        let run = self.track(id, Role::Demo, cancel);
        self.demo_base.insert(id.to_string(), (base, commit));
        self.emit(Event::RunStarted { ticket: id.to_string(), role: Role::Demo, model });
        let (tx, ticket) = (self.tx.clone(), id.to_string());
        if let Err(e) =
            std::thread::Builder::new().name(format!("dibber-{id}-demo")).spawn(move || job.run(ticket, run, tx))
        {
            self.running.remove(id);
            self.demo_base.remove(id);
            return Err(e.into());
        }
        Ok(())
    }

    /// The demo run ended: its answers become the Demo card, and the request
    /// waits for you, or (autonomy) is accepted when every scenario passed.
    pub(super) fn finish_demo(&mut self, id: &str, outcome: Outcome, usage: Usage, model: String) -> Result<()> {
        let running = self.running.remove(id);
        self.services_down(DEMO);
        let (base, commit) = self.demo_base.remove(id).unwrap_or_default();
        self.emit(Event::RunFinished { ticket: id.to_string(), role: Role::Demo, outcome: outcome_name(&outcome) });
        let Some(mut t) = self.board.get(id).cloned().filter(|t| t.meta.status == Status::Acceptance) else {
            return Ok(()); // you decided meanwhile
        };
        let expected = demo::scenarios(t.section(sections::ACCEPTANCE).unwrap_or(""));
        let failed = |why: String| Err(why);
        let mut found = vec![];
        let result: Result<(String, crate::ticket::DemoSummary), String> = match outcome {
            Outcome::SubmitDemo { scenarios, summary, defects } => {
                let repo = self.cfg.repo.clone();
                let shot = |name: &str| {
                    let file = crate::tools::browser::slug(name);
                    let path = format!("{}/shots/{id}/demo/{file}.png", DIBBER_DIR);
                    (!file.is_empty() && repo.join(&path).is_file()).then_some(path)
                };
                let done = demo::card(&expected, &scenarios, &summary, &defects, &base, &commit, shot);
                found = defects;
                Ok(done)
            }
            // The model server is down: it runs again once it is back.
            Outcome::ModelProblem { .. } => return Ok(()),
            Outcome::Cancelled => match running
                .and_then(|r| r.stalled.map(|(why, _)| why).or(r.by_user.then(|| "you stopped it".to_string())))
            {
                Some(why) => failed(why),
                None => return Ok(()), // stopped for a restart or pause: it runs again
            },
            Outcome::Failed { error } => failed(error),
            other => failed(format!("it ended with {} instead of an answer", outcome_name(&other))),
        };
        let (card, summary) = match result {
            Ok(done) => done,
            Err(why) => {
                self.demo_failed(id, &why);
                return Ok(());
            }
        };
        demo::record(&mut t, card, summary.clone());
        let gate = self.cfg.project.autonomy.acceptance;
        // What it found is fixed before you look. You keep the first look when
        // you asked to see every demo.
        if gate != Gate::Always && !found.is_empty() && t.meta.demo_fixes < MAX_DEMO_FIXES {
            return self.fix_what_the_demo_found(t, &found, (&model, &usage));
        }
        let mut risks = autonomy::acceptance_risks(&summary);
        if !found.is_empty() {
            risks.push("the demo still found something that looks wrong".into());
        }
        // Anything short of "every scenario passed" waits, whatever the gate.
        let accept = gate != Gate::Always && risks.is_empty() && autonomy::passes(gate, &risks);
        if accept {
            workflow::auto_accept(&mut t, &self.rules)?;
        } else if gate != Gate::Always {
            t.append_section(sections::DEMO, &format!("**Waiting for you because** {}.", risks.join("; ")));
        }
        self.save(t, Some(Status::Acceptance), "agent:demo", Some((&model, &usage)))?;
        if !accept {
            self.emit(Event::NeedsAttention { ticket: id.to_string(), status: Status::Acceptance });
        }
        Ok(())
    }

    /// Back to work: the request gets tickets for the defects, and a new demo
    /// follows when they are done.
    fn fix_what_the_demo_found(&mut self, mut t: Ticket, found: &[Defect], run: (&str, &Usage)) -> Result<()> {
        let id = t.id().to_string();
        let pictures: String = self.pictures_of(&id).iter().map(Asset::line).collect();
        let drafts = demo::fixes(&t.meta.title, found, &pictures);
        t.append_section(sections::DEMO, "**Dibber fixes what looked wrong first**, then runs the demo again.");
        t.meta.demo = None;
        t.meta.demo_fixes += 1;
        workflow::move_to(&mut t, Status::FannedOut)?;
        self.save(t, Some(Status::Acceptance), "agent:demo", Some(run))?;
        self.fan_out(&id, drafts)?;
        self.emit(Event::Info(format!("{id}: the demo found something to fix first.")));
        Ok(())
    }

    /// The demo couldn't run (or couldn't be started): the card says why, and
    /// you can still accept, reply, or run it again.
    pub(super) fn demo_failed(&mut self, id: &str, why: &str) {
        let Some(mut t) = self.board.get(id).cloned().filter(|t| t.meta.status == Status::Acceptance) else { return };
        let base = self.cfg.project.base_branch.clone();
        let total = demo::scenarios(t.section(sections::ACCEPTANCE).unwrap_or("")).len();
        demo::record(
            &mut t,
            demo::failed_card(why, &base),
            crate::ticket::DemoSummary { total, error: Some(why.trim().to_string()), ..Default::default() },
        );
        match self.save(t, Some(Status::Acceptance), "dibber", None) {
            Ok(()) => self.emit(Event::NeedsAttention { ticket: id.to_string(), status: Status::Acceptance }),
            Err(e) => self.emit(Event::Error(format!("{id}: saving the demo failed: {e:#}"))),
        }
    }

    /// The reply to a demo: your words as a new request in Intake, naming the
    /// request it follows up (which the refiner can read, with its failed scenarios).
    pub(super) fn file_follow_up(&mut self, original: &Ticket, reply: &str) -> Result<String> {
        let id = self.board.next_id(Kind::Request);
        let title = format!("Follow-up: {}", original.meta.title);
        let mut t = Ticket::new(&id, title, Kind::Request, Status::Intake);
        t.append_section(sections::CONVERSATION, &format!("**You:** {}", workflow::follow_up_text(original, reply)));
        self.save(t, None, "human", None)?;
        Ok(id)
    }
}
