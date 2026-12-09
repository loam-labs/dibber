//! Small free functions shared by the orchestrator's parts (PR body, durations, messages).

use super::*;

/// Orphan branch holding PR screenshots (never merged, safe to delete).
pub(super) const ASSETS_BRANCH: &str = "dibber/assets";

/// Where a screenshot lives on the assets branch: `<ticket>/r<round>/<file>`.
pub(super) fn asset_path(ticket: &str, round: u32, local: &str) -> String {
    format!("{ticket}/r{round}/{}", local.rsplit('/').next().unwrap_or(local))
}

/// The newest round of screenshots on a ticket, if it has any.
pub(super) fn latest_shots(t: &Ticket) -> Option<(u32, Vec<shots::Shot>)> {
    shots::parse_section(t.section(sections::SCREENSHOTS)?).pop().filter(|(_, s)| !s.is_empty())
}

/// The latest screenshots as text + PNGs for the reviewer (at most 4 images).
pub(super) fn screenshots_for_review(t: &Ticket, repo: &Path) -> Option<(String, Vec<agent::NamedImage>)> {
    let (round, shots) = latest_shots(t)?;
    let mut images = vec![];
    for s in &shots {
        for (which, path) in [("before", &s.before), ("after", &s.after)] {
            if let Some(png) = path.as_ref().and_then(|p| std::fs::read(repo.join(p)).ok())
                && images.len() < 4
            {
                images.push((format!("{} ({which})", s.name), png));
            }
        }
    }
    let text = format!(
        "{}\n\nThe pairs are shown to you as images if your model can read them. \
         Use `check_page` to look at anything else.",
        shots::section_markdown(round, &shots)
    );
    Some((text, images))
}

/// The PR description: what the ticket promised, what the agents said, and
/// before/after screenshots (`assets` = base URL they were uploaded under).
pub(super) fn pr_body(t: &Ticket, assets: Option<&str>) -> String {
    let mut body = String::new();
    for name in [sections::USER_STORY, sections::ACCEPTANCE, sections::SUMMARY] {
        if let Some(text) = t.section(name).filter(|s| !s.trim().is_empty()) {
            body.push_str(&format!("## {name}\n\n{}\n\n", text.trim()));
        }
    }
    if let Some((round, shots)) = latest_shots(t) {
        body.push_str("## Screenshots\n\n");
        match assets {
            Some(base) => {
                body.push_str("| | Before | After |\n|---|---|---|\n");
                for s in &shots {
                    let img = |p: &Option<String>, alt: &str| match p {
                        Some(p) => {
                            format!("<img src=\"{base}/{}\" alt=\"{alt}\" width=\"400\">", asset_path(t.id(), round, p))
                        }
                        None => "_none_".to_string(),
                    };
                    let mut what = format!("**{}**", s.name);
                    if !s.caption.is_empty() {
                        what.push_str(&format!("<br>{}", s.caption.replace('|', "/")));
                    }
                    if !s.note.is_empty() {
                        what.push_str(&format!("<br><sub>{}</sub>", s.note.replace('|', "/")));
                    }
                    body.push_str(&format!("| {what} | {} | {} |\n", img(&s.before, "before"), img(&s.after, "after")));
                }
                body.push('\n');
            }
            None => body.push_str(&format!("_Before/after screenshots are in Dibber, on {}._\n\n", t.id())),
        }
    }
    body.push_str(&format!("_Opened by Dibber for {}._", t.id()));
    crate::tools::truncate(&body, 20_000)
}

/// "20 minutes", "45 seconds".
pub(super) fn human_duration(d: Duration) -> String {
    match d.as_secs() {
        s if s >= 120 => format!("{} minutes", s / 60),
        1 => "1 second".into(),
        s => format!("{s} seconds"),
    }
}

pub(super) fn first_line(s: &str) -> &str {
    s.lines().next().unwrap_or("")
}

/// A new task's priority: what the refiner scored, the rest from its request.
pub(super) fn task_priority(d: &TicketDraft, parent: Option<&Priority>) -> Option<Priority> {
    if d.value.is_none() && d.risk.is_none() && d.confidence.is_none() && d.class.is_none() {
        return parent.map(|p| Priority { rank_override: None, ..p.clone() });
    }
    let base = parent.cloned().unwrap_or(priority::DEFAULT);
    Some(Priority {
        value: d.value.unwrap_or(base.value).clamp(1, 5),
        risk: d.risk.unwrap_or(base.risk).min(5),
        confidence: d.confidence.unwrap_or(base.confidence).clamp(0.0, 1.0),
        rank_override: None,
        class: d.class.or(base.class),
    })
}

/// What the banner says, and what to do about it.
pub(super) fn model_down_message(
    kind: ModelErrorKind,
    server: Option<&ModelServer>,
    error: &str,
    installed: Option<&[String]>,
) -> String {
    let url = server.map_or("the model server", |s| s.base_url.as_str());
    match kind {
        ModelErrorKind::Auth => {
            let env = server.map_or("", |s| s.api_key_env.as_str());
            if env.is_empty() {
                format!(
                    "The model server at {url} refused the request (no key set). Set `api_key_env` for its provider in config."
                )
            } else {
                format!("The model server at {url} refused the API key. Check the env var {env} named in config.")
            }
        }
        ModelErrorKind::NotConfigured => crate::config::NOT_CONFIGURED.to_string(),
        ModelErrorKind::UnknownModel => {
            let id = server.map_or("that model", |s| s.model.as_str());
            match installed {
                Some(list) if !list.is_empty() => {
                    format!("{url} has no model '{id}'. Installed: {} (or pick another in Settings).", list.join(", "))
                }
                _ => format!("{url} has no model '{id}'. Pick another in Settings."),
            }
        }
        _ => {
            let short: String = error.lines().next().unwrap_or("").chars().take(150).collect();
            format!(
                "Can't reach the model server at {url} ({short}). Agents are waiting; Dibber rechecks every minute."
            )
        }
    }
}

/// Is the server usable again, given what listing its models said? Auth is
/// fixed once the list call works; a missing model once it appears in it.
pub(super) fn model_probe_result(kind: ModelErrorKind, model: &str, listed: Result<Vec<String>>) -> Result<(), String> {
    let ids = listed.map_err(|e| format!("{e:#}"))?;
    if kind == ModelErrorKind::UnknownModel && !ids.iter().any(|i| i == model) {
        return Err(format!("'{model}' is not among its models yet"));
    }
    Ok(())
}

pub(super) fn outcome_name(o: &Outcome) -> String {
    serde_json::to_value(o).ok().and_then(|v| v["type"].as_str().map(str::to_string)).unwrap_or_default()
}
