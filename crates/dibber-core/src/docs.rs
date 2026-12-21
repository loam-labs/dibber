//! The docs gardener's data: what changed in the code since its last run,
//! which docs could be stale because of it, and which of your decisions
//! aren't written down yet.
//!
//! Deterministic and cheap: `git log` on the base branch, the `[docs] paths`
//! in project.toml, and `.dibber/decisions.jsonl`. The gardener reads this,
//! checks the docs against the code, and proposes `chore` tickets (update the
//! README, add an ADR...). Chores go through coder and reviewer like any work
//! and skip merge review.

use std::path::Path;

use chrono::{DateTime, Utc};

use crate::config::ProjectConfig;
use crate::decisions::{self, Decision};
use crate::git;
use crate::tools::truncate;

const MAX_REPORT: usize = 24_000;
/// Commits listed on the first run, when there's no "since".
const FIRST_RUN_COMMITS: &str = "30";
/// Where ADRs go unless the project already has a decisions folder.
pub const ADR_DIR: &str = "docs/adr";
const ADR_DIRS: &[&str] = &["docs/adr", "docs/decisions", "doc/adr", "adr"];

/// The report attached to a docs gardener run.
pub fn report(repo: &Path, project: &ProjectConfig, since: Option<DateTime<Utc>>) -> String {
    let period = match since {
        Some(s) => format!("Period: since the last docs run, {}.", s.format("%Y-%m-%d %H:%M UTC")),
        None => format!("Period: the last {FIRST_RUN_COMMITS} commits (this is the first docs run)."),
    };
    let parts = [
        period,
        docs_section(repo, &project.docs.paths),
        commits_section(repo, &project.base_branch, since),
        decisions_section(repo, &decisions::load(repo, since)),
    ];
    truncate(&parts.join("\n\n"), MAX_REPORT)
}

/// The configured docs and whether each exists.
fn docs_section(repo: &Path, paths: &[String]) -> String {
    let mut out = vec!["## Docs ([docs] paths in .dibber/project.toml)".to_string(), String::new()];
    if paths.is_empty() {
        out.push("None configured.".into());
    }
    for p in paths {
        let full = repo.join(p.trim_end_matches('/'));
        let line = if full.is_dir() {
            let mut files: Vec<String> = ignore::WalkBuilder::new(&full)
                .build()
                .flatten()
                .filter(|e| e.file_type().is_some_and(|t| t.is_file()))
                .filter_map(|e| e.path().strip_prefix(repo).ok().map(|r| r.to_string_lossy().replace('\\', "/")))
                .collect();
            files.sort();
            let more = files.len().saturating_sub(40);
            files.truncate(40);
            let more = if more > 0 { format!(" …and {more} more") } else { String::new() };
            format!("- `{p}`: {}{more}", files.join(", "))
        } else if full.is_file() {
            format!("- `{p}`")
        } else {
            format!("- `{p}`: missing")
        };
        out.push(line);
    }
    out.join("\n")
}

/// Commits on the base branch since `since` (Dibber's own `.dibber/`
/// bookkeeping left out), with the files each touched.
fn commits_section(repo: &Path, base: &str, since: Option<DateTime<Utc>>) -> String {
    let since_arg = since.map(|s| format!("--since={}", s.to_rfc3339()));
    let mut args = vec!["log", base, "--no-merges", "--date=short", "--format=%n%h %ad %s", "--name-status"];
    match &since_arg {
        Some(a) => args.push(a),
        None => args.extend(["-n", FIRST_RUN_COMMITS]),
    }
    args.extend(["--", ".", ":(exclude).dibber"]);
    let log = git::git(repo, &args).unwrap_or_default();
    let log = log.trim();
    if log.is_empty() {
        return "## Code merged\n\nNo code changes in this period.".into();
    }
    format!("## Code merged (newest first; A added, M modified, D deleted, R renamed)\n\n```\n{log}\n```")
}

/// Your decisions in this period, and where their ADRs would go.
fn decisions_section(repo: &Path, list: &[Decision]) -> String {
    let mut out = vec!["## Decisions made by the product manager".to_string(), String::new()];
    if list.is_empty() {
        out.push("None in this period.".into());
        return out.join("\n");
    }
    let dir = ADR_DIRS.iter().find(|d| repo.join(d).is_dir()).copied();
    let next = dir.map_or(1, |d| next_adr_number(&repo.join(d)));
    out.push(match dir {
        Some(d) => format!("ADRs live in `{d}/`; the next number is {next:04}."),
        None => format!("There are no ADRs yet; start `{ADR_DIR}/` (MADR format) at 0001."),
    });
    for d in list {
        out.push(String::new());
        out.push(format!("### {} {} ({:?}, {})", d.ticket, d.title, d.kind, d.at.format("%Y-%m-%d")));
        out.push(format!("Asked: {}", d.question));
        if !d.options.is_empty() {
            out.push(format!("Options: {}", d.options.join(" | ")));
        }
        out.push(format!("Decided: {}", d.answer));
    }
    out.join("\n")
}

/// One more than the highest `NNNN-` prefix in an ADR folder.
fn next_adr_number(dir: &Path) -> u32 {
    std::fs::read_dir(dir)
        .map(|it| {
            it.flatten()
                .filter_map(|f| {
                    let name = f.file_name().to_string_lossy().to_string();
                    name.split(['-', '_']).next()?.parse::<u32>().ok()
                })
                .max()
                .unwrap_or(0)
        })
        .unwrap_or(0)
        + 1
}

/// The heading of the README section that tells the product manager how to
/// try the app: dev logins and where to start. Dibber shows it beside the
/// running app, so nobody has to dig through the code for a password.
pub const TRY_IT: &str = "Try it";
/// Longer than this is not a quick note: cut, with a pointer to the README.
const MAX_TRY_IT: usize = 1_500;

/// The README's `## Try it` section in `root`, as Markdown without its
/// heading. None when there is no README or no such section.
pub fn try_it(root: &Path) -> Option<String> {
    let readme =
        ["README.md", "Readme.md", "readme.md"].iter().find_map(|n| std::fs::read_to_string(root.join(n)).ok())?;
    try_it_in(&readme)
}

fn try_it_in(readme: &str) -> Option<String> {
    let mut lines: Vec<&str> = vec![];
    let mut inside = false;
    let mut fenced = false;
    for line in readme.lines() {
        fenced ^= line.trim_start().starts_with("```");
        if !fenced && let Some(level) = heading_level(line) {
            if inside && level <= 2 {
                break;
            }
            let title = line.trim_start_matches('#').trim();
            if level == 2 && title.to_lowercase().starts_with(&TRY_IT.to_lowercase()) {
                inside = true;
                continue;
            }
        }
        if inside {
            lines.push(line);
        }
    }
    let text = lines.join("\n").trim().to_string();
    if text.is_empty() {
        return None;
    }
    if text.len() <= MAX_TRY_IT {
        return Some(text);
    }
    let cut = text.char_indices().map(|(i, _)| i).take_while(|&i| i <= MAX_TRY_IT).last().unwrap_or(0);
    let cut = text[..cut].rfind('\n').unwrap_or(cut);
    Some(format!("{}\n…the rest is in the README.", text[..cut].trim_end()))
}

/// `## Title` is 2. Not a heading: None.
fn heading_level(line: &str) -> Option<usize> {
    let hashes = line.chars().take_while(|&c| c == '#').count();
    (hashes > 0 && line[hashes..].starts_with(' ')).then_some(hashes)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_readme_try_it_section_is_what_the_run_button_shows() {
        let readme = "# Roastery\n\nIntro.\n\n## Try it\n\n- Staff: sign in at `/admin/login` with password `brew-roaster-2026`.\n- Shopper: `ada@example.com` / `coffee-lover`.\n\n### In production\n\nNone of these exist.\n\n```sh\n## not a heading\n```\n\n## Layout\n\nFiles.\n";
        let got = try_it_in(readme).unwrap();
        assert!(got.starts_with("- Staff: sign in at `/admin/login` with password `brew-roaster-2026`."), "{got}");
        assert!(
            got.contains("### In production") && got.contains("## not a heading"),
            "subheadings and code stay: {got}"
        );
        assert!(!got.contains("Layout") && !got.contains("Intro"), "{got}");
        assert_eq!(try_it_in("# App\n\n## Setup\n\nnpm i\n"), None);
        assert_eq!(try_it_in("## Try it\n\n## Next\n"), None, "an empty section is none");
        let long = format!("## Try it out\n\n{}", "- a line of notes\n".repeat(200));
        let cut = try_it_in(&long).unwrap();
        assert!(cut.len() < 1_600 && cut.ends_with("…the rest is in the README."), "{cut}");
    }
    use crate::decisions::DecisionKind;

    #[test]
    fn lists_docs_and_decisions_with_the_next_adr_number() {
        let repo = std::env::temp_dir().join(format!("dibber-docs-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&repo);
        std::fs::create_dir_all(repo.join("docs/adr")).unwrap();
        std::fs::write(repo.join("README.md"), "# x").unwrap();
        std::fs::write(repo.join("docs/adr/0003-use-sqlite.md"), "x").unwrap();
        let docs = docs_section(&repo, &["README.md".into(), "docs/".into(), "ARCHITECTURE.md".into()]);
        assert!(docs.contains("- `README.md`\n"), "{docs}");
        assert!(docs.contains("- `docs/`: docs/adr/0003-use-sqlite.md"), "{docs}");
        assert!(docs.contains("- `ARCHITECTURE.md`: missing"), "{docs}");

        let d = Decision {
            ticket: "T-004".into(),
            title: "Save drafts".into(),
            kind: DecisionKind::Escalation,
            at: Utc::now(),
            question: "Keep the old format?".into(),
            answer: "Migrate".into(),
            options: vec!["Keep".into(), "Migrate".into()],
        };
        let s = decisions_section(&repo, &[d]);
        assert!(s.contains("ADRs live in `docs/adr/`; the next number is 0004."), "{s}");
        assert!(s.contains("Options: Keep | Migrate") && s.contains("Decided: Migrate"), "{s}");
        let _ = std::fs::remove_dir_all(&repo);
    }
}
