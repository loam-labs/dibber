//! The look at what a pass made: the chat model, back in memory, sees each
//! image's candidates and picks one, asks for one change, or has it drawn again.

use std::path::Path;

use serde::Deserialize;
use serde_json::json;

use super::ledger::{Asset, AssetSet, Look, MAX_ROUNDS, State, Verdict};
use super::picture;
use super::plan::AskModel;
use crate::llm::{Msg, ToolSpec};
use crate::workflow::Outcome;

#[derive(Deserialize)]
struct Judged {
    #[serde(default)]
    saw: String,
    best: usize,
    /// The letters it sees. Asked for on its own: left to a free description,
    /// the model accepted a drawing with a word stamped across it.
    #[serde(default)]
    letters: String,
    /// Would a user see that something is wrong, without the request to compare
    /// with? Left out of it, a good scarecrow went back three times for having
    /// pockets instead of patches.
    #[serde(default)]
    noticed: String,
    verdict: Verdict,
    #[serde(default)]
    defect: String,
    #[serde(default)]
    instruction: String,
}

/// "none", "None.", "no letters" and nothing at all mean none.
fn is_none(answer: &str) -> bool {
    let a = answer.trim().trim_matches(['.', '"', '(', ')']).to_lowercase();
    a.is_empty() || a.starts_with("no ") || ["none", "no", "n/a", "nothing"].contains(&a.as_str())
}

fn tool() -> ToolSpec {
    ToolSpec {
        name: "judge_image".into(),
        description: "Your verdict on this image.".into(),
        parameters: json!({
            "type": "object",
            "required": ["best", "saw", "letters", "missing", "extra", "noticed", "verdict", "defect", "instruction"],
            "properties": {
                "best": { "type": "integer", "description": "The number of the best candidate" },
                "saw": { "type": "string", "description": "What the best candidate really shows" },
                "letters": {
                    "type": "string",
                    "description": "Every letter, word, stamp or watermark on it, copied exactly, or none"
                },
                "missing": { "type": "string", "description": "What was asked for and isn't there, or none" },
                "extra": { "type": "string", "description": "What is there and wasn't asked for, or none" },
                "noticed": {
                    "type": "string",
                    "enum": ["yes", "no"],
                    "description": "Would a user who never read the request see that something is wrong?"
                },
                "verdict": { "type": "string", "enum": ["accept", "fix", "redo"] },
                "defect": { "type": "string", "description": "What is wrong with it. Empty when accepted" },
                "instruction": {
                    "type": "string",
                    "description": "fix: the one change to make. redo: a complete new description. Empty when accepted"
                }
            }
        }),
    }
}

/// Look at every image that was just made. `folder` holds the candidates;
/// `say` hears each verdict.
pub fn judge(
    set: &mut AssetSet,
    folder: &Path,
    prompt: &str,
    sees: bool,
    ask: &mut AskModel,
    say: &mut dyn FnMut(String),
) -> Result<(), Box<Outcome>> {
    let style = set.style.clone();
    for a in set.items.iter_mut().filter(|a| a.state == State::Made) {
        if a.made.is_empty() {
            // Nothing got past the code checks, so there is nothing to see.
            // The pass left what was wrong in `change`.
            let defect = a.change.take().map_or_else(|| "no usable image came out".into(), |c| c.defect);
            say(format!("`{}`: {defect}\n", a.path));
            let instruction = a.prompt.clone();
            a.judge(
                Look { number: a.next_look(), verdict: Verdict::Redo, saw: String::new(), defect, image: None },
                None,
                instruction,
            );
            continue;
        }
        if !sees {
            let best = a.made[0].clone();
            let saw = "It passed the checks code can do. The chat model can't see images.".to_string();
            a.judge(
                Look { number: a.next_look(), verdict: Verdict::Accept, saw, defect: String::new(), image: None },
                Some(best),
                String::new(),
            );
            set.unseen = true;
            continue;
        }
        look_at(a, &style, folder, prompt, ask)?;
        let l = a.looks.last().expect("just looked");
        let why = if l.defect.is_empty() { &l.saw } else { &l.defect };
        say(format!("`{}`: {:?}. {why}\n", a.path, l.verdict));
    }
    Ok(())
}

fn look_at(a: &mut Asset, style: &str, folder: &Path, prompt: &str, ask: &mut AskModel) -> Result<(), Box<Outcome>> {
    // The best version so far competes with the new ones.
    let mut names = a.made.clone();
    // Not the one you sent back: it won again, and a slime kept its legs.
    let refused = a.note_is_new();
    let earlier = a.best.clone().filter(|b| !names.contains(b) && !refused);
    names.extend(earlier.clone());
    let (mut images, mut finished) = (vec![], vec![]);
    names.retain(|n| {
        let Ok(bytes) = std::fs::read(folder.join(format!("{n}.png"))) else { return false };
        let shown = picture::for_judging(&bytes).map(|p| images.push(p)).is_ok();
        if shown {
            finished.push(bytes);
        }
        shown
    });

    let mut text = format!("What it should show: {}\nStyle: {style}\nUsed at: {}\n", a.prompt.trim(), a.size());
    if let Some(s) = &a.series {
        text.push_str(&format!("One of a set, {}, all laid out like this: {}\n", s.name, s.design));
    }
    if let Some(b) = &a.based_on {
        text.push_str(&format!("It was made by changing another image. The change: {}\n", b.change.trim()));
    }
    if !a.asked.is_empty() {
        text.push_str(&format!(
            "The product manager sent an earlier version back and said: {}\nWhat of that is about this picture has to be \
             met, and goes before the other wishes and before anything an earlier look complained about.\n",
            a.asked
        ));
    }
    // What a look said before your note may be the opposite of it.
    if let Some(l) = a.looks.last().filter(|l| !l.defect.is_empty() && !refused) {
        text.push_str(&format!("The last look found this defect: {}\n", l.defect));
    }
    text.push_str(&format!("\n{} candidates, in order: 1 to {}.", names.len(), names.len()));
    if earlier.is_some_and(|e| names.last() == Some(&e)) {
        text.push_str(&format!(" Number {} is the best one from before.", names.len()));
    }

    if let Ok(Some(row)) = picture::at_real_size(&finished) {
        images.push(row);
        text.push_str(" The picture after them shows all candidates side by side at their real size.");
    }

    let mut msgs = vec![Msg::System(prompt.to_string()), Msg::UserImages { text, images }];
    let mut wrong = String::new();
    let (mut doubted, mut reworded) = (false, false);
    for _ in 0..3 {
        let reply = ask(&msgs, &[tool()])?;
        let read = reply.tool_calls.first().ok_or("no `judge_image` call".to_string()).and_then(|c| {
            let j: Judged = serde_json::from_str(&c.arguments).map_err(|e| e.to_string())?;
            if j.best == 0 || j.best > names.len() {
                return Err(format!("`best` must be a number from 1 to {}", names.len()));
            }
            if j.verdict != Verdict::Accept && j.defect.trim().is_empty() {
                return Err("name the `defect`, or accept the image".into());
            }
            if j.verdict == Verdict::Accept && !is_none(&j.letters) && !doubted {
                doubted = true; // once: a shop sign may well have letters
                return Err(format!(
                    "you accepted a picture with letters on it: {}. That is only right if they were asked for",
                    j.letters.trim()
                ));
            }
            let same = |old: &str| j.instruction.trim().eq_ignore_ascii_case(old.trim());
            if j.verdict == Verdict::Redo && (j.instruction.trim().is_empty() || same(&a.prompt)) && !reworded {
                reworded = true; // once: the first drawing may have been bad luck
                return Err(
                    "the same description gives the same drawing. Write a new one in `instruction`, naming the \
                            visible features that make the subject what it is"
                        .into(),
                );
            }
            Ok(j)
        });
        match read {
            Ok(mut j) => {
                if j.verdict != Verdict::Accept && is_none(&j.noticed) && !j.noticed.is_empty() && is_none(&j.letters) {
                    j.verdict = Verdict::Accept;
                    j.saw = format!("{} Left as it is, since nobody would notice: {}", j.saw.trim(), j.defect.trim());
                }
                let accepted = j.verdict == Verdict::Accept;
                let defect = if accepted { String::new() } else { j.defect.trim().to_string() };
                let look = Look {
                    number: a.next_look(),
                    verdict: j.verdict,
                    saw: j.saw.trim().to_string(),
                    defect,
                    image: None,
                };
                a.judge(look, Some(names[j.best - 1].clone()), j.instruction);
                return Ok(());
            }
            Err(e) => wrong = e,
        }
        msgs.push(Msg::User(format!("That didn't work: {wrong}. Call `judge_image` again.")));
    }
    // Never a clear verdict: that is for you to look at, not for a loop.
    a.best = a.best.take().or(names.first().cloned());
    let defect = format!("the reviewer gave no clear verdict: {wrong}");
    a.looks.push(Look {
        number: a.next_look(),
        verdict: Verdict::Redo,
        saw: String::new(),
        defect,
        image: a.best.clone(),
    });
    a.made.clear();
    a.state = State::Stuck;
    Ok(())
}

#[derive(Deserialize)]
struct Compared {
    #[serde(default)]
    odd: Vec<Odd>,
}

#[derive(Deserialize)]
struct Odd {
    number: usize,
    #[serde(default)]
    why: String,
    #[serde(default)]
    description: String,
}

/// Which set an image is one of, for the list beside a sheet.
pub fn in_set(a: &Asset) -> String {
    a.series.as_ref().map(|s| format!(", one of the set {}", s.name.trim())).unwrap_or_default()
}

/// More on one sheet get too small to compare.
const MAX_COMPARED: usize = 12;

/// All images side by side: does one look as if another artist made it? Alone,
/// each can be fine. `new` are the paths accepted just now, the only ones that
/// can go back; `others` are finished images from earlier tickets.
pub fn compare(
    set: &mut AssetSet,
    new: &[String],
    others: &[(String, Vec<u8>)],
    folder: &Path,
    prompt: &str,
    ask: &mut AskModel,
    say: &mut dyn FnMut(String),
) -> Result<(), Box<Outcome>> {
    let picked: Vec<String> = set.samples.iter().filter(|s| s.picked.is_some()).flat_map(|s| s.shows.clone()).collect();
    // You chose these, or there are no rounds left.
    let can_go = |a: &Asset| new.contains(&a.path) && !picked.contains(&a.path) && a.round < MAX_ROUNDS;
    let mut rows: Vec<(Option<usize>, String, Vec<u8>)> = vec![];
    // A surface has no subject and no outlines, so it is always the odd one.
    let shown = |a: &Asset| a.state == State::Accepted && !a.repeats;
    for (i, a) in set.items.iter().enumerate().filter(|(_, a)| shown(a)) {
        let Some(png) = a.best.as_ref().and_then(|b| std::fs::read(folder.join(format!("{b}.png"))).ok()) else {
            continue;
        };
        let from = a.based_on.as_ref().map(|b| format!(", a changed version of {}", b.path)).unwrap_or_default();
        rows.push((can_go(a).then_some(i), format!("{}{from}{}", a.path, in_set(a)), png));
    }
    // The ones it is about come first, then what they have to match.
    rows.sort_by_key(|(i, ..)| i.is_none());
    rows.extend(others.iter().map(|(path, png)| (None, path.clone(), png.clone())));
    rows.truncate(MAX_COMPARED);
    if rows.len() < 2 || rows.iter().all(|(i, ..)| i.is_none()) {
        return Ok(());
    }
    let pictures: Vec<Vec<u8>> = rows.iter().map(|(.., png)| png.clone()).collect();
    let Ok(sheet) = picture::sheet(&pictures) else { return Ok(()) };
    let mut text = format!("The style they should share: {}\n\n", set.style);
    for s in set.series() {
        text.push_str(&format!("The set {}, all laid out like this: {}\n\n", s.name, s.design));
    }
    for (n, (_, what, _)) in rows.iter().enumerate() {
        text.push_str(&format!("{}. {what}\n", n + 1));
    }
    let tool = ToolSpec {
        name: "compare_images".into(),
        description: "Which images don't belong with the others.".into(),
        parameters: json!({
            "type": "object",
            "required": ["shared", "odd"],
            "properties": {
                "shared": { "type": "string", "description": "What most of them have in common" },
                "odd": { "type": "array", "items": {
                    "type": "object",
                    "required": ["number", "why", "description"],
                    "properties": {
                        "number": { "type": "integer" },
                        "why": { "type": "string", "description": "The difference anyone would see" },
                        "description": { "type": "string", "description": "A new description that would fit" }
                    }
                } }
            }
        }),
    };
    let reply = ask(&[Msg::System(prompt.to_string()), Msg::UserImages { text, images: vec![sheet] }], &[tool])?;
    // Each image passed its own look already, so an unclear answer changes nothing.
    let read = reply.tool_calls.first().and_then(|c| serde_json::from_str::<Compared>(&c.arguments).ok());
    let odd = read.map(|c| c.odd).unwrap_or_default();
    // When most of them are odd, there is no common look to be odd against.
    if odd.len() * 2 > rows.len() {
        return Ok(());
    }
    for o in odd.iter().filter(|o| !is_none(&o.why)) {
        let Some((Some(i), ..)) = o.number.checked_sub(1).and_then(|n| rows.get(n)) else { continue };
        let a = &mut set.items[*i];
        if a.state == State::Accepted {
            a.odd_one_out(&o.why, &o.description);
            say(format!("`{}` doesn't match the others: {}\n", a.path, o.why.trim()));
        }
    }
    Ok(())
}

/// What can be wrong with a finished picture on a page. Colours, pose and
/// style aren't on the list: they were judged when it was made, and a page
/// that shows a wilted plant on purpose looked like a badly drawn one.
const FAULTS: [(&str, &str); 4] = [
    ("letters", "Letters or a stamp on it that nobody asked for"),
    ("cut_off", "The drawing itself ends too early"),
    ("background", "A leftover background around it"),
    ("unreadable", "It can't be made out at the size it is shown"),
];

/// One generated image as a user sees it.
#[derive(Deserialize)]
struct Placed {
    path: String,
    #[serde(default)]
    seen: bool,
    #[serde(default)]
    letters: String,
    #[serde(default)]
    fault: String,
    #[serde(default)]
    seen_as: String,
    #[serde(default)]
    change: String,
}

/// A second look, where the images are used: `shots` are the screenshots of a
/// change that was just approved. It is a question of its own because agents
/// with a ticket on their mind looked straight past a stamped image. Returns
/// path, problem and change for each image that should go back.
pub fn in_place(
    images: &[(&Asset, Vec<u8>)],
    shots: Vec<Vec<u8>>,
    prompt: &str,
    ask: &mut AskModel,
) -> Result<Vec<(String, String, String)>, Box<Outcome>> {
    let text = |description: &str| json!({ "type": "string", "description": description });
    let faults: Vec<&str> = FAULTS.iter().map(|(name, _)| *name).chain(["none"]).collect();
    let tool = ToolSpec {
        name: "check_pictures".into(),
        description: "What each picture looks like where it is used.".into(),
        parameters: json!({
            "type": "object",
            "required": ["pictures"],
            "properties": { "pictures": { "type": "array", "items": {
                "type": "object",
                "required": ["path", "seen", "letters", "fault", "seen_as", "change"],
                "properties": {
                    "path": text("The file, as listed"),
                    "seen": { "type": "boolean" },
                    "letters": text("Letters drawn on the picture itself, or none"),
                    "fault": { "type": "string", "enum": faults, "description": "The one that applies, or none" },
                    "seen_as": text("The fault as a user sees it, or empty"),
                    "change": text("The one change that fixes it, or empty")
                }
            } } }
        }),
    };
    let line = |(a, _): &(&Asset, Vec<u8>)| {
        let of = a.based_on.as_ref().map(|b| format!(" It is `{}` in another state: {}", b.path, b.change.trim()));
        format!("- `{}`: {}.{}\n", a.path, a.prompt.trim().trim_end_matches('.'), of.unwrap_or_default())
    };
    let list: String = images.iter().map(line).collect();
    let user = Msg::UserImages { text: format!("The pictures:\n{list}"), images: shots };
    let reply = ask(&[Msg::System(prompt.to_string()), user], &[tool])?;
    let args = reply.tool_calls.first().and_then(|c| serde_json::from_str::<serde_json::Value>(&c.arguments).ok());
    let placed: Vec<Placed> = args.and_then(|v| serde_json::from_value(v["pictures"].clone()).ok()).unwrap_or_default();
    let found = placed.into_iter().filter(|p| p.seen && images.iter().any(|(a, _)| a.path == p.path));
    let mut back: Vec<(String, String, String)> = vec![];
    for p in found {
        let Some((name, fault)) = FAULTS.iter().find(|(name, _)| *name == p.fault) else { continue };
        let seen_as = if is_none(&p.seen_as) { fault.to_string() } else { p.seen_as };
        let letters = if is_none(&p.letters) { String::new() } else { format!(". Letters on it: {}", p.letters) };
        let problem = format!("{}{letters}", seen_as.trim().trim_end_matches('.'));
        // Only the page shows whether it is too small. The rest is on the file or it isn't there.
        let path = if *name == "unreadable" { Some(p.path) } else { which_file(images, &problem, ask)? };
        let Some(path) = path.filter(|path| !back.iter().any(|(b, ..)| b == path)) else { continue };
        let change = if is_none(&p.change) { seen_as } else { p.change };
        back.push((path, problem, change));
    }
    Ok(back)
}

/// Which picture has the fault that somebody saw on a page. None = no file
/// has it: the page's own title was taken for letters on the background.
fn which_file(images: &[(&Asset, Vec<u8>)], problem: &str, ask: &mut AskModel) -> Result<Option<String>, Box<Outcome>> {
    let files: Vec<Vec<u8>> = images.iter().map(|(_, file)| file.clone()).collect();
    let Ok(sheet) = picture::sheet(&files) else { return Ok(None) };
    let tool = ToolSpec {
        name: "find_fault".into(),
        description: "Which picture has the fault.".into(),
        parameters: json!({
            "type": "object",
            "required": ["shows", "number"],
            "properties": {
                "shows": { "type": "string", "description": "What you see on that picture that is this fault, or none" },
                "number": { "type": "integer", "description": "The number of the picture that has it, or 0 when none has" }
            }
        }),
    };
    let text = format!(
        "These are the picture files of an app, numbered. The number and the grey around each belong to this sheet. \
         On a screenshot of the app somebody noticed this: {problem}. It may have been the app's own text or layout \
         instead of a picture. Which picture has it, if any?"
    );
    let reply = ask(&[Msg::UserImages { text, images: vec![sheet] }], &[tool])?;
    let args = reply.tool_calls.first().and_then(|c| serde_json::from_str::<serde_json::Value>(&c.arguments).ok());
    let number = args.and_then(|v| v["number"].as_u64()).unwrap_or(0) as usize;
    Ok(number.checked_sub(1).and_then(|n| images.get(n)).map(|(a, _)| a.path.clone()))
}

#[cfg(test)]
mod tests {
    use super::super::ledger::How;
    use super::super::ledger::tests::asset;
    use super::*;
    use crate::llm::{ChatResponse, ScriptedProvider as S};
    use serde_json::Value;

    fn run(set: &mut AssetSet, sees: bool, replies: Vec<ChatResponse>) -> Vec<String> {
        let dir = std::env::temp_dir().join(format!("dibber-judge-{}-{:p}", std::process::id(), set));
        std::fs::create_dir_all(&dir).unwrap();
        for f in ["new", "old"] {
            std::fs::write(dir.join(format!("{f}.png")), picture::placeholder("a.png", 8, 8, true).unwrap()).unwrap();
        }
        let (mut replies, mut asked) = (replies.into_iter(), vec![]);
        let mut ask = |m: &[Msg], _: &[ToolSpec]| {
            asked.push(
                m.iter()
                    .map(|m| match m {
                        Msg::UserImages { text, images } => format!("[{} images] {text}", images.len()),
                        Msg::User(t) => t.clone(),
                        _ => String::new(),
                    })
                    .collect(),
            );
            Ok(replies.next().expect("a reply"))
        };
        judge(set, &dir, "look", sees, &mut ask, &mut |_| {}).unwrap();
        std::fs::remove_dir_all(&dir).unwrap();
        asked
    }

    fn made() -> AssetSet {
        let mut a = asset("crow.png");
        (a.state, a.made) = (State::Made, vec!["new".into()]);
        AssetSet { style: "Flat".into(), items: vec![a], ..Default::default() }
    }

    fn verdict(v: Value) -> ChatResponse {
        S::call("judge_image", v)
    }

    #[test]
    fn the_odd_one_out_goes_back_but_not_what_you_picked() {
        let dir = std::env::temp_dir().join(format!("dibber-compare-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("x.png"), picture::placeholder("a.png", 8, 8, true).unwrap()).unwrap();
        let mut items: Vec<Asset> = ["key.png", "old.png", "new.png", "last.png"].map(asset).into();
        for a in &mut items {
            (a.state, a.best, a.round) = (State::Accepted, Some("x".into()), 1);
        }
        items[3].round = MAX_ROUNDS;
        let samples =
            super::super::styles::Samples { shows: vec!["key.png".into()], picked: Some(0), ..Default::default() };
        let mut grass = items[2].clone();
        (grass.path, grass.repeats) = ("grass.png".into(), true);
        items.push(grass);
        let set = AssetSet { samples: Some(samples), items, ..Default::default() };
        let new = ["key.png", "new.png", "last.png", "grass.png"].map(String::from);
        let states = |odd: Value| {
            let (mut s, mut seen) = (set.clone(), String::new());
            let mut ask = |m: &[Msg], _: &[ToolSpec]| {
                if let Msg::UserImages { text, .. } = &m[1] {
                    seen = text.clone();
                }
                Ok(S::call("compare_images", json!({ "shared": "x", "odd": odd })))
            };
            compare(&mut s, &new, &[], &dir, "p", &mut ask, &mut |_| {}).unwrap();
            assert!(seen.contains("1. new.png\n") && !seen.contains("grass"), "a surface isn't compared: {seen}");
            s
        };
        let odd = |n: usize| json!({ "number": n, "why": "a photo", "description": "A drawn gem" });
        let s = states(json!([odd(1), odd(9)]));
        let back = &s.items[2];
        assert_eq!((back.state, back.change.as_ref().unwrap().instruction.as_str()), (State::Wanted, "A drawn gem"));
        assert_eq!(back.looks.last().unwrap().defect, "a photo");
        assert_eq!(back.best, None, "it doesn't compete with the new ones");
        assert_eq!(states(json!([odd(2), odd(4)])), set, "yours, old ones and ones out of rounds stay");
        assert_eq!(states(json!([odd(1), odd(2), odd(3)])), set, "most of them can't be odd");
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn what_you_sent_back_cannot_win_and_your_words_are_heard() {
        let mut set = made();
        set.items[0].best = Some("old".into());
        set.items[0].send_back("No legs");
        (set.items[0].state, set.items[0].made) = (State::Made, vec!["new".into()]);
        let fix =
            json!({ "saw": "a crow", "best": 1, "verdict": "redo", "defect": "legs", "instruction": "A round ball" });
        let asked = run(&mut set, true, vec![verdict(fix)]);
        assert!(asked[0].contains("said: No legs") && !asked[0].contains("best one from before"), "{}", asked[0]);
        assert_eq!(set.items[0].best.as_deref(), Some("new"));
        // The next round still knows, and now the best so far takes part.
        (set.items[0].state, set.items[0].made) = (State::Made, vec!["newer".into()]);
        set.items[0].best = Some("old".into());
        let asked = run(&mut set, true, vec![verdict(json!({ "saw": "a ball", "best": 1, "verdict": "accept" }))]);
        assert!(asked[0].contains("said: No legs") && asked[0].contains("best one from before"), "{}", asked[0]);
    }

    #[test]
    fn the_best_version_from_before_can_win() {
        let mut set = made();
        set.items[0].best = Some("old".into());
        set.items[0].round = 1;
        set.items[0].looks =
            vec![Look { number: 1, verdict: Verdict::Fix, saw: String::new(), defect: "no beak".into(), image: None }];
        let reply =
            json!({ "saw": "a crow", "best": 2, "verdict": "fix", "defect": "one wing", "instruction": "Add a wing" });
        let asked = run(&mut set, true, vec![verdict(reply)]);
        assert!(asked[0].contains("[3 images]") && asked[0].contains("found this defect: no beak"), "{}", asked[0]);
        let a = &set.items[0];
        assert_eq!((a.best.as_deref(), a.state, a.round), (Some("old"), State::Wanted, 2));
        assert_eq!(a.change.as_ref().unwrap().how, How::Edit);
    }

    #[test]
    fn an_unclear_verdict_is_asked_again_and_then_yours() {
        let vague = || verdict(json!({ "saw": "", "best": 1, "verdict": "redo", "defect": "", "instruction": "" }));
        let mut set = made();
        let asked = run(&mut set, true, vec![vague(), vague(), vague()]);
        assert!(asked[1].contains("name the `defect`"));
        assert_eq!((set.items[0].state, set.items[0].best.as_deref()), (State::Stuck, Some("new")));
    }

    #[test]
    fn without_vision_code_checks_decide_and_you_look() {
        let mut set = made();
        assert!(run(&mut set, false, vec![]).is_empty(), "the model isn't asked");
        assert!(set.settled() && set.unseen);
    }

    #[test]
    fn nothing_usable_is_drawn_again() {
        let mut set = made();
        set.items[0].made.clear();
        set.items[0].change = Some(super::super::ledger::Change {
            how: How::Redo,
            defect: "it is blank".into(),
            instruction: String::new(),
        });
        run(&mut set, true, vec![]);
        assert_eq!((set.items[0].state, set.items[0].round), (State::Wanted, 1));
        assert_eq!(set.items[0].looks[0].defect, "it is blank");
    }

    #[test]
    fn letters_nobody_asked_for_are_questioned_once() {
        let with = |letters: &str, v: &str| {
            verdict(json!({ "saw": "a crow", "best": 1, "letters": letters, "verdict": v,
                            "defect": if v == "accept" { "" } else { "stamped" }, "instruction": "Remove the word" }))
        };
        let mut set = made();
        let asked = run(&mut set, true, vec![with("SAMPLE", "accept"), with("SAMPLE", "fix")]);
        assert!(asked[1].contains("letters on it: SAMPLE"), "{}", asked[1]);
        assert_eq!(set.items[0].change.as_ref().unwrap().how, How::Edit);
        let mut set = made();
        run(&mut set, true, vec![with("OPEN", "accept"), with("OPEN", "accept")]);
        assert_eq!(set.items[0].state, State::Accepted, "a shop sign");
        let mut set = made();
        assert_eq!(run(&mut set, true, vec![with("None.", "accept")]).len(), 1);
    }

    #[test]
    fn a_redo_needs_a_new_description() {
        let redo = |words: &str| {
            verdict(json!({ "best": 1, "saw": "A pigeon", "letters": "none", "noticed": "yes", "verdict": "redo",
                            "defect": "Not an owl", "instruction": words }))
        };
        let mut set = made();
        let same = set.items[0].prompt.clone();
        let asked = run(&mut set, true, vec![redo(&same), redo("A big round head")]);
        assert!(asked[1].contains("the same description gives the same drawing"), "{asked:?}");
        assert_eq!(set.items[0].change.as_ref().unwrap().instruction, "A big round head");
        // It insists: draw it again as it is.
        let mut set = made();
        run(&mut set, true, vec![redo(""), redo("")]);
        assert_eq!(set.items[0].state, State::Wanted);
    }

    #[test]
    fn a_difference_nobody_would_notice_is_left_alone() {
        let fix = |noticed: &str, letters: &str| {
            verdict(json!({ "best": 1, "saw": "A scarecrow.", "letters": letters, "noticed": noticed, "verdict": "fix",
                            "defect": "Pockets, not patches", "instruction": "Sew on patches" }))
        };
        for (noticed, letters, state) in [
            ("no", "none", State::Accepted),
            ("yes", "none", State::Wanted),
            ("no", "SAMPLE", State::Wanted),
            ("", "none", State::Wanted),
        ] {
            let mut set = made();
            run(&mut set, true, vec![fix(noticed, letters)]);
            assert_eq!(set.items[0].state, state, "{noticed} {letters}");
        }
    }

    #[test]
    fn a_look_in_place_sends_back_only_what_is_seen_and_wrong() {
        let all = ["crow.png", "sign.png", "far.png", "dry.png"].map(asset);
        let one = |path: &str, seen: bool, letters: &str, fault: &str| json!({ "path": path, "seen": seen, "letters": letters, "fault": fault, "seen_as": "a stamp across it", "change": "Remove it" });
        let reply = S::call(
            "check_pictures",
            json!({ "pictures": [
                one("crow.png", true, "SAMPLE", "letters"),
                one("sign.png", true, "OPEN", "none"),
                one("far.png", false, "", "unreadable"),
                one("dry.png", true, "", "the leaves are brown"),
                one("made-up.png", true, "", "letters")
            ] }),
        );
        let number = |n: u8| S::call("find_fault", json!({ "shows": "a stamp", "number": n }));
        let file = picture::placeholder("a.png", 8, 8, true).unwrap();
        let files: Vec<_> = all.iter().map(|a| (a, file.clone())).collect();
        // Nothing on the files themselves: it was the app's own text.
        let mut replies = vec![reply.clone(), number(0)].into_iter();
        let mut ask = |_: &[Msg], _: &[ToolSpec]| Ok(replies.next().unwrap());
        assert!(in_place(&files, vec![], "look", &mut ask).unwrap().is_empty());
        let mut replies = vec![reply, number(1)].into_iter();
        let mut ask = |_: &[Msg], _: &[ToolSpec]| Ok(replies.next().unwrap());
        let back = in_place(&files, vec![], "look", &mut ask).unwrap();
        assert_eq!(back.len(), 1);
        assert_eq!(back[0].1, "a stamp across it. Letters on it: SAMPLE");
    }

    /// Look again at images a real run made, five times each, with the chat
    /// model in your own config. `DIBBER_TEST_LOOK` is an asset ticket's file
    /// and the look to repeat: `<ticket.md>|1`. Its images are read from
    /// `.dibber/assets/`.
    #[test]
    #[ignore = "needs a real chat model and a finished asset ticket"]
    fn live_look() {
        use crate::llm::Provider;
        let picked = std::env::var("DIBBER_TEST_LOOK").expect("DIBBER_TEST_LOOK");
        let (file, round) = picked.split_once('|').expect("ticket|look");
        let t = crate::ticket::Ticket::parse(&std::fs::read_to_string(file).unwrap()).unwrap();
        let folder = Path::new(file).ancestors().nth(2).unwrap().join("assets").join(t.id());
        let g = crate::config::GlobalConfig::load_or_init().unwrap();
        let llm = crate::llm::openai::OpenAiCompat::new(g.resolve_tier("local", None).unwrap());
        assert!(llm.vision());
        let prompt = include_str!("../../prompts/asset_reviewer.md");
        let mut set = t.meta.assets.unwrap();
        for (i, a) in set.items.iter_mut().enumerate() {
            let all = (0..4).map(|n| format!("{i}-r{round}-{n}"));
            a.made = all.filter(|n| folder.join(format!("{n}.png")).exists()).collect();
            (a.state, a.round, a.best) = (State::Made, 0, None);
            a.looks.clear();
        }
        set.items.retain(|a| !a.made.is_empty());
        for _ in 0..5 {
            let mut ask = |m: &[Msg], t: &[ToolSpec]| Ok(llm.chat(m, t, &mut |_| {}).unwrap());
            let mut now = set.clone();
            judge(&mut now, &folder, prompt, llm.vision(), &mut ask, &mut |s| print!("{s}")).unwrap();
            now.items.iter().filter_map(|a| a.change.as_ref()).for_each(|c| println!("  next: {}", c.instruction));
            println!();
        }
    }

    /// The look in place, five times: `<repo>|<screenshot.png>[,<more>]`.
    #[test]
    #[ignore = "needs a real chat model, a repo with merged images and screenshots of it"]
    fn live_in_place() {
        use crate::llm::Provider;
        let picked = std::env::var("DIBBER_TEST_PLACE").expect("DIBBER_TEST_PLACE");
        let (repo, shots) = picked.split_once('|').expect("repo|screenshots");
        let board = crate::board::Board::load(Path::new(repo)).unwrap();
        let sets: Vec<AssetSet> = board.all().filter_map(|t| t.meta.assets.clone()).collect();
        let all: Vec<&Asset> = sets.iter().flat_map(|s| &s.items).filter(|a| a.state == State::Accepted).collect();
        let read = |a: &Asset| std::fs::read(Path::new(repo).join(&a.path)).unwrap();
        let all: Vec<(&Asset, Vec<u8>)> = all.into_iter().map(|a| (a, read(a))).collect();
        let shots: Vec<Vec<u8>> = shots.split(',').map(|f| std::fs::read(f).unwrap()).collect();
        let g = crate::config::GlobalConfig::load_or_init().unwrap();
        let llm = crate::llm::openai::OpenAiCompat::new(g.resolve_tier("local", None).unwrap());
        let prompt = include_str!("../../prompts/asset_in_place.md");
        for _ in 0..5 {
            let mut ask = |m: &[Msg], t: &[ToolSpec]| Ok(llm.chat(m, t, &mut |_| {}).unwrap());
            println!("back: {:?}", in_place(&all, shots.clone(), prompt, &mut ask).unwrap());
        }
    }
}
