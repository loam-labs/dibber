//! Applying a workflow `Effect`, skill proposals, ranks, and fanning a spec out into tasks.

use super::*;

impl Orchestrator {
    /// An approved skill proposal (now `merging`). Skills in `.agents/skills/`
    /// are code, so the change is committed on the proposal's own branch and
    /// merged like any ticket (a PR in PR mode; the base never gets an
    /// unpushed code commit). Switching off a built-in or global skill only
    /// edits project.toml, so that ticket is done at once.
    pub(super) fn apply_skill(&mut self, t: &mut Ticket, change: &crate::ticket::SkillChange) -> Result<()> {
        let today = chrono::Local::now().date_naive();
        let repo = self.cfg.repo.clone();
        if !skillsmith::writes_files(&repo, change) {
            let done = skillsmith::apply(&repo, &repo, t.id(), change, today)?;
            t.append_section(sections::SUMMARY, &done);
            workflow::move_to(t, Status::Done)?;
            if let Ok(p) = ProjectConfig::load(&repo) {
                self.cfg.project.skills = p.skills; // a switched-off built-in
            }
            return Ok(());
        }
        if !self.setup.code_ready {
            anyhow::bail!("skills are committed like code, and code work is waiting on git setup (see the banner)");
        }
        let id = t.id().to_string();
        let branch = t.meta.branch.clone().unwrap_or_else(|| format!("dibber/{id}"));
        let wt = self.worktree_path(&id);
        let base_ref = self.base_ref();
        git::ensure_worktree(&repo, &wt, &branch, &base_ref)?;
        let done = skillsmith::apply(&repo, &wt, &id, change, today)?;
        git::commit_all(&wt, &format!("{id}: {} {}", change.action.label(), change.name))?;
        t.meta.branch = Some(branch);
        t.append_section(sections::SUMMARY, &done);
        Ok(())
    }

    pub(super) fn effect(&mut self, ticket: &str, effect: Effect) -> Result<()> {
        match effect {
            Effect::None => {}
            Effect::CreateTickets(drafts) => self.fan_out(ticket, drafts)?,
            Effect::StartMerge => self.merge(ticket),
            // Applied before the ticket was saved; a file change now merges.
            Effect::ApplySkill(_) => {
                if self.board.get(ticket).is_some_and(|t| t.meta.status == Status::Merging) {
                    self.merge(ticket);
                }
            }
            // Filed before the request was saved.
            Effect::FollowUp(_) => {}
            // Applied before the card was saved.
            Effect::ApplyTrust(_) => {}
            // Applied before the ticket was saved; the settings changed, so look again.
            Effect::ApplySetup => self.check_setup(),
            Effect::StartChat => {
                // The status didn't change, so save() didn't commit the message.
                self.note_board(&format!("dibber: {ticket} chat"));
                if self.model_down.is_some() {
                    // Replied to when the server is back (`run_queued`).
                    if !self.queued_chats.iter().any(|t| t == ticket) {
                        self.queued_chats.push(ticket.to_string());
                    }
                    self.emit(Event::Info(format!("{ticket}: your message is {QUEUED}.")));
                } else {
                    self.start_chat(ticket)?;
                }
            }
        }
        Ok(())
    }

    /// The human reordered cards: pin (or unpin) their positions, one commit.
    pub(super) fn set_ranks(&mut self, ranks: Vec<(String, Option<u32>)>) -> Result<()> {
        let mut ids = vec![];
        for (id, rank) in ranks {
            let Some(mut t) = self.board.get(&id).cloned() else { continue };
            match (&mut t.meta.priority, rank) {
                (Some(p), r) => p.rank_override = r,
                (None, Some(r)) => t.meta.priority = Some(Priority { rank_override: Some(r), ..priority::DEFAULT }),
                (None, None) => continue,
            }
            let status = t.meta.status;
            self.save(t, Some(status), "human", None)?;
            ids.push(id);
        }
        if !ids.is_empty() {
            self.forecast_dirty = true;
            self.note_board(&format!("dibber: reorder {}", ids.join(", ")));
        }
        Ok(())
    }

    /// Spec approved: create one self-contained task per draft.
    pub(super) fn fan_out(&mut self, parent_id: &str, drafts: Vec<TicketDraft>) -> Result<()> {
        let parent_title = self.board.get(parent_id).map(|p| p.meta.title.clone()).unwrap_or_default();
        let parent_priority = self.board.get(parent_id).and_then(|p| p.meta.priority.clone());
        let parent_goal = self.board.get(parent_id).and_then(|p| p.meta.goal.clone());
        let research = self.board.get(parent_id).and_then(|p| p.section(sections::RESEARCH)).map(str::to_string);
        let mut ids: Vec<String> = vec![];
        // A walking skeleton that hasn't merged, from an earlier request or this one: the
        // other tasks wait for it, also when the refiner forgot to say so.
        let mut skeleton = roles::open_skeleton(self.board.all()).map(|t| t.id().to_string());
        for d in drafts {
            let id = self.board.next_id(Kind::Task);
            let mut t = Ticket::new(&id, d.title.trim(), Kind::Task, Status::Todo);
            t.meta.parent = Some(parent_id.to_string());
            t.meta.depends_on = d.depends_on.iter().filter_map(|i| ids.get(*i).cloned()).collect();
            if roles::is_skeleton(&t) {
                skeleton = skeleton.or(Some(id.clone()));
            } else if let Some(s) = skeleton.as_ref().filter(|s| !t.meta.depends_on.contains(s)) {
                t.meta.depends_on.push(s.clone());
            }
            t.meta.size = Some(d.size);
            t.meta.tier = d.tier.clone().filter(|s| !s.trim().is_empty());
            t.meta.priority = task_priority(&d, parent_priority.as_ref());
            // A task serves the goal it names, else its request's.
            t.meta.goal = d
                .goal_id
                .clone()
                .map(|g| product::normalize_id(&g))
                .filter(|g| !g.is_empty())
                .or_else(|| parent_goal.clone());
            t.set_section(sections::USER_STORY, d.user_story);
            t.set_section(sections::GOAL, d.goal);
            t.set_section(sections::ACCEPTANCE, d.bdd);
            t.set_section(sections::CONTEXT, format!("{}\n\nPart of {parent_id}: {parent_title}", d.pointers.trim()));
            // What the refiner looked up, so the coder and reviewer don't look it up again.
            if let Some(r) = &research {
                t.set_section(sections::RESEARCH, r);
            }
            self.save(t, None, "dibber", None)?;
            ids.push(id);
        }
        if let Some(parent) = self.board.get(parent_id).cloned() {
            self.fan_out_images(&parent, &ids)?;
        }
        Ok(())
    }
}
