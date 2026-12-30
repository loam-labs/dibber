//! Escalation chats and the project chat: short read-only runs that answer you.

use super::*;

impl Orchestrator {
    /// The human wrote in an escalation's chat: a short read-only run of the
    /// role that raised it, which replies, asks back, or resolves it.
    pub(super) fn start_chat(&mut self, id: &str) -> Result<()> {
        self.ensure_model_up()?;
        let t = self.board.get(id).cloned().context("no such ticket")?;
        let role = workflow::chat_role(&t);
        let repo = self.cfg.repo.clone();
        // Code roles look at their branch if its worktree is still there.
        let worktree = self.worktree_path(id);
        let root =
            if matches!(role, Role::Coder | Role::Reviewer) && worktree.is_dir() { worktree } else { repo.clone() };
        let project = &self.cfg.project;
        let spec = roles::build_chat(role, &repo, project)?;
        let provider = (self.cfg.providers)(&ModelPick::Role { role, ticket_tier: t.meta.tier.clone() })?;
        let model = provider.model_name();
        let cancel = Arc::new(AtomicBool::new(false));
        let code_tree = root != repo;
        let mut ctx = self.tool_ctx(root, code_tree.then_some(id));
        ctx.cancel = cancel.clone();
        let options = t.meta.escalation.as_ref().map(|e| e.options_list()).unwrap_or_default();
        let job = Job {
            spec,
            input: RunInput {
                ticket_markdown: t.to_markdown(),
                attachments: vec![("Options".into(), if options.is_empty() { "(none)".into() } else { options })],
                images: vec![],
                open_items: vec![],
                red_green: None,
            },
            provider,
            model: model.clone(),
            ctx,
            max_turns: CHAT_TURNS,
            transcript: repo.join(DIBBER_DIR).join("runs").join(id).join(format!(
                "{}-chat-{}.jsonl",
                Utc::now().format("%Y%m%d-%H%M%S"),
                role.as_str()
            )),
            images: None,
            first_look: None,
        };
        let run = self.track(id, role, cancel);
        if let Some(r) = self.running.get_mut(id) {
            r.chat = true;
        }
        self.emit(Event::RunStarted { ticket: id.to_string(), role, model });
        let tx = self.tx.clone();
        let ticket = id.to_string();
        std::thread::Builder::new().name(format!("dibber-{id}-chat")).spawn(move || job.run(ticket, run, tx))?;
        Ok(())
    }

    /// The project chat: answer a question with a read-only run in the main
    /// checkout, given a brief of the board, what runs now and the forecast.
    /// Nothing is written; the answer comes back as `Event::Answer`. A new
    /// question stops the one before.
    pub(super) fn ask(&mut self, question: String, history: Vec<crate::ask::Turn>) -> Result<()> {
        if let Some(stop) = self.asking.take() {
            stop.store(true, Ordering::Relaxed);
        }
        self.ensure_model_up()?;
        let repo = self.cfg.repo.clone();
        let project = &self.cfg.project;
        let spec = roles::build(Role::Assistant, &repo, project)?;
        let provider = (self.cfg.providers)(&ModelPick::Role { role: Role::Assistant, ticket_tier: None })?;
        let board: Vec<Ticket> = self.board.all().cloned().collect();
        let live: Vec<crate::ask::Live> = self
            .running
            .iter()
            .map(|(id, r)| (id.clone(), r.role.as_str().to_string(), r.doing.clone(), r.started.elapsed().as_secs()))
            .collect();
        let hist = metrics::histories(&metrics::load(&repo).unwrap_or_default(), Utc::now());
        let etas =
            forecast::forecast(&board, &hist, &project.forecast, &project.priority, project.max_parallel, Utc::now())
                .etas;
        let brief = crate::ask::brief(&repo, &board, &live, &etas);
        let input = RunInput {
            ticket_markdown: "(none: this is the project chat, not a ticket)".into(),
            attachments: vec![("Project chat".into(), crate::ask::input(&brief, &history, &question))],
            images: vec![],
            open_items: vec![],
            red_green: None,
        };
        let stop = Arc::new(AtomicBool::new(false));
        let mut ctx = self.tool_ctx(repo.clone(), None);
        ctx.cancel = stop.clone();
        self.asking = Some(stop);
        let tx = self.tx.clone();
        let turns = project.turns_for(Role::Assistant).min(CHAT_TURNS * 2);
        let transcript = repo
            .join(DIBBER_DIR)
            .join("runs")
            .join("_chat")
            .join(format!("{}.jsonl", Utc::now().format("%Y%m%d-%H%M%S")));
        std::thread::Builder::new().name("dibber-ask".into()).spawn(move || {
            let mut log = Transcript::open(&transcript);
            let (mut turns_used, mut used) = (0u32, crate::llm::Usage::default());
            let mut on_event = |e: AgentEvent| {
                log.write(&e);
                match &e {
                    AgentEvent::Turn { .. } => turns_used += 1,
                    AgentEvent::Usage(u) => {
                        used.prompt_tokens += u.prompt_tokens;
                        used.completion_tokens += u.completion_tokens;
                        used.cached_tokens += u.cached_tokens;
                    }
                    _ => {}
                }
                if let AgentEvent::ToolCall { name, arguments } = &e {
                    let _ = tx.send(Input::Asking(crate::ask::doing(name, arguments)));
                }
            };
            let outcome = agent::run(&spec, &input, provider.as_ref(), &ctx, turns, &mut on_event);
            let mut reply = crate::ask::reply(outcome);
            reply.turns = turns_used;
            (reply.tokens_in, reply.tokens_out, reply.tokens_cached) =
                (used.prompt_tokens, used.completion_tokens, used.cached_tokens);
            let _ = tx.send(Input::Answered(reply));
        })?;
        Ok(())
    }

    /// A chat run ended: its reply (or resolution) goes into the escalation.
    pub(super) fn finish_chat(&mut self, id: &str, outcome: Outcome, usage: Usage, model: String) -> Result<()> {
        let running = self.running.remove(id);
        let role = running.as_ref().map_or(Role::Coder, |r| r.role);
        let outcome = match (outcome, running.and_then(|r| r.stalled)) {
            (Outcome::Cancelled, Some((why, _))) => Outcome::Failed { error: why },
            (o, _) => o,
        };
        let summary = outcome_name(&outcome);
        let t = self.board.get(id).cloned().context("ticket vanished")?;
        let from = t.meta.status;
        let mut next = t.clone();
        if let Err(e) = workflow::apply_chat(&mut next, role, outcome, &self.rules) {
            next = t;
            workflow::apply_chat(&mut next, role, Outcome::Failed { error: format!("{e:#}") }, &self.rules)?;
        }
        let moved = next.meta.status != from;
        self.save(next, Some(from), &format!("agent:{}", role.as_str()), Some((&model, &usage)))?;
        if !moved {
            self.note_board(&format!("dibber: {id} chat reply"));
        }
        self.emit(Event::RunFinished { ticket: id.to_string(), role, outcome: summary });
        Ok(())
    }
}
