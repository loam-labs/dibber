//! The product: what you are building and why, in `.dibber/product.md`.
//!
//! Plain Markdown the product manager owns. Agents read it so the work they
//! propose and refine serves the product instead of the tool's own notes:
//!
//! ```text
//! ## Vision        one paragraph: what this is and who it is for
//! ## Users         who uses it
//! ## Goals         - G1: Players can ... (why it matters)
//! ## Non-goals     what it will not do
//! ## Constitution  rules the product must always respect
//! ```
//!
//! - **Goals** are the list items under `## Goals` that start with an id,
//!   `G1:`, `G2:`... Anything else there (and every other section) is plain
//!   text for the prompts. List goals in priority order: a lower number ranks
//!   higher (`priority.rs` gives linked tickets a small boost).
//! - **Tolerant.** A missing file, missing sections or junk lines are fine; only
//!   `Gn:` items under `## Goals` count as goals.
//! - **Links.** Requests, proposals and tasks carry `goal: G2` in their
//!   frontmatter. The dreamer must cite an existing goal when the file has any
//!   (`tools/finish.rs`).
//! - Dibber never overwrites the file once it exists (`write_new`).

use std::path::{Path, PathBuf};

use anyhow::{Context, Result};

use crate::config::DIBBER_DIR;

/// The file's name inside `.dibber/`.
pub const FILE: &str = "product.md";

/// How much of the file goes into a prompt; the rest is cut at a line.
pub const MAX_PROMPT_CHARS: usize = 6_000;

/// One goal in the product file.
#[derive(Clone, PartialEq, Eq, Debug)]
pub struct Goal {
    /// `G1`, upper-cased.
    pub id: String,
    pub text: String,
}

/// The contents of `.dibber/product.md`: vision, users, goals, non-goals and constitution.
#[derive(Clone, PartialEq, Eq, Debug)]
pub struct Product {
    /// The file as written, for prompts.
    pub raw: String,
    /// Goals in the order the file lists them.
    pub goals: Vec<Goal>,
}

impl Product {
    /// The ids of the goals.
    pub fn goal_ids(&self) -> Vec<String> {
        self.goals.iter().map(|g| g.id.clone()).collect()
    }
}

/// Where the product file lives in a repo.
pub fn path(repo: &Path) -> PathBuf {
    repo.join(DIBBER_DIR).join(FILE)
}

/// The product, or None when there is no file (or it is empty).
pub fn load(repo: &Path) -> Option<Product> {
    let text = std::fs::read_to_string(path(repo)).ok()?;
    (!text.trim().is_empty()).then(|| parse(&text))
}

/// Pull the goals out of the text. Never fails.
pub fn parse(text: &str) -> Product {
    let mut goals: Vec<Goal> = vec![];
    let mut in_goals = false;
    for line in text.lines() {
        let line = line.trim();
        if let Some(heading) = line.strip_prefix('#') {
            in_goals = heading.trim_start_matches('#').trim().eq_ignore_ascii_case("goals");
        } else if in_goals
            && let Some(goal) = parse_goal(line)
            && !goals.iter().any(|g| g.id == goal.id)
        {
            goals.push(goal);
        }
    }
    Product { raw: text.to_string(), goals }
}

/// `- G1: text` (or `* G1: text`, `G1: text`) -> the goal.
fn parse_goal(line: &str) -> Option<Goal> {
    let rest = line.trim_start_matches(['-', '*', '+']).trim_start();
    let (id, text) = rest.split_once(':')?;
    let digits = id.trim().strip_prefix(['G', 'g'])?;
    if digits.is_empty() || !digits.chars().all(|c| c.is_ascii_digit()) {
        return None;
    }
    Some(Goal { id: format!("G{digits}"), text: text.trim().to_string() })
}

/// A goal id as written by an agent or a person: `g2 ` -> `G2`.
pub fn normalize_id(id: &str) -> String {
    id.trim().to_ascii_uppercase()
}

/// The prompt section for the product, or None without a file. Cut at a line
/// when it is longer than `max_chars`.
pub fn context(repo: &Path, max_chars: usize) -> Option<String> {
    let product = load(repo)?;
    let mut text = product.raw.trim().to_string();
    if text.len() > max_chars {
        let mut cut = max_chars;
        while !text.is_char_boundary(cut) {
            cut -= 1;
        }
        let at = text[..cut].rfind('\n').unwrap_or(cut);
        text.truncate(at);
        text.push_str(&format!("\n\n(cut here: read the rest of `{DIBBER_DIR}/{FILE}` with read_file)"));
    }
    let how = if product.goals.is_empty() {
        String::new()
    } else {
        "\n\nGoals are listed in priority order. Tie work to a goal by its id (`goal_id`).".to_string()
    };
    Some(format!("# Product (`{DIBBER_DIR}/{FILE}`)\n\n{text}{how}"))
}

/// The starting file for a new project.
pub const TEMPLATE: &str = "# Product

<!-- Plain Markdown you own. Agents read it before they refine or propose work. Keep it short. -->

## Vision

<!-- One paragraph: what this is, who it is for, why it should exist. -->

## Users

<!-- Who uses it, and what they are trying to get done. -->

## Goals

<!-- One per line, as `- G1: what users can do (why it matters)`. List them in priority order: -->
<!-- G1 ranks highest, and work linked to a goal ranks above equal work that isn't. -->

## Non-goals

<!-- What this will not do, so nobody proposes it. -->

## Constitution

<!-- Rules the product must always respect, e.g. accessibility, privacy, no tracking, works offline. -->
";

/// Write `text` as the product file unless one exists. Returns whether it wrote.
pub fn write_new(repo: &Path, text: &str) -> Result<bool> {
    let p = path(repo);
    if p.exists() {
        return Ok(false);
    }
    std::fs::create_dir_all(p.parent().unwrap_or(repo))?;
    let mut text = text.trim().replace("\r\n", "\n");
    text.push('\n');
    std::fs::write(&p, text).with_context(|| format!("writing {}", p.display()))?;
    Ok(true)
}

/// The file's path, created from the template first if it is missing (the
/// "Product goals" button opens it in your editor).
pub fn ensure(repo: &Path) -> Result<PathBuf> {
    write_new(repo, TEMPLATE)?;
    Ok(path(repo))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn repo(tag: &str) -> PathBuf {
        let repo = std::env::temp_dir().join(format!("dibber-product-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&repo);
        std::fs::create_dir_all(&repo).unwrap();
        repo
    }

    #[test]
    fn goals_are_the_id_items_under_the_goals_heading() {
        let p = parse(
            "# Product\n\n## Vision\nA game.\n- G9: not here, wrong section\n\n## Goals\n\nSome intro.\n\
             - G1: Players can finish a level (core)\n* g2: Scores persist\n- Not a goal\n- GX: nope\n- G1: duplicate\n\
             - G3 no colon\n\n## Non-goals\n- G4: also not a goal\n",
        );
        assert_eq!(p.goal_ids(), ["G1", "G2"]);
        assert_eq!(p.goals[0].text, "Players can finish a level (core)");
        assert_eq!(p.goals[1].text, "Scores persist");
    }

    #[test]
    fn missing_sections_and_junk_are_fine() {
        assert!(parse("").goals.is_empty());
        assert!(parse("just words\n\n### Goals\n").goals.is_empty());
        assert_eq!(parse("### goals\n- G1: x").goal_ids(), ["G1"], "any heading level, any case");
        let repo = repo("load");
        assert!(load(&repo).is_none());
        std::fs::create_dir_all(repo.join(DIBBER_DIR)).unwrap();
        std::fs::write(path(&repo), "  \n").unwrap();
        assert!(load(&repo).is_none(), "blank is no product");
        assert!(context(&repo, 100).is_none());
        let _ = std::fs::remove_dir_all(&repo);
    }

    #[test]
    fn the_template_has_no_goals_and_is_never_overwritten() {
        assert!(parse(TEMPLATE).goals.is_empty());
        let repo = repo("write");
        assert!(write_new(&repo, "## Goals\n- G1: mine").unwrap());
        assert!(!write_new(&repo, "## Goals\n- G1: theirs").unwrap(), "exists: untouched");
        assert_eq!(ensure(&repo).unwrap(), path(&repo));
        assert_eq!(load(&repo).unwrap().goals[0].text, "mine");
        let _ = std::fs::remove_dir_all(&repo);
    }

    #[test]
    fn the_prompt_section_is_cut_at_a_line() {
        let repo = repo("ctx");
        write_new(&repo, &format!("## Goals\n- G1: first\n{}", "- filler line\n".repeat(50))).unwrap();
        let c = context(&repo, 80).unwrap();
        assert!(c.starts_with("# Product (`.dibber/product.md`)") && c.contains("- G1: first"), "{c}");
        assert!(c.contains("(cut here") && c.matches("filler line").count() < 50, "{c}");
        assert!(c.contains("priority order"));
        let _ = std::fs::remove_dir_all(&repo);
    }
}
