//! When Run can't start the app on the base branch, that is work for the
//! agents, not an error for the PM to read: Dibber files one ticket to make
//! the app start reliably, with what it saw. One open ticket at a time; a new
//! problem is added to it.

use super::*;

/// Titles start with this, so an open one is found again.
const TITLE: &str = "Make Run start the app reliably";

impl Orchestrator {
    /// File (or add to) the ticket that makes Run work. `problem` says what
    /// went wrong, with the server's output.
    pub(super) fn file_run_fix(&mut self, problem: &str) -> Result<()> {
        let open = self
            .board
            .all()
            .find(|t| t.meta.title.starts_with(TITLE) && !matches!(t.meta.status, Status::Done | Status::Dismissed))
            .cloned();
        if let Some(mut t) = open {
            let seen = t.section(sections::CONTEXT).is_some_and(|c| c.contains(problem.trim()));
            if !seen {
                t.append_section(sections::CONTEXT, &format!("**Seen again:**\n\n```\n{}\n```", problem.trim()));
                let from = t.meta.status;
                self.save(t, Some(from), "dibber", None)?;
            }
            return Ok(());
        }
        let id = self.board.next_id(Kind::Task);
        let preview = &self.cfg.project.preview;
        let mut t = Ticket::new(&id, TITLE, Kind::Task, Status::Todo);
        t.meta.size = Some(crate::ticket::Size::S);
        t.meta.priority =
            Some(Priority { value: 4, risk: 3, confidence: 1.0, rank_override: None, class: Some(PriorityClass::Bug) });
        t.set_section(
            sections::GOAL,
            "When the PM clicks Run, the app starts on the base branch and opens in their browser, every time."
                .to_string(),
        );
        t.set_section(
            sections::ACCEPTANCE,
            "- GIVEN the base branch WHEN Dibber runs the start command with a free port in `{port}` and `$PORT` \
             THEN the app answers on that port within the ready timeout"
                .to_string(),
        );
        t.set_section(
            sections::CONTEXT,
            format!(
                "Run uses `[preview]` in `.dibber/project.toml`: start = `{}`, url = `{}`. Dibber picks a free \
                 port and passes it as `{{port}}` and `$PORT`, so several copies can run at once. The app must \
                 listen on that port (and on localhost).\n\nWhat Dibber saw:\n\n```\n{}\n```\n\nFix the app's \
                 start script so it honors the port. If `[preview]` itself must change, say so in follow_ups: \
                 `.dibber/` isn't part of the branch.",
                preview.start,
                preview.url,
                problem.trim()
            ),
        );
        self.save(t, None, "dibber", None)?;
        self.emit(Event::Info(format!("Run didn't start the app; {id} will fix it.")));
        Ok(())
    }
}
