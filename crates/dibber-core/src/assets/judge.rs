//! The look at what a pass made: the chat model, back in memory, sees each
//! image's candidates and picks one, asks for one change, or has it drawn again.

use std::path::Path;

use serde::Deserialize;
use serde_json::json;

use super::ledger::{Asset, AssetSet, Look, State, Verdict};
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
    let earlier = a.best.clone().filter(|b| !names.contains(b));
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
    if let Some(l) = a.looks.last().filter(|l| !l.defect.is_empty()) {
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

/// One generated image as a user sees it.
#[derive(Deserialize)]
struct Placed {
    path: String,
    #[serde(default)]
    seen: bool,
    #[serde(default)]
    letters: String,
    #[serde(default)]
    problem: String,
    #[serde(default)]
    change: String,
}

/// A second look, where the images are used: `shots` are the screenshots of a
/// change that was just approved. It is a question of its own because agents
/// with a ticket on their mind looked straight past a stamped image. Returns
/// path, problem and change for each image that should go back.
pub fn in_place(
    images: &[&Asset],
    shots: Vec<Vec<u8>>,
    prompt: &str,
    ask: &mut AskModel,
) -> Result<Vec<(String, String, String)>, Box<Outcome>> {
    let text = |description: &str| json!({ "type": "string", "description": description });
    let tool = ToolSpec {
        name: "check_pictures".into(),
        description: "What each picture looks like where it is used.".into(),
        parameters: json!({
            "type": "object",
            "required": ["pictures"],
            "properties": { "pictures": { "type": "array", "items": {
                "type": "object",
                "required": ["path", "seen", "letters", "problem", "change"],
                "properties": {
                    "path": text("The file, as listed"),
                    "seen": { "type": "boolean" },
                    "letters": text("Letters drawn on the picture itself, or none"),
                    "problem": text("What a user would find wrong with it, or none"),
                    "change": text("The one change that fixes it, or empty")
                }
            } } }
        }),
    };
    let list: String = images.iter().map(|a| format!("- `{}`: {}\n", a.path, a.prompt.trim())).collect();
    let user = Msg::UserImages { text: format!("The pictures:\n{list}"), images: shots };
    let reply = ask(&[Msg::System(prompt.to_string()), user], &[tool])?;
    let args = reply.tool_calls.first().and_then(|c| serde_json::from_str::<serde_json::Value>(&c.arguments).ok());
    let placed: Vec<Placed> = args.and_then(|v| serde_json::from_value(v["pictures"].clone()).ok()).unwrap_or_default();
    Ok(placed
        .into_iter()
        .filter(|p| p.seen && images.iter().any(|a| a.path == p.path))
        .filter(|p| !is_none(&p.problem))
        .map(|p| {
            let letters = if is_none(&p.letters) { String::new() } else { format!(". Letters on it: {}", p.letters) };
            let change = if is_none(&p.change) { p.problem.clone() } else { p.change };
            (p.path, format!("{}{letters}", p.problem.trim().trim_end_matches('.')), change)
        })
        .collect())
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
            std::fs::write(dir.join(format!("{f}.png")), picture::placeholder(8, 8, true).unwrap()).unwrap();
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
        AssetSet { style: "Flat".into(), items: vec![a], unseen: false }
    }

    fn verdict(v: Value) -> ChatResponse {
        S::call("judge_image", v)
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
        let all = ["crow.png", "sign.png", "far.png"].map(asset);
        let one = |path: &str, seen: bool, letters: &str, problem: &str| json!({ "path": path, "seen": seen, "letters": letters, "problem": problem, "change": "Remove it" });
        let reply = S::call(
            "check_pictures",
            json!({ "pictures": [
                one("crow.png", true, "SAMPLE", "a stamp across it"),
                one("sign.png", true, "OPEN", "none"),
                one("far.png", false, "", "blurry"),
                one("made-up.png", true, "", "odd")
            ] }),
        );
        let mut replies = vec![reply].into_iter();
        let mut ask = |_: &[Msg], _: &[ToolSpec]| Ok(replies.next().unwrap());
        let back = in_place(&all.iter().collect::<Vec<_>>(), vec![], "look", &mut ask).unwrap();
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
