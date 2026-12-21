//! Before/after screenshots of what a ticket changed.
//!
//! The coder names the pages that show its change (`submit_for_review`'s
//! `screenshots`). Dibber then captures each one twice, with no model involved:
//! **after** on the ticket's worktree, **before** on a plain export of the
//! base branch, each with its own dev server (`[preview]`). The PNGs go to
//! `.dibber/shots/<ticket>/r<round>/` (local, git-ignored); the ticket's
//! Screenshots section, the reviewer, the UI and the PR all read from there.
//!
//! Runs when the coder submits, after the checks pass. A page that fails on
//! the after side sends the submission back once, so the coder fixes the page
//! or the steps; after that, failures stay as notes on the shot. A fix round
//! that names no pages re-takes the ones named last time, so the product
//! manager never sees screenshots from before the fix.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::AtomicBool;

use serde::{Deserialize, Serialize};

use crate::browser::{Capture, PageReport, Preview, Session, Step};
use crate::config::{DIBBER_DIR, Preview as PreviewConfig};
use crate::tools::browser::slug;

/// A page the coder wants shown, as given to `submit_for_review`.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct ShotRequest {
    pub name: String,
    /// Same as `check_page`'s target: an app path, a project file or a URL.
    pub target: String,
    #[serde(default)]
    pub steps: Vec<Step>,
    /// What to look at, for the product manager.
    #[serde(default)]
    pub caption: String,
}

/// A captured pair. Paths are relative to the repo, with `/` separators.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Default)]
pub struct Shot {
    pub name: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub caption: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub before: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub after: Option<String>,
    /// Anything worth knowing: "new page", capture errors.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub note: String,
}

/// Everything the capture needs, as owned data for the worker thread.
#[derive(Clone)]
pub struct Plan {
    pub requests: Vec<ShotRequest>,
    pub repo: PathBuf,
    pub ticket: String,
    pub round: u32,
    /// The ticket's worktree.
    pub after_root: PathBuf,
    /// What the ticket branched from (e.g. `main` or `origin/main`).
    pub base_ref: String,
    /// Scratch folder for the base export (removed afterwards).
    pub before_root: PathBuf,
    pub preview: PreviewConfig,
    pub shell: Vec<String>,
    /// What the ticket's services expose (both sides use the ticket's services).
    pub env: Vec<(String, String)>,
    /// Dibber's environment minus secrets (`ToolCtx::base_env`).
    pub base_env: Arc<Vec<(String, String)>>,
    /// The project's slug, for naming the base export's container.
    pub project: String,
    /// The ticket's dev container, when it runs in one: the after side runs
    /// there, the before side in a container beside it (same services).
    pub toolchain: Option<Arc<crate::toolchain::Toolchain>>,
}

impl Shot {
    /// The after side couldn't be shown as intended: an HTTP error, a step
    /// that failed, or no capture at all. Such a shot proves nothing.
    pub fn after_failed(&self) -> bool {
        self.after.is_none() || self.note.split("; ").any(|n| n.starts_with("after:"))
    }
}

/// The pages named for a ticket last time it was captured, if any.
pub fn last_requests(repo: &Path, ticket: &str) -> Vec<ShotRequest> {
    std::fs::read_to_string(requests_file(repo, ticket))
        .ok()
        .and_then(|s| serde_json::from_str(&s).ok())
        .unwrap_or_default()
}

/// Keep the pages named, for a later round that names none.
fn remember(repo: &Path, ticket: &str, requests: &[ShotRequest]) {
    if let Ok(json) = serde_json::to_string_pretty(requests) {
        let _ = std::fs::write(requests_file(repo, ticket), json);
    }
}

fn requests_file(repo: &Path, ticket: &str) -> PathBuf {
    repo.join(DIBBER_DIR).join("shots").join(ticket).join("requests.json")
}

/// `.dibber/shots/<ticket>/r<round>`, relative to the repo.
pub fn round_dir(ticket: &str, round: u32) -> String {
    format!("{DIBBER_DIR}/shots/{ticket}/r{round}")
}

/// Capture every requested shot before and after. Never fails: problems
/// end up in each shot's `note`.
pub fn capture(plan: &Plan, cancel: &AtomicBool) -> Vec<Shot> {
    let rel_dir = round_dir(&plan.ticket, plan.round);
    let out_dir = plan.repo.join(&rel_dir);
    let _ = std::fs::remove_dir_all(&out_dir);
    let mut shots: Vec<Shot> = plan
        .requests
        .iter()
        .map(|r| Shot { name: slug(&r.name), caption: r.caption.clone(), ..Default::default() })
        .collect();
    if let Err(e) = std::fs::create_dir_all(&out_dir) {
        for s in &mut shots {
            s.note = format!("couldn't create {rel_dir}: {e}");
        }
        return shots;
    }
    remember(&plan.repo, &plan.ticket, &plan.requests);

    // After: the ticket's worktree.
    let after = capture_side(plan, &plan.after_root, plan.toolchain.as_ref(), cancel);
    // Before: the base branch, exported to a scratch folder.
    let before = match crate::git::export_tree(&plan.repo, &plan.base_ref, &plan.before_root) {
        Ok(()) => before_side(plan, cancel),
        Err(e) => Err(format!("couldn't check out {}: {e:#}", plan.base_ref)),
    };
    let _ = std::fs::remove_dir_all(&plan.before_root);

    for (i, shot) in shots.iter_mut().enumerate() {
        let mut notes = vec![];
        let file = |which: &str| {
            format!("{}.{which}.png", if shot.name.is_empty() { format!("shot-{i}") } else { shot.name.clone() })
        };
        match after.as_ref().map(|r| &r[i]) {
            Ok(Ok(report)) => {
                if let Some(png) = &report.png
                    && std::fs::write(out_dir.join(file("after")), png).is_ok()
                {
                    shot.after = Some(format!("{rel_dir}/{}", file("after")));
                }
                if let Some(problem) = problems(report) {
                    notes.push(format!("after: {problem}"));
                }
            }
            Ok(Err(e)) | Err(e) => notes.push(format!("after: {e}")),
        }
        match before.as_ref().map(|r| &r[i]) {
            Ok(Ok(report)) if report.status == Some(404) => notes.push("new page (not on the base branch)".into()),
            Ok(Ok(report)) => {
                if let Some(png) = &report.png
                    && std::fs::write(out_dir.join(file("before")), png).is_ok()
                {
                    shot.before = Some(format!("{rel_dir}/{}", file("before")));
                }
                if !report.step_errors.is_empty() {
                    notes.push("before: the steps don't apply yet (new behavior)".into());
                }
            }
            Ok(Err(_)) => notes.push("new page (couldn't open it on the base branch)".into()),
            Err(e) => notes.push(format!("before: {e}")),
        }
        shot.note = notes.join("; ");
    }
    shots
}

/// The base export's pages: in a container of the base's own definition,
/// beside the ticket's, when the ticket runs in one; removed afterwards.
fn before_side(plan: &Plan, cancel: &AtomicBool) -> Result<Vec<Result<PageReport, String>>, String> {
    let Some(tc) = &plan.toolchain else { return capture_side(plan, &plan.before_root, None, cancel) };
    let base = crate::toolchain::Plan {
        repo: plan.before_root.clone(),
        project: plan.project.clone(),
        owner: format!("{}-base", plan.ticket),
        worktree: plan.before_root.clone(),
        egress: None, // `beside` takes the ticket's allowlist and mount
        volume: false,
    };
    let beside = tc.beside(&base, cancel).map_err(|e| format!("the base's dev container didn't start: {e:#}"))?;
    let out = capture_side(plan, &plan.before_root, beside.map(Arc::new).as_ref(), cancel);
    crate::toolchain::down(&base.project, &base.owner);
    out
}

/// Open every requested page in one checkout. Err = couldn't start at all.
fn capture_side(
    plan: &Plan,
    root: &Path,
    toolchain: Option<&Arc<crate::toolchain::Toolchain>>,
    cancel: &AtomicBool,
) -> Result<Vec<Result<PageReport, String>>, String> {
    let preview = Preview::start(&plan.preview, root, &plan.shell, &plan.base_env, &plan.env, toolchain, cancel)
        .map_err(|e| format!("{e:#}"))?;
    let session = Session::launch(&plan.preview, preview, root).map_err(|e| format!("{e:#}"))?;
    Ok(plan
        .requests
        .iter()
        .map(|r| session.check(Some(&r.target), &r.steps, Capture::Viewport).map_err(|e| format!("{e:#}")))
        .collect())
}

/// What's wrong on a page, if anything, in a few words.
fn problems(r: &PageReport) -> Option<String> {
    let mut p = vec![];
    if let Some(s) = r.status.filter(|s| *s >= 400) {
        p.push(format!("HTTP {s}"));
    }
    p.extend(r.step_errors.iter().cloned());
    if !r.console.is_empty() {
        p.push(format!("{} console error(s)", r.console.len()));
    }
    if let Some(w) = r.overflow_width {
        p.push(format!("the page is {w}px wide, so users scroll sideways"));
    }
    p.extend(r.layout.iter().take(3).cloned());
    (!p.is_empty()).then(|| p.join(", "))
}

/// The ticket's Screenshots section for one round: readable as plain Markdown.
pub fn section_markdown(round: u32, shots: &[Shot]) -> String {
    let mut out = format!("**Round {round}**\n");
    for s in shots {
        out.push_str(&format!("\n- **{}**", s.name));
        if !s.caption.is_empty() {
            out.push_str(&format!(": {}", s.caption));
        }
        let link = |label: &str, p: &Option<String>| p.as_ref().map(|p| format!(" [{label}]({p})")).unwrap_or_default();
        out.push_str(&link("before", &s.before));
        out.push_str(&link("after", &s.after));
        if !s.note.is_empty() {
            out.push_str(&format!(" _({})_", s.note));
        }
    }
    out
}

/// Read the shots back from a Screenshots section (latest round last).
pub fn parse_section(text: &str) -> Vec<(u32, Vec<Shot>)> {
    let mut rounds: Vec<(u32, Vec<Shot>)> = vec![];
    for line in text.lines() {
        let line = line.trim();
        if let Some(n) = line.strip_prefix("**Round ").and_then(|r| r.strip_suffix("**")) {
            rounds.push((n.trim().parse().unwrap_or(0), vec![]));
            continue;
        }
        let Some(rest) = line.strip_prefix("- **") else { continue };
        let Some((name, rest)) = rest.split_once("**") else { continue };
        let Some((_, shots)) = rounds.last_mut() else { continue };
        let link = |label: &str| {
            let key = format!("[{label}](");
            rest.find(&key).and_then(|i| rest[i + key.len()..].split_once(')').map(|(p, _)| p.to_string()))
        };
        let (rest, note) = match rest.strip_suffix(")_").and_then(|r| r.rsplit_once(" _(")) {
            Some((rest, note)) => (rest, note.to_string()),
            None => (rest, String::new()),
        };
        let caption_end = rest.find(" [before](").or_else(|| rest.find(" [after](")).unwrap_or(rest.len());
        let caption = rest[..caption_end].trim_start_matches(':').trim().to_string();
        shots.push(Shot { name: name.to_string(), caption, before: link("before"), after: link("after"), note });
    }
    rounds
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn layout_problems_are_noted_on_the_shot() {
        let ok = PageReport { status: Some(200), ..Default::default() };
        assert_eq!(problems(&ok), None);
        let r = PageReport {
            layout: vec!["section#play cuts off its content: 848px of content in 350px".into()],
            ..Default::default()
        };
        assert_eq!(problems(&r).unwrap(), "section#play cuts off its content: 848px of content in 350px");
    }

    #[test]
    fn a_shot_that_failed_on_the_branch_proves_nothing() {
        let shot = |after: Option<&str>, note: &str| Shot {
            name: "checkout".into(),
            after: after.map(String::from),
            note: note.into(),
            ..Default::default()
        };
        let png = Some("x.after.png");
        assert!(!shot(png, "").after_failed());
        assert!(!shot(png, "new page (not on the base branch)").after_failed());
        assert!(shot(png, "after: HTTP 500").after_failed());
        assert!(shot(png, "new page (not on the base branch); after: step 1: no element found").after_failed());
        assert!(shot(None, "after: the app didn't start").after_failed());
        // Survives the trip through the ticket's Markdown, which is what the UI reads.
        let back =
            parse_section(&section_markdown(1, &[shot(png, "after: HTTP 500; before: the steps don't apply yet")]));
        assert!(back[0].1[0].after_failed());
    }

    #[test]
    fn a_later_round_can_retake_the_pages_named_before() {
        let repo = std::env::temp_dir().join(format!("dibber-shots-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&repo);
        std::fs::create_dir_all(repo.join(DIBBER_DIR).join("shots").join("T-006")).unwrap();
        assert!(last_requests(&repo, "T-006").is_empty());
        let named = vec![ShotRequest {
            name: "checkout".into(),
            target: "/checkout".into(),
            steps: vec![],
            caption: "The register form".into(),
        }];
        remember(&repo, "T-006", &named);
        assert_eq!(last_requests(&repo, "T-006"), named);
        let _ = std::fs::remove_dir_all(&repo);
    }

    #[test]
    fn section_round_trips() {
        let shots = vec![
            Shot {
                name: "home".into(),
                caption: "New greeting on the home page".into(),
                before: Some(".dibber/shots/T-001/r1/home.before.png".into()),
                after: Some(".dibber/shots/T-001/r1/home.after.png".into()),
                note: String::new(),
            },
            Shot {
                name: "settings".into(),
                caption: String::new(),
                before: None,
                after: Some(".dibber/shots/T-001/r1/settings.after.png".into()),
                note: "new page (not on the base branch)".into(),
            },
        ];
        let md = section_markdown(1, &shots);
        assert!(md.contains("[after](.dibber/shots/T-001/r1/home.after.png)"));
        let back = parse_section(&format!("{md}\n\n{}", section_markdown(2, &shots[..1])));
        assert_eq!(back.len(), 2);
        assert_eq!(back[0], (1, shots.clone()));
        assert_eq!(back[1].0, 2);
    }
}
