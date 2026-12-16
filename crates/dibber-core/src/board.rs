//! The board: all tickets of one project, loaded from `.dibber/tickets/*.md`
//! and, for finished tickets filed away, `.dibber/archive/*.md` (`archive.rs`).
//!
//! Only the orchestrator thread owns a `Board` and writes through it (single
//! writer). Agents never touch ticket files.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};

use crate::archive;
use crate::config::DIBBER_DIR;
use crate::ticket::{Kind, Status, Ticket};

/// The tickets of one repo, loaded from `.dibber/tickets/`.
pub struct Board {
    repo: PathBuf,
    /// id -> (ticket, file it was loaded from / last saved to)
    tickets: BTreeMap<String, (Ticket, PathBuf)>,
    /// Ids used elsewhere (the remote's board), never handed out here.
    taken: BTreeSet<String>,
    /// Archived tickets whose files were compacted away: only their line in
    /// the archive index is left. They were finished, so they count as done.
    compacted: BTreeSet<String>,
}

impl Board {
    /// The folder holding the ticket files.
    pub fn tickets_dir(repo: &Path) -> PathBuf {
        repo.join(DIBBER_DIR).join("tickets")
    }

    /// Load every ticket in the repo's board, archived ones included.
    pub fn load(repo: &Path) -> Result<Self> {
        let dir = Self::tickets_dir(repo);
        std::fs::create_dir_all(&dir)?;
        let mut tickets = BTreeMap::new();
        for d in [dir, archive::dir(repo)] {
            let Ok(entries) = std::fs::read_dir(&d) else { continue };
            for entry in entries {
                let path = entry?.path();
                if path.extension().is_none_or(|e| e != "md") || path.file_name().is_some_and(|n| n == "index.md") {
                    continue;
                }
                let text = std::fs::read_to_string(&path)?;
                let t = Ticket::parse(&text).with_context(|| format!("loading {}", path.display()))?;
                tickets.insert(t.meta.id.clone(), (t, path));
            }
        }
        let index = std::fs::read_to_string(archive::index_path(repo)).unwrap_or_default();
        let compacted = archive::indexed_ids(&index).into_iter().filter(|id| !tickets.contains_key(id)).collect();
        Ok(Self { repo: repo.to_path_buf(), tickets, taken: BTreeSet::new(), compacted })
    }

    /// The repo this board belongs to.
    pub fn repo(&self) -> &Path {
        &self.repo
    }

    /// A ticket by id.
    pub fn get(&self, id: &str) -> Option<&Ticket> {
        self.tickets.get(id).map(|(t, _)| t)
    }

    /// All tickets, in no particular order.
    pub fn all(&self) -> impl Iterator<Item = &Ticket> {
        self.tickets.values().map(|(t, _)| t)
    }

    /// The tickets on the board: everything not archived.
    pub fn active(&self) -> impl Iterator<Item = &Ticket> {
        self.all().filter(|t| !t.meta.archived)
    }

    /// The file a ticket was loaded from or last saved to.
    pub fn path_of(&self, id: &str) -> Option<&Path> {
        self.tickets.get(id).map(|(_, p)| p.as_path())
    }

    /// Forget a compacted ticket: its file is gone, its index line stays.
    pub fn forget(&mut self, id: &str) {
        if self.tickets.remove(id).is_some() {
            self.compacted.insert(id.to_string());
        }
    }

    /// The tickets currently in `status`.
    pub fn with_status(&self, status: Status) -> impl Iterator<Item = &Ticket> {
        self.all().filter(move |t| t.meta.status == status)
    }

    /// Ids another board on this repo uses (the remote's): new tickets skip them.
    pub fn note_taken(&mut self, ids: impl IntoIterator<Item = String>) {
        self.taken.extend(ids);
    }

    /// Next free id for a kind: `R-001`, `T-014`, ... past every id here
    /// and every id noted as taken elsewhere.
    pub fn next_id(&self, kind: Kind) -> String {
        let prefix = kind.id_prefix();
        let max = self
            .tickets
            .keys()
            .chain(self.taken.iter())
            .chain(self.compacted.iter())
            .filter_map(|id| id.strip_prefix(prefix)?.strip_prefix('-')?.parse::<u32>().ok())
            .max()
            .unwrap_or(0);
        format!("{prefix}-{:03}", max + 1)
    }

    /// Create, save and return a new ticket.
    pub fn create(&mut self, kind: Kind, title: &str, status: Status) -> Result<Ticket> {
        let t = Ticket::new(self.next_id(kind), title, kind, status);
        self.save(t.clone())?;
        Ok(t)
    }

    /// Persist a ticket atomically (write temp file, then rename over).
    pub fn save(&mut self, t: Ticket) -> Result<PathBuf> {
        let dir = if t.meta.archived { archive::dir(&self.repo) } else { Self::tickets_dir(&self.repo) };
        std::fs::create_dir_all(&dir)?;
        let path = dir.join(format!("{}-{}.md", t.meta.id, slug(&t.meta.title)));
        let tmp = path.with_extension("md.tmp");
        std::fs::write(&tmp, t.to_markdown())?;
        std::fs::rename(&tmp, &path)?;
        // Title changed or (un)archived => new path => remove the old file.
        if let Some((_, old)) = self.tickets.get(&t.meta.id)
            && *old != path
        {
            let _ = std::fs::remove_file(old);
        }
        self.tickets.insert(t.meta.id.clone(), (t, path.clone()));
        Ok(path)
    }

    /// True when every ticket this one depends on is done.
    pub fn deps_done(&self, t: &Ticket) -> bool {
        t.meta
            .depends_on
            .iter()
            .all(|d| self.compacted.contains(d) || self.get(d).is_some_and(|x| x.meta.status == Status::Done))
    }
}

/// `"Show login error!"` -> `"show-login-error"` (max 40 chars).
pub fn slug(title: &str) -> String {
    let mut s = String::new();
    for c in title.chars() {
        if c.is_ascii_alphanumeric() {
            s.push(c.to_ascii_lowercase());
        } else if !s.ends_with('-') && !s.is_empty() {
            s.push('-');
        }
    }
    let s = s.trim_end_matches('-');
    s.chars().take(40).collect::<String>().trim_end_matches('-').to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_repo(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("dibber-test-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn ids_taken_elsewhere_are_skipped() {
        let repo = temp_repo("board-taken");
        let mut b = Board::load(&repo).unwrap();
        b.create(Kind::Task, "Ours", Status::Todo).unwrap();
        // Someone else's Dibber already pushed T-002 and T-005 to the remote.
        b.note_taken(["T-002".to_string(), "T-005".to_string(), "R-001".to_string()]);
        assert_eq!(b.next_id(Kind::Task), "T-006");
        assert_eq!(b.next_id(Kind::Request), "R-002");
    }

    #[test]
    fn slugs() {
        assert_eq!(slug("Show login error!"), "show-login-error");
        assert_eq!(slug("  --A  b--"), "a-b");
    }

    #[test]
    fn ids_save_and_reload() {
        let repo = temp_repo("board");
        let mut b = Board::load(&repo).unwrap();
        assert_eq!(b.next_id(Kind::Request), "R-001");
        b.create(Kind::Request, "Login", Status::Intake).unwrap();
        b.create(Kind::Task, "A", Status::Todo).unwrap();
        let mut t = b.create(Kind::Task, "B", Status::Todo).unwrap();
        assert_eq!(t.id(), "T-002");
        assert_eq!(b.next_id(Kind::Request), "R-002");

        // Renaming moves the file instead of leaving a stale copy.
        t.meta.title = "B renamed".into();
        b.save(t).unwrap();
        let files = std::fs::read_dir(Board::tickets_dir(&repo)).unwrap().count();
        assert_eq!(files, 3);

        let b = Board::load(&repo).unwrap();
        assert_eq!(b.all().count(), 3);
        assert_eq!(b.get("T-002").unwrap().meta.title, "B renamed");
        let _ = std::fs::remove_dir_all(&repo);
    }

    #[test]
    fn archived_tickets_move_folders_and_compacted_ids_stay_taken() {
        let repo = temp_repo("board-archive");
        let mut b = Board::load(&repo).unwrap();
        let mut a = b.create(Kind::Task, "A", Status::Done).unwrap();
        let mut c = b.create(Kind::Task, "C", Status::Todo).unwrap();
        c.meta.depends_on = vec![a.id().to_string()];
        b.save(c.clone()).unwrap();

        a.meta.archived = true;
        let path = b.save(a.clone()).unwrap();
        assert!(path.starts_with(archive::dir(&repo)));
        assert_eq!(std::fs::read_dir(Board::tickets_dir(&repo)).unwrap().count(), 1, "only C is left there");
        let b2 = Board::load(&repo).unwrap();
        assert!(b2.get("T-001").unwrap().meta.archived);
        assert_eq!(b2.active().map(|t| t.id()).collect::<Vec<_>>(), ["T-002"]);

        // Compacted: the file goes, the index line keeps the id taken and done.
        std::fs::write(archive::index_path(&repo), archive::append_to_index("", &archive::index_entries(&[&a])))
            .unwrap();
        std::fs::remove_file(&path).unwrap();
        let b3 = Board::load(&repo).unwrap();
        assert!(b3.get("T-001").is_none());
        assert_eq!(b3.next_id(Kind::Task), "T-003");
        assert!(b3.deps_done(b3.get("T-002").unwrap()));

        // Restored: back on the board.
        a.meta.archived = false;
        b.save(a).unwrap();
        assert_eq!(std::fs::read_dir(archive::dir(&repo)).unwrap().count(), 1, "only the index is left there");
        let _ = std::fs::remove_dir_all(&repo);
    }

    #[test]
    fn dependencies() {
        let repo = temp_repo("deps");
        let mut b = Board::load(&repo).unwrap();
        let a = b.create(Kind::Task, "A", Status::Todo).unwrap();
        let mut c = b.create(Kind::Task, "C", Status::Todo).unwrap();
        c.meta.depends_on = vec![a.id().to_string()];
        assert!(!b.deps_done(&c));
        let mut a = a;
        a.meta.status = Status::Done;
        b.save(a).unwrap();
        assert!(b.deps_done(&c));
        let _ = std::fs::remove_dir_all(&repo);
    }
}
