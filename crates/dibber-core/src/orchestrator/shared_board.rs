//! Two boards on one repo (another developer's Dibber, or a second clone):
//! new tickets never reuse an id the remote's board already has, and when
//! the remote carries tickets this board doesn't, say so once. Not solved
//! yet: two boards can still pick up the same request. The direction is a
//! board on its own branch with ticket claims as leases (see docs/ROADMAP.md).

use super::*;

impl Orchestrator {
    /// Read the ticket ids on `<remote>/<base>` (as last fetched) into the
    /// board's taken set, and point out tickets that aren't ours.
    pub(super) fn note_remote_board(&mut self) {
        let remote = format!("{}/{}", self.cfg.project.github.remote, self.cfg.project.base_branch);
        if !git::ref_exists(&self.cfg.repo, &remote) {
            return;
        }
        let theirs = git::ticket_files_at(&self.cfg.repo, &remote);
        let dir = Board::tickets_dir(&self.cfg.repo);
        let mut foreign: Vec<String> = theirs
            .iter()
            .filter(|(id, file)| self.board.get(id).is_none() && !dir.join(file).exists())
            .map(|(id, _)| id.clone())
            .collect();
        self.board.note_taken(theirs.into_iter().map(|(id, _)| id));
        foreign.sort();
        if foreign.len() > self.foreign_tickets {
            let shown: Vec<&str> = foreign.iter().take(5).map(String::as_str).collect();
            self.emit(Event::Info(format!(
                "{remote} has tickets this board doesn't ({}{}): someone else's Dibber may be working on this \
                 repo too. New tickets here skip their numbers; to avoid doing the same work twice, pause one \
                 board or split the requests between you.",
                shown.join(", "),
                if foreign.len() > 5 { ", …" } else { "" }
            )));
        }
        self.foreign_tickets = foreign.len();
    }
}
