//! Ceremonies: scheduling and finishing the background agents that propose tickets.

use super::*;

impl Orchestrator {
    // ---------------- ceremonies ----------------

    pub(super) fn done_count(&self) -> usize {
        self.board.all().filter(|t| t.meta.kind != Kind::Request && t.meta.status == Status::Done).count()
    }

    pub(super) fn schedule_ceremonies(&mut self, free: usize, idle: bool) {
        let now = chrono::Local::now();
        let done = self.done_count();
        let open = ceremonies::open_proposals(&self.board);
        let due: Vec<String> = self
            .ceremonies
            .iter()
            .filter(|(name, _)| !self.running.contains_key(&format!("{CEREMONY}{name}")))
            // A full backlog waits for the human to triage before more ideas.
            .filter(|(_, c)| open < c.max_open_backlog)
            .filter(|(name, c)| ceremonies::is_due(c, self.ceremony_runs.get(*name), done, idle, now))
            .map(|(name, _)| name.clone())
            .take(free)
            .collect();
        for name in due {
            if let Err(e) = self.start_ceremony(&name, false) {
                // Record the failure as a run, so a broken setup doesn't retry every pass.
                self.record_ceremony(&name, format!("Couldn't start: {e:#}"));
            }
        }
    }

    /// Start a ceremony run. `manual` = the human clicked Run now.
    pub(super) fn start_ceremony(&mut self, name: &str, manual: bool) -> Result<()> {
        self.ensure_model_up()?;
        let key = format!("{CEREMONY}{name}");
        if self.running.contains_key(&key) {
            anyhow::bail!("{name} is already running");
        }
        let c = self.ceremonies.get(name).cloned().context("no such ceremony")?;
        let open = ceremonies::open_proposals(&self.board);
        // A test run always gets to propose something; scheduled runs respect the backlog limit.
        let cap = if manual { c.max_per_run } else { c.max_per_run.min(c.max_open_backlog.saturating_sub(open)) };
        let repo = self.cfg.repo.clone();
        let project = &self.cfg.project;
        let spec = roles::build_ceremony(name, c.allow_commands, &repo, project)?;
        let pick = if c.tier.is_empty() {
            ModelPick::Role { role: Role::Dreamer, ticket_tier: None }
        } else {
            ModelPick::Tier(c.tier.clone())
        };
        let provider = (self.cfg.providers)(&pick)?;
        let model = provider.model_name();
        let cancel = Arc::new(AtomicBool::new(false));
        // A ceremony that runs commands gets a checkout of the base of its own:
        // commands install and build things, and your checkout is yours.
        let root = if c.allow_commands {
            let wt = self.cfg.worktrees_dir.join(format!("_ceremony-{name}"));
            git::detached_worktree(&repo, &wt, &self.base_ref()).context("couldn't check out the base branch")?;
            wt
        } else {
            repo.clone()
        };
        let mut ctx = self.tool_ctx(root, None);
        ctx.cancel = cancel.clone();
        // The dreamer's ideas must serve a goal (the retro's and docs gardener's needn't).
        ctx.goal_required = name == "dreamer";
        // Only the dreamer takes up the follow-ups left by coders and reviewers.
        let mut attachments = vec![("Board".to_string(), ceremonies::board_digest(&self.board, name == "dreamer"))];
        if name == "retro" {
            attachments.push(("Retro data".into(), self.retro_report()));
        }
        if name == "skillsmith" {
            attachments.push(("Skill data".into(), skillsmith::report(&repo, project, Utc::now())));
        }
        if name == "docs_gardener" {
            let since = self.ceremony_runs.get(name).map(|r| r.at);
            attachments.push(("Docs data".into(), docs::report(&repo, project, since)));
        }
        let job = Job {
            input: RunInput {
                ticket_markdown: ceremonies::brief(name, &c, cap.max(1)),
                attachments,
                images: vec![],
                open_items: vec![],
                red_green: None,
            },
            max_turns: project.turns_for(spec.role),
            spec,
            provider,
            model: model.clone(),
            ctx,
            transcript: repo
                .join(DIBBER_DIR)
                .join("runs")
                .join("ceremonies")
                .join(format!("{}-{name}.jsonl", Utc::now().format("%Y%m%d-%H%M%S"))),
            images: None,
            first_look: None,
        };
        let role = job.spec.role;
        let run = self.track(&key, role, cancel);
        self.emit(Event::RunStarted { ticket: key.clone(), role, model });
        std::thread::Builder::new().name(format!("dibber-{key}")).spawn({
            let tx = self.tx.clone();
            move || job.run(key, run, tx)
        })?;
        self.emit_ceremonies();
        Ok(())
    }

    /// A ceremony run ended: its proposals become backlog tickets.
    pub(super) fn finish_ceremony(&mut self, key: &str, outcome: Outcome, usage: Usage, model: String) -> Result<()> {
        let name = key.trim_start_matches(CEREMONY).to_string();
        let running = self.running.remove(key);
        let role = running.as_ref().map_or(Role::Ceremony, |r| r.role);
        let cap = self.ceremonies.get(&name).map_or(0, |c| c.max_per_run);
        if matches!(outcome, Outcome::ModelProblem { .. }) {
            // Not run: it is due again once the model server is back.
            self.emit(Event::RunFinished { ticket: key.to_string(), role, outcome: outcome_name(&outcome) });
            self.emit_ceremonies();
            return Ok(());
        }
        let result = match &outcome {
            Outcome::ProposeTickets { proposals, notes, skipped_leads } => {
                let mut ids = vec![];
                let mut made = vec![];
                let mut leads = vec![];
                let actor = format!("agent:{}", role.as_str());
                // A run can start before a ticket on the same thing merges, and
                // propose it again: one with the same title is that ticket.
                let mut repeats = vec![];
                let fresh: Vec<_> = proposals
                    .iter()
                    .filter(|d| match ceremonies::same_title(self.board.all(), &d.title) {
                        Some(id) => {
                            leads.extend(d.leads.iter().map(|l| (l.clone(), LeadStatus::Skipped, format!("see {id}"))));
                            repeats.push(id);
                            false
                        }
                        None => true,
                    })
                    .collect();
                for (i, d) in fresh.into_iter().take(cap).enumerate() {
                    let id = self.board.next_id(ceremonies::proposal_kind(&name));
                    let mut d = d.clone();
                    if d.class.is_none() && d.leads.iter().any(|l| self.lead_kind(l) == Some(LeadKind::Bug)) {
                        d.class = Some(PriorityClass::Bug);
                    }
                    let t = ceremonies::proposal_ticket(id.clone(), d.clone(), &name);
                    // The run's token use is recorded with its first proposal.
                    let run = (i == 0).then_some((model.as_str(), &usage));
                    self.save(t, None, &actor, run)?;
                    leads.extend(d.leads.iter().map(|l| (l.clone(), LeadStatus::Proposed, id.clone())));
                    made.push((id.clone(), d.title.trim().to_string()));
                    ids.push(id);
                }
                if name == "retro" {
                    let calibrated = self.calibrate_forecast();
                    let notes = match calibrated {
                        Some(c) => format!(
                            "{}

{c}",
                            notes.trim()
                        ),
                        None => notes.clone(),
                    };
                    self.save_retro(&notes, &made);
                }
                leads.extend(skipped_leads.iter().map(|s| (s.lead.clone(), LeadStatus::Skipped, s.reason.clone())));
                self.resolve_leads(leads, &actor)?;
                let notes = match repeats.as_slice() {
                    [] => notes.trim().to_string(),
                    r => format!("{} Left out what {} already covers.", notes.trim(), r.join(", ")),
                };
                if ids.is_empty() {
                    format!("Nothing worth proposing. {notes}")
                } else {
                    format!("Proposed {}. {notes}", ids.join(", "))
                }
            }
            Outcome::ProposeSkills { skills, notes } => {
                let actor = format!("agent:{}", role.as_str());
                let mut ids = vec![];
                for d in skills.iter().take(cap) {
                    // One open proposal per skill: a second one waits for your decision on the first.
                    let open = self.board.all().any(|t| {
                        t.meta.status == Status::Backlog
                            && t.meta.skill.as_ref().is_some_and(|s| s.name == d.name.trim())
                    });
                    if open {
                        continue;
                    }
                    let id = self.board.next_id(Kind::Proposal);
                    let t = skillsmith::proposal(&self.cfg.repo, id.clone(), d)?;
                    let run = ids.is_empty().then_some((model.as_str(), &usage));
                    self.save(t, None, &actor, run)?;
                    ids.push(id);
                }
                if ids.is_empty() {
                    format!("No skill changes. {}", notes.trim())
                } else {
                    format!("Proposed {}. {}", ids.join(", "), notes.trim())
                }
            }
            Outcome::Cancelled => match running.as_ref().and_then(|r| r.stalled.as_ref()) {
                Some((why, _)) => why.clone(),
                None => "Stopped before finishing.".to_string(),
            },
            Outcome::Failed { error } => format!("Failed: {error}"),
            other => format!("Ended without proposals ({}).", outcome_name(other)),
        };
        self.emit(Event::RunFinished { ticket: key.to_string(), role, outcome: outcome_name(&outcome) });
        self.emit(Event::Info(format!("Ceremony {name}: {}", first_line(&result))));
        self.record_ceremony(&name, result);
        Ok(())
    }

    /// `T-002/F1` -> that lead's kind.
    pub(super) fn lead_kind(&self, lead: &str) -> Option<LeadKind> {
        let (ticket, id) = lead.trim().split_once('/')?;
        self.board.get(ticket)?.meta.follow_ups.iter().find(|l| l.id == id).map(|l| l.kind)
    }

    /// Mark leads (`T-002/F1`) as proposed or skipped on the tickets that hold them.
    /// Unknown or already-resolved leads are ignored.
    pub(super) fn resolve_leads(&mut self, updates: Vec<(String, LeadStatus, String)>, actor: &str) -> Result<()> {
        let mut changed: BTreeMap<String, Ticket> = BTreeMap::new();
        for (lead, status, resolution) in updates {
            let Some((ticket, id)) = lead.trim().split_once('/') else { continue };
            let Some(t) = changed.get(ticket).cloned().or_else(|| self.board.get(ticket).cloned()) else { continue };
            let mut t = t;
            if let Some(l) = t.meta.follow_ups.iter_mut().find(|l| l.id == id && l.status == LeadStatus::Open) {
                l.status = status;
                l.resolution = resolution;
                changed.insert(ticket.to_string(), t);
            }
        }
        if changed.is_empty() {
            return Ok(());
        }
        let ids: Vec<String> = changed.keys().cloned().collect();
        for (_, mut t) in changed {
            workflow::render_follow_ups(&mut t);
            let status = t.meta.status;
            self.save(t, Some(status), actor, None)?;
        }
        self.commit_board(&format!("dibber: leads resolved on {}", ids.join(", ")));
        Ok(())
    }

    /// Keep yesterday's digest in `.dibber/digests/<date>.md` (local days),
    /// once a day. Quiet days get no file.
    pub(super) fn write_daily_digest(&mut self) {
        let today = chrono::Local::now().date_naive();
        if self.digest_day == Some(today) {
            return;
        }
        self.digest_day = Some(today);
        let Some(day) = today.pred_opt() else { return };
        let dir = digest::digests_dir(&self.cfg.repo);
        let path = dir.join(format!("{day}.md"));
        if path.exists() {
            return;
        }
        let utc = |d: chrono::NaiveDate| {
            d.and_hms_opt(0, 0, 0)
                .and_then(|t| t.and_local_timezone(chrono::Local).earliest())
                .map(|t| t.with_timezone(&Utc))
        };
        let (Some(from), Some(to)) = (utc(day), utc(today)) else { return };
        let log = metrics::load(&self.cfg.repo).unwrap_or_default();
        let d = digest::between(self.board.all(), &log, &forecast::load_records(&self.cfg.repo), from, to);
        if d.is_empty() {
            return;
        }
        let name = self.cfg.repo.file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_default();
        let written = std::fs::create_dir_all(&dir).and_then(|_| std::fs::write(&path, d.markdown(&name, from, to)));
        if let Err(e) = written {
            self.emit(Event::Error(format!("writing {} failed: {e}", path.display())));
        }
    }

    /// Bring the `[forecast]` guesses in line with how long finished work
    /// really took (`retro::calibrate`). Returns what changed, for the retro.
    pub(super) fn calibrate_forecast(&mut self) -> Option<String> {
        let repo = self.cfg.repo.clone();
        let log = metrics::load(&repo).unwrap_or_default();
        let tweaks = retro::calibrate(&metrics::histories(&log, Utc::now()), &self.cfg.project.forecast);
        let mut applied = vec![];
        for t in tweaks {
            match ProjectConfig::set_in_table(&repo, "forecast", t.key, t.new) {
                Ok(()) => applied.push(t),
                Err(e) => self.emit(Event::Error(format!("updating [forecast] {} failed: {e:#}", t.key))),
            }
        }
        let text = retro::calibration_text(&applied)?;
        if let Ok(p) = ProjectConfig::load(&repo) {
            self.cfg.project.forecast = p.forecast;
        }
        self.emit(Event::Info(format!(
            "Forecast guesses recalibrated: {}",
            applied.iter().map(|t| format!("{} {}→{}", t.key, t.old, t.new)).collect::<Vec<_>>().join(", ")
        )));
        Some(text)
    }

    /// What the retro works from: everything measured since the last retro.
    pub(super) fn retro_report(&self) -> String {
        let tickets: Vec<Ticket> = self.board.all().cloned().collect();
        let repo = &self.cfg.repo;
        retro::report(repo, &tickets, retro::last_retro(repo), Utc::now())
    }

    /// Keep the retro (notes, proposals, the data) in `.dibber/retros/`, so
    /// the next one can check whether its changes helped.
    pub(super) fn save_retro(&mut self, notes: &str, proposed: &[(String, String)]) {
        let report = self.retro_report();
        match retro::save(&self.cfg.repo, Utc::now(), notes, proposed, &report) {
            Ok(path) => {
                let name = path.file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_default();
                self.commit_board(&format!("dibber: retro {name}"));
            }
            Err(e) => self.emit(Event::Error(format!("saving the retro failed: {e:#}"))),
        }
    }

    pub(super) fn record_ceremony(&mut self, name: &str, result: String) {
        let run = LastRun { at: Utc::now(), done_count: self.done_count(), result };
        self.ceremony_runs.insert(name.to_string(), run);
        if let Err(e) = ceremonies::save_state(&self.cfg.repo, &self.ceremony_runs) {
            self.emit(Event::Error(format!("saving ceremony state failed: {e:#}")));
        }
        self.emit_ceremonies();
    }

    pub(super) fn save_ceremonies(&mut self, message: &str) -> Result<()> {
        ceremonies::save(&self.cfg.repo, &self.ceremonies)?;
        self.commit_board(message);
        self.emit_ceremonies();
        Ok(())
    }

    pub(super) fn emit_ceremonies(&self) {
        let list = self
            .ceremonies
            .iter()
            .map(|(name, def)| CeremonyInfo {
                name: name.clone(),
                def: def.clone(),
                builtin: ceremonies::is_builtin(name),
                instructions: roles::load_prompt(name, &self.cfg.repo).unwrap_or_default(),
                last: self.ceremony_runs.get(name).cloned(),
                running: self.running.contains_key(&format!("{CEREMONY}{name}")),
            })
            .collect();
        self.emit(Event::Ceremonies(list));
    }
}
