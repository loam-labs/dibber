//! Request-level acceptance: "did my request work?"
//!
//! When the last ticket of a request is done, the tester (`Role::Tester`) walks
//! the request's GIVEN/WHEN/THEN scenarios on the merged base and answers each
//! one with evidence. That run is a walkthrough. Its answers become the
//! request's `Walkthrough` section: one screen with a line per scenario,
//! screenshots and the commit it ran on.
//!
//! The tester also lists defects: what looks broken or unfinished. A second look
//! at its screenshots (`first_look`) adds what it missed. They become tickets of
//! the same request and it is walked again, a few times at most. Then you
//! accept, or reply and a follow-up request is filed. This file holds the pure
//! parts, `orchestrator/acceptance.rs` the moves.

use std::path::Path;

use anyhow::{Result, bail};
use serde_json::json;

use crate::assets::plan::AskModel;
use crate::llm::{Msg, ToolSpec};
use crate::ticket::{Ticket, WalkthroughSummary, sections};
use crate::workflow::{Defect, Outcome, ScenarioResult, TicketDraft};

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

/// The check `submit_walkthrough` makes: every scenario of the request is answered,
/// and nothing else. The error says what to fix.
pub fn check(expected: &[String], answers: &[ScenarioResult]) -> Result<()> {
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
    let mut msg = String::from("the walkthrough must answer every scenario of the request, once each.");
    if !missing.is_empty() {
        msg.push_str(&format!("\nNot answered yet:\n{}", missing.join("\n")));
    }
    if !unknown.is_empty() {
        msg.push_str(&format!("\nNot a scenario of this request (use its name or number): {}", unknown.join("; ")));
    }
    bail!("{msg}")
}

/// The Walkthrough section for a finished walkthrough, and its numbers. `commit` is the
/// base commit it ran on; `shot_path` turns a screenshot name into the path
/// of the kept PNG (None if there is no such file).
pub fn card(
    expected: &[String],
    answers: &[ScenarioResult],
    summary: &str,
    defects: &[Defect],
    base: &str,
    commit: &str,
    shot_path: impl Fn(&str) -> Option<String>,
) -> (String, WalkthroughSummary) {
    let mut out = format!("Ran on `{base}` at {commit}.\n\n");
    let mut sum = WalkthroughSummary { total: expected.len(), ..Default::default() };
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
    if !defects.is_empty() {
        out.push_str("\n\n**What looked wrong**\n");
        for d in defects {
            let [place, sees, should] = [&d.place, &d.sees, &d.should].map(|s| one_line(s, 300));
            out.push_str(&format!("\n- {place}: {sees} Expected: {should}"));
        }
    }
    (out, sum)
}

/// Screenshots one look takes.
const MAX_SCREENS: usize = 6;

/// The walkthrough's screenshots in the order it took them: no two the same, and when
/// there are many, a few from start to end.
pub fn screens(folder: &Path) -> Vec<Vec<u8>> {
    let mut files: Vec<_> = std::fs::read_dir(folder)
        .into_iter()
        .flatten()
        .flatten()
        .filter(|e| e.path().extension().is_some_and(|x| x == "png"))
        .filter_map(|e| Some((e.metadata().ok()?.modified().ok()?, e.path())))
        .collect();
    files.sort();
    let mut all: Vec<Vec<u8>> = vec![];
    for shot in files.iter().filter_map(|(_, f)| std::fs::read(f).ok()) {
        if !all.contains(&shot) {
            all.push(shot);
        }
    }
    let (n, last) = (all.len(), all.len().saturating_sub(1));
    let keep = |i: &usize| n <= MAX_SCREENS || (0..MAX_SCREENS).any(|k| k * last / (MAX_SCREENS - 1) == *i);
    all.into_iter().enumerate().filter(|(i, _)| keep(i)).map(|(_, s)| s).collect()
}

/// What looks broken or unfinished on `shots`, besides what is `known`.
pub fn first_look(
    shots: Vec<Vec<u8>>,
    prompt: &str,
    request: &str,
    known: &[Defect],
    ask: &mut AskModel,
) -> Result<Vec<Defect>, Box<Outcome>> {
    let known: String = known.iter().map(|d| format!("- {}: {}\n", d.place, d.sees)).collect();
    let mut text = format!("What was asked for: {request}\n\n{} screenshots, in order.", shots.len());
    if !known.is_empty() {
        text.push_str(&format!("\n\nKnown already:\n{known}"));
    }
    look(shots, prompt, text, ask)
}

/// The walkthrough used the app and named none of these, so the two disagree: a second
/// question sorts what `first_look` saw into what is surely wrong, which becomes
/// work, and what is for you to judge. A plant that was meant to look thirsty was
/// once repainted because nobody asked. `pictures` says what each file shows.
pub fn settle(
    shots: Vec<Vec<u8>>,
    prompt: &str,
    seen: Vec<Defect>,
    pictures: &str,
    ask: &mut AskModel,
) -> Result<(Vec<Defect>, Vec<Defect>), Box<Outcome>> {
    #[derive(serde::Deserialize)]
    struct Sorted {
        #[serde(default)]
        doubtful: Vec<usize>,
    }
    if seen.is_empty() {
        return Ok((seen, vec![]));
    }
    let mut text = String::from("Complaints:\n");
    for (n, d) in seen.iter().enumerate() {
        text.push_str(&format!("{}. {}: {} Expected: {}\n", n + 1, d.place, d.sees, d.should));
    }
    if !pictures.is_empty() {
        text.push_str(&format!("\nThe app's pictures, as the product manager approved them:\n{pictures}"));
    }
    let tool = ToolSpec {
        name: "sort_complaints".into(),
        description: "Which complaints somebody should decide about first.".into(),
        parameters: json!({"type":"object","properties":{"doubtful":{"type":"array","items":{"type":"integer"},
            "description":"The numbers of the doubtful complaints. Empty when all are clear"}},"required":["doubtful"]}),
    };
    let reply = ask(&[Msg::System(prompt.to_string()), Msg::UserImages { text, images: shots }], &[tool])?;
    let read = reply.tool_calls.first().and_then(|c| serde_json::from_str::<Sorted>(&c.arguments).ok());
    let doubtful = read.map(|s| s.doubtful).unwrap_or_default();
    let (sure, unsure): (Vec<_>, Vec<_>) =
        seen.into_iter().enumerate().partition(|(n, _)| !doubtful.contains(&(n + 1)));
    let plain = |some: Vec<(usize, Defect)>| some.into_iter().map(|(_, d)| d).collect();
    Ok((plain(sure), plain(unsure)))
}

/// What `settle` left open, for the end of the walkthrough's summary.
pub fn doubts(unsure: &[Defect]) -> String {
    if unsure.is_empty() {
        return String::new();
    }
    let line = |d: &Defect| format!("\n- {}: {}", d.place.trim(), d.sees.trim());
    format!(
        "\n\n**For you to judge.** Dibber wasn't sure about these, so no ticket was made. Reply with the ones to fix.\n{}",
        unsure.iter().map(line).collect::<String>()
    )
}

/// One question about screenshots, answered with a list of defects.
pub fn look(shots: Vec<Vec<u8>>, prompt: &str, text: String, ask: &mut AskModel) -> Result<Vec<Defect>, Box<Outcome>> {
    #[derive(serde::Deserialize)]
    struct Seen {
        #[serde(default)]
        defects: Vec<Defect>,
    }
    let tool = ToolSpec {
        name: "list_defects".into(),
        description: "What looks broken or unfinished.".into(),
        parameters: json!({"type":"object","properties":{"defects": defects_schema("Empty when it looks finished")},
            "required":["defects"]}),
    };
    let reply = ask(&[Msg::System(prompt.to_string()), Msg::UserImages { text, images: shots }], &[tool])?;
    let read = reply.tool_calls.first().and_then(|c| serde_json::from_str::<Seen>(&c.arguments).ok());
    let mut seen = read.map(|s| s.defects).unwrap_or_default();
    seen.truncate(MAX_DEFECTS);
    Ok(seen)
}

/// Defects one answer lists: three tickets of work.
pub const MAX_DEFECTS: usize = 9;

/// The schema of a list of `Defect`s.
pub fn defects_schema(about: &str) -> serde_json::Value {
    json!({"type":"array","description":format!("Most noticeable first, at most {MAX_DEFECTS}. {about}"),
        "items":{"type":"object","properties":{
            "where":{"type":"string","description":"The screen and its state, e.g. 'the map after the game loads'"},
            "sees":{"type":"string","description":"What the user sees, with numbers or places on the screen"},
            "should":{"type":"string","description":"What they should see instead"}
        },"required":["where","sees","should"]}})
}

/// Defects one ticket takes, like the scenarios of any other.
const DEFECTS_A_TICKET: usize = 3;

/// The tickets that fix what a walkthrough found, one after the other: they often
/// touch the same screen. `pictures` lists the images the project has.
pub fn fixes(title: &str, defects: &[Defect], pictures: &str) -> Vec<TicketDraft> {
    let parts = defects.len().div_ceil(DEFECTS_A_TICKET);
    let clean = |s: &str| one_line(s, 400).trim_end_matches('.').to_string();
    let mut out: Vec<TicketDraft> = vec![];
    for (n, some) in defects.chunks(DEFECTS_A_TICKET).enumerate() {
        let bdd: Vec<String> = some
            .iter()
            .map(|d| {
                format!(
                    "Scenario: {}\n  GIVEN {}\n  WHEN the user looks at it\n  THEN {}\n  AND no longer: {}",
                    one_line(&d.sees, 80),
                    clean(&d.place),
                    clean(&d.should),
                    clean(&d.sees)
                )
            })
            .collect();
        let part = if parts > 1 { format!(" ({} of {parts})", n + 1) } else { String::new() };
        let mut pointers =
            "The walkthrough of the finished request found these. Look at each on the running app first, find \
                            its cause, and look again after the fix."
                .to_string();
        if !pictures.is_empty() {
            pointers.push_str(&format!("\n\nPictures the project has:\n{pictures}"));
        }
        out.push(TicketDraft {
            title: format!("Fix what the walkthrough of {title} showed{part}"),
            user_story: "As a user, I want the finished thing to look and work right, so that I trust it.".into(),
            goal: "What the walkthrough found is gone.".into(),
            bdd: bdd.join("\n\n"),
            pointers,
            depends_on: n.checked_sub(1).into_iter().collect(),
            size: crate::ticket::Size::S,
            tier: None,
            why_not_split: None,
            value: None,
            risk: None,
            confidence: None,
            class: None,
            goal_id: None,
        });
    }
    out
}

/// The Walkthrough section of a walkthrough that couldn't run (the numbers say why).
pub fn failed_card(why: &str, base: &str) -> String {
    format!(
        "The walkthrough couldn't run on `{base}`: {}\n\nYou can still accept, reply, or walk through it again.",
        why.trim()
    )
}

/// Write a finished walkthrough onto the request.
pub fn record(t: &mut Ticket, card: String, summary: WalkthroughSummary) {
    t.append_section(sections::WALKTHROUGH, &card);
    t.meta.walkthrough = Some(summary);
}

/// The screenshots a Walkthrough section links to: (label, repo-relative path).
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

    fn answer(scenario: &str, passed: bool) -> ScenarioResult {
        ScenarioResult { scenario: scenario.into(), passed, evidence: "ran it".into(), screenshot: None }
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

    fn defect(n: usize) -> Defect {
        Defect { place: format!("screen {n}"), sees: format!("blurry {n}"), should: format!("sharp {n}") }
    }

    #[test]
    fn a_doubtful_complaint_is_yours_to_judge() {
        use crate::llm::ScriptedProvider as S;
        let sort = |reply: serde_json::Value, pictures: &str| {
            let mut heard = String::new();
            let mut ask = |m: &[Msg], _: &[ToolSpec]| {
                heard = format!("{m:?}");
                Ok(S::call("sort_complaints", reply.clone()))
            };
            let got = settle(vec![vec![1]], "p", vec![defect(1), defect(2)], pictures, &mut ask).unwrap();
            (got, heard)
        };
        let ((sure, unsure), heard) = sort(json!({"doubtful": [2]}), "- `thirsty.png`: a wilted plant");
        assert_eq!((sure, &unsure), (vec![defect(1)], &vec![defect(2)]));
        assert!(heard.contains("a wilted plant"), "{heard}");
        assert!(doubts(&unsure).contains("For you to judge") && doubts(&[]).is_empty());
        // An answer nobody can read leaves things as they were.
        assert_eq!(sort(json!("?"), "").0, (vec![defect(1), defect(2)], vec![]));
        let mut nobody = |_: &[Msg], _: &[ToolSpec]| -> Result<_, Box<Outcome>> { panic!("nothing to ask") };
        assert_eq!(settle(vec![], "p", vec![], "", &mut nobody).unwrap(), (vec![], vec![]));
    }

    #[test]
    fn a_look_at_the_screens_sees_a_few_from_start_to_end() {
        let dir = std::env::temp_dir().join(format!("dibber-screens-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("notes.txt"), "x").unwrap();
        for n in 0..11u8 {
            std::fs::write(dir.join(format!("{n:02}.png")), [n]).unwrap();
            std::fs::write(dir.join(format!("{n:02}-again.png")), [n]).unwrap();
        }
        let shots = screens(&dir);
        let _ = std::fs::remove_dir_all(&dir);
        assert_eq!(shots.len(), MAX_SCREENS);
        assert!(screens(&dir).is_empty());

        let mut heard = String::new();
        let mut ask = |m: &[Msg], _: &[ToolSpec]| {
            heard = format!("{m:?}");
            let one = json!({"where": "map", "sees": "huge", "should": "small"});
            Ok(crate::llm::ScriptedProvider::call("list_defects", json!({"defects": vec![one; 12]})))
        };
        let seen = first_look(shots, "p", "A shop", &[defect(3)], &mut ask).unwrap();
        assert_eq!((seen.len(), seen[0].sees.as_str()), (MAX_DEFECTS, "huge"));
        assert!(heard.contains("A shop") && heard.contains("Known already") && heard.contains("blurry 3"), "{heard}");
    }

    #[test]
    fn defects_become_small_tickets_one_after_the_other() {
        let found: Vec<Defect> = (1..=4).map(defect).collect();
        let made = fixes("Shop", &found, "- `a.png` 32x32. A pear.");
        assert_eq!(made.len(), 2);
        assert_eq!(made[0].title, "Fix what the walkthrough of Shop showed (1 of 2)");
        assert_eq!((made[0].depends_on.clone(), made[1].depends_on.clone()), (vec![], vec![0]));
        assert_eq!((scenarios(&made[0].bdd).len(), scenarios(&made[1].bdd).len()), (3, 1), "{}", made[0].bdd);
        assert!(made[1].bdd.contains("GIVEN screen 4") && made[1].bdd.contains("THEN sharp 4"), "{}", made[1].bdd);
        assert!(made[0].pointers.contains("`a.png`"));
        assert!(fixes("Shop", &[], "").is_empty());
    }

    #[test]
    fn the_card_has_a_line_per_scenario_and_counts_them() {
        let expected = vec!["Greeting".to_string(), "Empty cart".to_string()];
        let mut a = answer("1", true);
        a.screenshot = Some("home".into());
        let (card, sum) =
            card(&expected, &[a, answer("Empty cart", false)], "Mostly works.", &[defect(1)], "main", "abc1234", |n| {
                Some(format!(".dibber/shots/R-001/walkthrough/{n}.png"))
            });
        assert!(card.contains("Ran on `main` at abc1234."), "{card}");
        assert!(
            card.contains("- ✓ **Greeting**: ran it [screenshot](.dibber/shots/R-001/walkthrough/home.png)"),
            "{card}"
        );
        assert!(card.contains("- ✗ **Empty cart**: ran it") && card.contains("Mostly works."), "{card}");
        assert!(card.contains("**What looked wrong**\n\n- screen 1: blurry 1 Expected: sharp 1"), "{card}");
        assert_eq!((sum.passed, sum.total, sum.failed.clone()), (1, 2, vec!["Empty cart".to_string()]));
        assert!(!sum.all_passed());
        assert_eq!(
            screenshots(&card),
            vec![("Greeting".to_string(), ".dibber/shots/R-001/walkthrough/home.png".to_string())]
        );
    }
}
