//! The assumptions ledger and trust from history (loosening or tightening gates).

use super::*;

impl Orchestrator {
    // ---------------- assumptions ledger ----------------

    /// Append what an agent assumed to the ledger and refresh the ticket's section.
    pub(super) fn record_assumptions(&self, t: &mut Ticket, role: Role, assumed: &[assumptions::Assumed]) {
        if assumed.is_empty() {
            return;
        }
        match assumptions::record(&self.cfg.repo, t.id(), role.as_str(), assumed) {
            Ok(ledger) => t.set_section(sections::ASSUMPTIONS, assumptions::render(&ledger, t.id())),
            Err(e) => self.emit(Event::Error(format!("recording assumptions failed: {e:#}"))),
        }
    }

    /// A new spec: what the last draft assumed no longer counts.
    pub(super) fn drop_draft_assumptions(&self, t: &mut Ticket, role: Role) {
        if t.section(sections::ASSUMPTIONS).is_none() {
            return;
        }
        match assumptions::drop_draft(&self.cfg.repo, t.id(), role.as_str()) {
            Ok(ledger) => t.set_section(sections::ASSUMPTIONS, assumptions::render(&ledger, t.id())),
            Err(e) => self.emit(Event::Error(format!("replacing the last draft's assumptions failed: {e:#}"))),
        }
    }

    /// You confirmed or rejected an assumption. A rejection files a follow-up
    /// request, so the refiner works out what was built on it.
    pub(super) fn review_assumption(&mut self, id: &str, confirm: bool) -> Result<()> {
        let mut ledger = assumptions::load(&self.cfg.repo);
        let entry = ledger.iter().find(|e| e.id == id).cloned().context("no such assumption")?;
        let ticket = entry.ticket.clone();
        if self.running.contains_key(&ticket) {
            anyhow::bail!("{ticket} is being worked on by an agent; stop it first");
        }
        let mut follow_up = String::new();
        if !confirm {
            follow_up = self.board.next_id(Kind::Request);
            let title = format!("Fix assumption {id}");
            let mut r = Ticket::new(&follow_up, title, Kind::Request, Status::Intake);
            r.append_section(sections::CONVERSATION, &format!("**You:** {}", assumptions::follow_up_text(&entry)));
            self.save(r, None, "human", None)?;
        }
        let status = if confirm { assumptions::Status::Confirmed } else { assumptions::Status::Rejected };
        assumptions::decide(&mut ledger, id, status, &follow_up)?;
        assumptions::write(&self.cfg.repo, &ledger)?;
        if let Some(mut t) = self.board.get(&ticket).cloned() {
            t.set_section(sections::ASSUMPTIONS, assumptions::render(&ledger, &ticket));
            let status = t.meta.status;
            self.save(t, Some(status), "human", None)?;
        }
        self.commit_board(&format!("dibber: assumption {id} {}", if confirm { "confirmed" } else { "rejected" }));
        Ok(())
    }

    // ---------------- trust from history ----------------
    //
    // `trust.rs` decides; this is the single writer carrying it out. Loosening
    // is only ever proposed (a card in the Inbox); tightening happens at once
    // and says why.

    pub(super) fn record_trust(&self, gate: trust::GateKind, ticket: &str, outcome: trust::Outcome) {
        let size = self.board.get(ticket).and_then(|t| t.meta.size).filter(|_| outcome == trust::Outcome::Red);
        let e = trust::Entry { gate, ticket: ticket.to_string(), outcome, at: Utc::now(), size };
        if let Err(e) = trust::append(&self.cfg.repo, &e) {
            self.emit(Event::Error(format!("recording trust history failed: {e:#}")));
        }
    }

    /// Set a gate in project.toml and in memory.
    pub(super) fn set_gate(&mut self, gate: trust::GateKind, to: Gate) -> Result<()> {
        ProjectConfig::set_in_table(&self.cfg.repo, "autonomy", gate.key(), to.as_str())?;
        gate.set(&mut self.cfg.project.autonomy, to);
        Ok(())
    }

    /// You decided on a spec or merge: tighten the gate if a spot check was
    /// rejected, and propose loosening it if the history now says so.
    pub(super) fn review_trust(&mut self, ticket: &str, from: Status, sampled: bool) {
        let Some(gate) = trust::GateKind::of_status(from) else { return };
        let Ok(log) = metrics::load(&self.cfg.repo) else { return };
        let history = trust::history(&log, trust::load(&self.cfg.repo));
        let last = history.iter().rev().find(|e| e.ticket == ticket && e.gate == gate).map(|e| e.outcome);
        if sampled && last == Some(trust::Outcome::Rejected) {
            let why = format!("you sent back {ticket}, a spot check of the {}", gate.label());
            return self.tighten_gate(gate, &why);
        }
        let a = &self.cfg.project.autonomy;
        let open = self
            .board
            .all()
            .any(|t| t.meta.status == Status::Backlog && t.meta.trust.as_ref().is_some_and(|p| p.gate == gate));
        let Some(p) = trust::propose(&history, gate, a).filter(|_| !open) else { return };
        let id = self.board.next_id(Kind::Proposal);
        let title = format!(
            "Let {} {}",
            gate.label(),
            if p.to == Gate::Never { "run on its own" } else { "wait only when risky" }
        );
        let mut card = Ticket::new(&id, title, Kind::Proposal, Status::Backlog);
        card.set_section(sections::GOAL, format!("{} Loosen `{}` to `{}`.", p.evidence, gate.key(), p.to.as_str()));
        card.meta.trust = Some(p);
        match self.save(card, None, "dibber", None) {
            Ok(()) => self
                .emit(Event::Info(format!("{id}: your {} can be loosened. The offer is in your Inbox.", gate.label()))),
            Err(e) => self.emit(Event::Error(format!("filing the trust card failed: {e:#}"))),
        }
    }

    /// One step tighter, with the reason shown to you.
    pub(super) fn tighten_gate(&mut self, gate: trust::GateKind, why: &str) {
        let Some(to) = trust::tighten(gate.current(&self.cfg.project.autonomy)) else { return };
        match self.set_gate(gate, to) {
            Ok(()) => self.emit(Event::Info(format!("Tightened {} to `{}` because {why}.", gate.key(), to.as_str()))),
            Err(e) => self.emit(Event::Error(format!("tightening {} failed: {e:#}", gate.key()))),
        }
    }

    /// You approved a trust card: loosen the gate, remember the answer.
    pub(super) fn apply_trust(&mut self, t: &mut Ticket, p: &trust::Proposal) -> Result<()> {
        self.set_gate(p.gate, p.to)?;
        self.record_trust(p.gate, t.id(), trust::Outcome::Raised);
        t.append_section(sections::SUMMARY, &format!("Approved: `{}` is now `{}`.", p.gate.key(), p.to.as_str()));
        workflow::move_to(t, Status::Done)
    }
}
