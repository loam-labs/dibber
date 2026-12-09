//! Snoozed Inbox items: "not now, ask me at office hours".
//!
//! A snooze hides one question until the next office-hours time
//! (`[notify] office_hours`), or 09:00 tomorrow if there are none. It is
//! keyed by the question itself, so a new question on the same ticket shows
//! at once. Snoozes are yours, not the project's: they live in
//! `~/.dibber/snoozed.json`, never in a repo.

use std::path::{Path, PathBuf};

use anyhow::Result;
use chrono::{DateTime, Duration, Local, NaiveDateTime, NaiveTime, TimeZone, Utc};
use serde::{Deserialize, Serialize};

use crate::config::{NotifyConfig, dibber_home};

/// When a snooze made at `now` ends: the next office-hours time after it,
/// or 09:00 the next morning without office hours.
pub fn wake_time(cfg: &NotifyConfig, now: NaiveDateTime) -> NaiveDateTime {
    let times: Vec<NaiveTime> =
        cfg.office_hours.iter().filter_map(|s| NaiveTime::parse_from_str(s.trim(), "%H:%M").ok()).collect();
    let tomorrow = now.date() + Duration::days(1);
    if times.is_empty() {
        return tomorrow.and_time(NaiveTime::from_hms_opt(9, 0, 0).unwrap_or_default());
    }
    let mut candidates: Vec<NaiveDateTime> =
        times.iter().flat_map(|t| [now.date().and_time(*t), tomorrow.and_time(*t)]).filter(|at| *at > now).collect();
    candidates.sort();
    candidates[0]
}

/// One snoozed question.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct Entry {
    /// The project's folder, so two projects' T-001 don't mix.
    pub project: PathBuf,
    pub id: String,
    /// What you were asked; a different question isn't snoozed.
    pub ask: String,
    pub until: DateTime<Utc>,
}

/// Every snooze still running.
#[derive(Serialize, Deserialize, Clone, Debug, Default, PartialEq)]
pub struct Snoozes {
    pub entries: Vec<Entry>,
}

fn path() -> PathBuf {
    dibber_home().join("snoozed.json")
}

impl Snoozes {
    /// The saved snoozes; none if the file is missing or unreadable.
    pub fn load() -> Self {
        std::fs::read_to_string(path()).ok().and_then(|s| serde_json::from_str(&s).ok()).unwrap_or_default()
    }

    pub fn save(&self) -> Result<()> {
        let p = path();
        if let Some(dir) = p.parent() {
            std::fs::create_dir_all(dir)?;
        }
        std::fs::write(p, serde_json::to_string_pretty(self)?)?;
        Ok(())
    }

    /// Snooze one question until `until`, replacing an earlier snooze of it.
    pub fn add(&mut self, project: &Path, id: &str, ask: &str, until: DateTime<Utc>) {
        self.entries.retain(|e| !(e.project == project && e.id == id));
        self.entries.push(Entry { project: project.to_path_buf(), id: id.into(), ask: ask.into(), until });
    }

    /// Is this question hidden right now?
    pub fn hides(&self, project: &Path, id: &str, ask: &str, now: DateTime<Utc>) -> bool {
        self.entries.iter().any(|e| e.project == project && e.id == id && e.ask == ask && e.until > now)
    }

    /// Drop the snoozes that have ended. True if any were.
    pub fn prune(&mut self, now: DateTime<Utc>) -> bool {
        let before = self.entries.len();
        self.entries.retain(|e| e.until > now);
        self.entries.len() != before
    }

    /// The earliest time a snooze ends, if any are running.
    pub fn next_wake(&self, now: DateTime<Utc>) -> Option<DateTime<Utc>> {
        self.entries.iter().map(|e| e.until).filter(|u| *u > now).min()
    }
}

/// `wake_time` for a snooze made now, in UTC for storing.
pub fn wake_from_now(cfg: &NotifyConfig) -> DateTime<Utc> {
    let at = wake_time(cfg, Local::now().naive_local());
    Local
        .from_local_datetime(&at)
        .earliest()
        .map(|t| t.with_timezone(&Utc))
        .unwrap_or_else(|| Utc::now() + Duration::hours(3))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn at(s: &str) -> NaiveDateTime {
        NaiveDateTime::parse_from_str(s, "%Y-%m-%d %H:%M").unwrap()
    }

    fn office(times: &[&str]) -> NotifyConfig {
        NotifyConfig { office_hours: times.iter().map(|s| s.to_string()).collect(), ..Default::default() }
    }

    #[test]
    fn wakes_at_the_next_office_hours_time() {
        let cfg = office(&["16:00", "09:30"]);
        assert_eq!(wake_time(&cfg, at("2026-12-08 08:00")), at("2026-12-08 09:30"));
        assert_eq!(wake_time(&cfg, at("2026-12-08 10:00")), at("2026-12-08 16:00"));
        // Past the last one: the first one tomorrow. Exactly on a time: the next one.
        assert_eq!(wake_time(&cfg, at("2026-12-08 17:00")), at("2026-12-09 09:30"));
        assert_eq!(wake_time(&cfg, at("2026-12-08 16:00")), at("2026-12-09 09:30"));
    }

    #[test]
    fn without_office_hours_it_wakes_tomorrow_morning() {
        assert_eq!(wake_time(&office(&[]), at("2026-12-08 08:00")), at("2026-12-09 09:00"));
        assert_eq!(wake_time(&office(&["soon"]), at("2026-12-08 23:30")), at("2026-12-09 09:00"));
    }

    #[test]
    fn hides_only_that_question_until_it_wakes() {
        let now = Utc::now();
        let p = Path::new("/work/shop");
        let mut s = Snoozes::default();
        s.add(p, "T-005", "Approve the merge", now + Duration::hours(2));
        assert!(s.hides(p, "T-005", "Approve the merge", now));
        assert!(!s.hides(p, "T-005", "Decide: run it at night?", now), "a new question shows at once");
        assert!(!s.hides(Path::new("/work/other"), "T-005", "Approve the merge", now));
        assert!(!s.hides(p, "T-005", "Approve the merge", now + Duration::hours(3)));
        assert_eq!(s.next_wake(now), Some(now + Duration::hours(2)));

        // Snoozing again replaces the old one; pruning drops what ended.
        s.add(p, "T-005", "Approve the merge", now + Duration::hours(1));
        assert_eq!(s.entries.len(), 1);
        assert!(s.prune(now + Duration::hours(1)));
        assert!(s.entries.is_empty());
    }
}
