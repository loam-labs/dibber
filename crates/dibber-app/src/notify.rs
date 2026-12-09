//! OS notifications, only for things that wait on you (questions, spec and
//! merge review, escalations), batched so a burst becomes one notification,
//! and skipped while Dibber's window is in front (the badges already show it).
//! During quiet hours (`[notify] quiet_hours`) only urgent news comes through:
//! a decision that holds up other work while that project's agents idle. The
//! rest waits and arrives as one notification when the quiet hours end.
//! With office hours (`[notify] office_hours`) routine news also waits
//! between those times and goes out as one batch at each.
//!
//! Windows: a native toast under our own app id (see `winnotify.rs`); the
//! others use the OS's own notifier. Titles and text go in as arguments or
//! escaped XML, never spliced into a script. A click opens a `dibber://` deep
//! link: the ticket for a single item, the Inbox for a batch.

use dibber_core::deeplink::DeepLink;
#[cfg(target_os = "macos")]
use std::process::Command;
#[cfg(not(windows))]
use std::process::Stdio;
use std::time::{Duration, Instant};

/// At most one notification per this long; more news waits and is batched.
const MIN_GAP: Duration = Duration::from_secs(60);

#[derive(Default)]
pub struct Notifier {
    /// ("proj · T-001 merge review: Add hello file", urgent, its ticket), oldest first.
    pending: Vec<(String, bool, DeepLink)>,
    last: Option<Instant>,
    /// Office hours: when we last looked at the clock, and whether a slot
    /// has passed whose batch hasn't gone out yet.
    checked: Option<chrono::NaiveDateTime>,
    slot_open: bool,
}

impl Notifier {
    pub fn push(&mut self, line: String, urgent: bool, link: DeepLink) {
        match self.pending.iter_mut().find(|(l, ..)| *l == line) {
            Some(p) => p.1 |= urgent,
            None => self.pending.push((line, urgent, link)),
        }
    }

    /// Should routine news wait for the next office-hours slot? A slot that
    /// passed stays open until its batch goes out (quiet hours or the gap
    /// may delay it).
    pub fn office_hold(&mut self, cfg: &dibber_core::config::NotifyConfig, now: chrono::NaiveDateTime) -> bool {
        if !cfg.has_office_hours() {
            return false;
        }
        let since = self.checked.replace(now).unwrap_or(now);
        self.slot_open |= cfg.office_due(since, now);
        !self.slot_open
    }

    /// Send what's pending if it's been long enough. While the window is in
    /// front, pending news is dropped: you're already looking. In quiet
    /// hours only urgent news goes out; the rest keeps.
    pub fn flush(&mut self, window_active: bool, quiet: bool) {
        if self.pending.is_empty() || window_active {
            // Nothing to batch, or you're looking: an open slot has done its job.
            self.pending.clear();
            self.slot_open = false;
            return;
        }
        if self.last.is_some_and(|t| t.elapsed() < MIN_GAP) {
            return;
        }
        let sending: Vec<(String, bool, DeepLink)> = if quiet {
            let (urgent, rest): (Vec<_>, Vec<_>) = std::mem::take(&mut self.pending).into_iter().partition(|p| p.1);
            self.pending = rest;
            urgent
        } else {
            std::mem::take(&mut self.pending)
        };
        if sending.is_empty() {
            return;
        }
        if !quiet {
            self.slot_open = false;
        }
        let link = if sending.len() == 1 { sending[0].2.clone() } else { DeepLink::Inbox };
        let lines: Vec<String> = sending.into_iter().map(|(l, ..)| l).collect();
        let title = if lines.len() == 1 {
            "Dibber: something needs you".to_string()
        } else {
            format!("Dibber: {} things need you", lines.len())
        };
        let mut body: Vec<String> = lines.iter().take(3).cloned().collect();
        if lines.len() > 3 {
            body.push(format!("…and {} more in the Inbox", lines.len() - 3));
        }
        send(&title, &body.join("\n"), &link);
        self.last = Some(Instant::now());
    }
}

/// Show one notification, in the background; failures are ignored (a missing
/// notifier must never get in the way of work). Clicking it opens `link`
/// where the OS lets us (Windows, Linux with a recent `notify-send`).
pub fn send(title: &str, body: &str, link: &DeepLink) {
    let (title, body, url) = (title.to_string(), body.to_string(), link.format());
    std::thread::spawn(move || os_send(&title, &body, &url));
}

#[cfg(windows)]
fn os_send(title: &str, body: &str, url: &str) {
    let _ = crate::winnotify::show(title, body, url);
}

/// `notify-send -A` (libnotify 0.8+) waits and prints the action's name on a
/// click; older ones reject the flags, so fall back to a plain notification.
#[cfg(not(any(windows, target_os = "macos")))]
fn os_send(title: &str, body: &str, url: &str) {
    let out = dibber_core::proc::command("notify-send")
        .args(["--app-name=Dibber", "--icon=dev.loamlabs.dibber", "--action=default=Open", "--wait", "--", title, body])
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output();
    match out {
        Ok(o) if o.status.success() => {
            if String::from_utf8_lossy(&o.stdout).trim() == "default" {
                let _ =
                    dibber_core::proc::command("xdg-open").arg(url).stdin(Stdio::null()).stdout(Stdio::null()).status();
            }
        }
        _ => {
            let _ = dibber_core::proc::command("notify-send")
                .args(["--app-name=Dibber", "--", title, body])
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status();
        }
    }
}

/// From the `.app` bundle: a real notification whose click opens the link
/// (`macnotify.rs`). Otherwise osascript, which can't carry a click action.
#[cfg(target_os = "macos")]
fn os_send(title: &str, body: &str, url: &str) {
    if crate::macnotify::available() {
        crate::macnotify::show(title, body, url);
        return;
    }
    let _ = os_command(title, body).stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null()).status();
}

#[cfg(target_os = "macos")]
fn os_command(title: &str, body: &str) -> Command {
    let mut cmd = dibber_core::proc::command("osascript");
    cmd.args([
        "-e",
        "on run argv",
        "-e",
        "display notification (item 2 of argv) with title (item 1 of argv)",
        "-e",
        "end run",
        title,
        body,
    ]);
    cmd
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn batches_and_skips_while_you_look() {
        let mut n = Notifier::default();
        n.push("a".into(), false, DeepLink::Inbox);
        n.push("a".into(), false, DeepLink::Inbox);
        assert_eq!(n.pending.len(), 1, "duplicates collapse");
        n.flush(true, false);
        assert!(n.pending.is_empty() && n.last.is_none(), "dropped while the window is in front");

        // Pretend one was just sent: new news waits for the gap.
        n.last = Some(Instant::now());
        n.push("b".into(), false, DeepLink::Inbox);
        n.flush(false, false);
        assert_eq!(n.pending, vec![("b".to_string(), false, DeepLink::Inbox)]);
    }

    #[test]
    fn quiet_hours_hold_all_but_urgent_news() {
        let mut n = Notifier::default();
        n.push("routine".into(), false, DeepLink::Inbox);
        n.flush(false, true);
        assert_eq!(n.pending.len(), 1, "kept for the morning");
        assert!(n.last.is_none(), "nothing sent");
    }

    #[test]
    fn office_hours_hold_routine_news_until_a_slot() {
        let at = |s: &str| chrono::NaiveDateTime::parse_from_str(s, "%Y-%m-%d %H:%M").unwrap();
        let cfg = dibber_core::config::NotifyConfig { office_hours: vec!["09:30".into()], ..Default::default() };
        let mut n = Notifier::default();
        assert!(!n.office_hold(&dibber_core::config::NotifyConfig::default(), at("2026-12-09 08:00")), "off");
        assert!(n.office_hold(&cfg, at("2026-12-09 08:00")));
        n.push("routine".into(), false, DeepLink::Inbox);
        n.flush(false, true);
        assert_eq!(n.pending.len(), 1, "held until 09:30");
        assert!(!n.office_hold(&cfg, at("2026-12-09 09:31")), "the slot opens");
        // The gap delays the batch; the slot stays open until it goes out.
        n.last = Some(Instant::now());
        n.flush(false, false);
        assert!(!n.office_hold(&cfg, at("2026-12-09 09:32")));
        n.last = None;
        n.flush(false, false);
        assert!(n.pending.is_empty() && n.last.is_some(), "sent as one batch");
        assert!(n.office_hold(&cfg, at("2026-12-09 09:33")), "closed again until tomorrow");
    }
}
