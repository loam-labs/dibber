//! Filing finished tickets away (`archive.rs` has the rules) and putting
//! one back on the board when you ask.

use super::*;
use crate::archive;

impl Orchestrator {
    /// At startup and every few hours: archive the tickets that are due, add
    /// them to the index, and compact archived files old enough to go. One
    /// board commit for the lot.
    pub(super) fn archive_finished(&mut self) {
        if let Err(e) = self.try_archive() {
            self.emit(Event::Error(format!("Couldn't archive finished tickets: {e:#}")));
        }
    }

    fn try_archive(&mut self) -> Result<()> {
        let repo = self.cfg.repo.clone();
        let now = Utc::now();
        let last_retro = retro::last_retro(&repo);
        let due = archive::plan(&self.board, now, last_retro);
        let old = archive::compactable(&self.board, now);
        if due.is_empty() && old.is_empty() {
            return Ok(());
        }

        let mut batch = vec![];
        for id in &due {
            let Some(mut t) = self.board.get(id).cloned() else { continue };
            t.meta.archived = true;
            self.board.save(t.clone())?;
            batch.push(t);
        }
        if !batch.is_empty() {
            let refs: Vec<&Ticket> = batch.iter().collect();
            let path = archive::index_path(&repo);
            let existing = std::fs::read_to_string(&path).unwrap_or_default();
            std::fs::write(&path, archive::append_to_index(&existing, &archive::index_entries(&refs)))?;
        }

        // Compacting: the file goes (git keeps it), and so do the run logs
        // and screenshots nobody will look at again.
        let dibber = repo.join(DIBBER_DIR);
        for id in &old {
            if let Some(path) = self.board.path_of(id) {
                std::fs::remove_file(path)?;
            }
            let _ = std::fs::remove_dir_all(dibber.join("runs").join(id));
            let _ = std::fs::remove_dir_all(dibber.join("shots").join(id));
            self.board.forget(id);
        }

        let mut parts = vec![];
        if !batch.is_empty() {
            parts.push(format!("archived {}", batch.len()));
        }
        if !old.is_empty() {
            parts.push(format!("compacted {}", old.len()));
        }
        self.commit_board(&format!("dibber: {} finished tickets", parts.join(", ")));
        self.emit(Event::Snapshot(self.board.all().cloned().collect()));
        Ok(())
    }

    /// Put an archived ticket back on the board. It counts as freshly
    /// finished, so it stays a week before the archive takes it again.
    pub(super) fn restore(&mut self, id: &str) -> Result<()> {
        let Some(mut t) = self.board.get(id).cloned() else {
            anyhow::bail!("{id} isn't in the archive any more; its history is in git");
        };
        if !t.meta.archived {
            return Ok(());
        }
        t.meta.archived = false;
        t.meta.updated = Utc::now();
        self.board.save(t.clone())?;
        self.commit_board(&format!("dibber: {id} restored from the archive"));
        self.emit(Event::TicketChanged(Box::new(t)));
        Ok(())
    }
}
