//! Request-level acceptance: "did my request work?"
//!
//! When the last ticket of a request is done, a demo run (`Role::Demo`) walks
//! the request's GIVEN/WHEN/THEN scenarios on the merged base, like a sprint
//! review, and answers each one with evidence. The answers become the
//! request's `Demo` section: one screen with a line per scenario, screenshots
//! and the commit it ran on. You accept, or reply and a follow-up request is
//! filed. This file holds the pure parts: reading the scenarios, matching the
//! demo's answers to them, and writing the card.

use anyhow::{Result, bail};

use crate::ticket::{DemoSummary, Ticket, sections};
use crate::workflow::DemoScenario;

/// The scenarios of a request's Acceptance section, by name. A scenario is a
/// block starting with a `Scenario: <name>` line; a spec written as bare
/// `GIVEN ... WHEN ... THEN ...` lines (one per line) gets one per line.
pub fn scenarios(acceptance: &str) -> Vec<String> {
    let lines: Vec<String> = acceptance.lines().map(|l| strip_bullet(l).to_string()).collect();
    let named: Vec<String> = lines
        .iter()
        .filter_map(|l| {
            let (head, name) = l.split_once(':')?;
            head.trim().eq_ignore_ascii_case("scenario").then(|| name.trim().to_string())
        })
        .filter(|n| !n.is_empty())
        .collect();
    if !named.is_empty() {
        return named;
    }
    lines.into_iter().filter(|l| l.to_uppercase().starts_with("GIVEN")).collect()
}

/// A line without its list bullet or emphasis marks ("- **Scenario: x**").
fn strip_bullet(line: &str) -> &str {
    line.trim().trim_start_matches(['-', '*', '#', ' ']).trim_end_matches('*').trim_start_matches("**").trim()
}

/// Which scenario (index into `expected`) an answer is about: its number
/// ("2", "#2", "S2" count from 1), or its name, ignoring case and spacing,
/// or a name that contains / is contained in the answer's.
pub fn resolve(expected: &[String], answered: &str) -> Option<usize> {
    let answered = answered.trim();
    let number = answered.trim_start_matches(['#', 'S', 's']).trim_end_matches(['.', ':']);
    if let Ok(n) = number.parse::<usize>() {
        return (1..=expected.len()).contains(&n).then(|| n - 1);
    }
    let norm = |s: &str| s.split_whitespace().collect::<Vec<_>>().join(" ").to_lowercase();
    let a = norm(answered);
    if a.is_empty() {
        return None;
    }
    expected.iter().position(|e| norm(e) == a).or_else(|| {
        expected.iter().position(|e| {
            let e = norm(e);
            a.len() >= 8 && (e.contains(&a) || a.contains(&e))
        })
    })
}

/// The check `submit_demo` makes: every scenario of the request is answered,
/// and nothing else. The error says what to fix.
pub fn check(expected: &[String], answers: &[DemoScenario]) -> Result<()> {
    let mut answered = vec![false; expected.len()];
    let mut unknown = vec![];
    for a in answers {
        match resolve(expected, &a.scenario) {
            Some(i) => answered[i] = true,
            None => unknown.push(a.scenario.trim().to_string()),
        }
    }
    let missing: Vec<String> =
        expected.iter().enumerate().filter(|(i, _)| !answered[*i]).map(|(i, e)| format!("{}. {e}", i + 1)).collect();
    if missing.is_empty() && unknown.is_empty() {
        return Ok(());
    }
    let mut msg = String::from("the demo must answer every scenario of the request, once each.");
    if !missing.is_empty() {
        msg.push_str(&format!("\nNot answered yet:\n{}", missing.join("\n")));
    }
    if !unknown.is_empty() {
        msg.push_str(&format!("\nNot a scenario of this request (use its name or number): {}", unknown.join("; ")));
    }
    bail!("{msg}")
}

/// The Demo section for a finished demo, and its numbers. `commit` is the
/// base commit it ran on; `shot_path` turns a screenshot name into the path
/// of the kept PNG (None if there is no such file).
pub fn card(
    expected: &[String],
    answers: &[DemoScenario],
    summary: &str,
    base: &str,
    commit: &str,
    shot_path: impl Fn(&str) -> Option<String>,
) -> (String, DemoSummary) {
    let mut out = format!("Ran on `{base}` at {commit}.\n\n");
    let mut sum = DemoSummary { total: expected.len(), ..Default::default() };
    let mut lines = vec![];
    for (i, name) in expected.iter().enumerate() {
        let answer = answers.iter().find(|a| resolve(expected, &a.scenario) == Some(i));
        let Some(a) = answer else {
            sum.failed.push(name.clone());
            lines.push(format!("- ✗ **{name}**: not answered"));
            continue;
        };
        if a.passed {
            sum.passed += 1;
        } else {
            sum.failed.push(name.clone());
        }
        let mark = if a.passed { "✓" } else { "✗" };
        let mut line = format!("- {mark} **{name}**: {}", one_line(&a.evidence, 300));
        if let Some(p) = a.screenshot.as_deref().and_then(&shot_path) {
            line.push_str(&format!(" [screenshot]({p})"));
        }
        lines.push(line);
    }
    out.push_str(&format!("**{}.**\n\n{}", sum.line(), lines.join("\n")));
    if !summary.trim().is_empty() {
        out.push_str(&format!("\n\n{}", summary.trim()));
    }
    (out, sum)
}

/// The Demo section of a demo that couldn't run (the numbers say why).
pub fn failed_card(why: &str, base: &str) -> String {
    format!("The demo couldn't run on `{base}`: {}\n\nYou can still accept, reply, or run the demo again.", why.trim())
}

/// Write a finished demo onto the request.
pub fn record(t: &mut Ticket, card: String, summary: DemoSummary) {
    t.append_section(sections::DEMO, &card);
    t.meta.demo = Some(summary);
}

/// The screenshots a Demo section links to: (label, repo-relative path).
pub fn screenshots(section: &str) -> Vec<(String, String)> {
    let mut out = vec![];
    for line in section.lines() {
        let name = line.trim().trim_start_matches("- ").trim_start_matches(['✓', '✗']).trim();
        let name = name.strip_prefix("**").and_then(|n| n.split_once("**")).map_or("screenshot", |(n, _)| n);
        let mut rest = line;
        while let Some(i) = rest.find("[screenshot](") {
            let after = &rest[i + "[screenshot](".len()..];
            let Some((path, tail)) = after.split_once(')') else { break };
            out.push((name.to_string(), path.to_string()));
            rest = tail;
        }
    }
    out
}

/// Evidence on one line, cut to `max` characters.
fn one_line(s: &str, max: usize) -> String {
    let flat = s.split_whitespace().collect::<Vec<_>>().join(" ");
    if flat.chars().count() <= max {
        return flat;
    }
    format!("{}...", flat.chars().take(max).collect::<String>().trim_end())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn answer(scenario: &str, passed: bool) -> DemoScenario {
        DemoScenario { scenario: scenario.into(), passed, evidence: "ran it".into(), screenshot: None }
    }

    #[test]
    fn scenarios_are_named_or_bare_given_lines() {
        let text = "Scenario: Greeting\nGIVEN a page\nWHEN opened\nTHEN it greets\n\n- **Scenario: Empty cart**\n  GIVEN no items\n  THEN a hint";
        assert_eq!(scenarios(text), ["Greeting", "Empty cart"]);
        let bare =
            "- GIVEN a user WHEN they log in THEN they see home\n- GIVEN a bad password WHEN they log in THEN an error";
        assert_eq!(scenarios(bare).len(), 2);
        assert!(scenarios("").is_empty());
    }

    #[test]
    fn answers_match_by_number_or_name() {
        let expected = vec!["Greeting".to_string(), "Empty cart shows a hint".to_string()];
        assert_eq!(resolve(&expected, "2"), Some(1));
        assert_eq!(resolve(&expected, "#1"), Some(0));
        assert_eq!(resolve(&expected, "  greeting "), Some(0));
        assert_eq!(resolve(&expected, "Empty cart shows a hint when no items"), Some(1));
        assert_eq!(resolve(&expected, "3"), None);
        assert_eq!(resolve(&expected, "Something else"), None);

        let err = check(&expected, &[answer("1", true)]).unwrap_err().to_string();
        assert!(err.contains("2. Empty cart shows a hint"), "{err}");
        let err =
            check(&expected, &[answer("Greeting", true), answer("2", true), answer("Nope nope", true)]).unwrap_err();
        assert!(err.to_string().contains("Nope nope"), "{err}");
        assert!(check(&expected, &[answer("Greeting", true), answer("2", false)]).is_ok());
    }

    #[test]
    fn the_card_has_a_line_per_scenario_and_counts_them() {
        let expected = vec!["Greeting".to_string(), "Empty cart".to_string()];
        let mut a = answer("1", true);
        a.screenshot = Some("home".into());
        let (card, sum) = card(&expected, &[a, answer("Empty cart", false)], "Mostly works.", "main", "abc1234", |n| {
            Some(format!(".dibber/shots/R-001/demo/{n}.png"))
        });
        assert!(card.contains("Ran on `main` at abc1234."), "{card}");
        assert!(card.contains("- ✓ **Greeting**: ran it [screenshot](.dibber/shots/R-001/demo/home.png)"), "{card}");
        assert!(card.contains("- ✗ **Empty cart**: ran it") && card.contains("Mostly works."), "{card}");
        assert_eq!((sum.passed, sum.total, sum.failed.clone()), (1, 2, vec!["Empty cart".to_string()]));
        assert!(!sum.all_passed());
        assert_eq!(screenshots(&card), vec![("Greeting".to_string(), ".dibber/shots/R-001/demo/home.png".to_string())]);
    }
}
