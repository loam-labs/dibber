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
    verdict: Verdict,
    #[serde(default)]
    defect: String,
    #[serde(default)]
    instruction: String,
}

fn tool() -> ToolSpec {
    ToolSpec {
        name: "judge_image".into(),
        description: "Your verdict on this image.".into(),
        parameters: json!({
            "type": "object",
            "required": ["saw", "best", "verdict", "defect", "instruction"],
            "properties": {
                "saw": { "type": "string", "description": "What the best candidate really shows" },
                "best": { "type": "integer", "description": "The number of the best candidate" },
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
    let mut images = vec![];
    names.retain(|n| {
        let shown =
            std::fs::read(folder.join(format!("{n}.png"))).map_err(Into::into).and_then(|b| picture::for_judging(&b));
        shown.map(|p| images.push(p)).is_ok()
    });

    let mut text = format!("What it should show: {}\nStyle: {style}\nUsed at: {}\n", a.prompt.trim(), a.size());
    if let Some(l) = a.looks.last().filter(|l| !l.defect.is_empty()) {
        text.push_str(&format!("The last look found this defect: {}\n", l.defect));
    }
    text.push_str(&format!("\n{} candidates, in order: 1 to {}.", names.len(), names.len()));
    if earlier.is_some_and(|e| names.last() == Some(&e)) {
        text.push_str(&format!(" Number {} is the best one from before.", names.len()));
    }

    let mut msgs = vec![Msg::System(prompt.to_string()), Msg::UserImages { text, images }];
    let mut wrong = String::new();
    for _ in 0..2 {
        let reply = ask(&msgs, &[tool()])?;
        let read = reply.tool_calls.first().ok_or("no `judge_image` call".to_string()).and_then(|c| {
            let j: Judged = serde_json::from_str(&c.arguments).map_err(|e| e.to_string())?;
            if j.best == 0 || j.best > names.len() {
                return Err(format!("`best` must be a number from 1 to {}", names.len()));
            }
            if j.verdict != Verdict::Accept && j.defect.trim().is_empty() {
                return Err("name the `defect`, or accept the image".into());
            }
            Ok(j)
        });
        match read {
            Ok(j) => {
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
    // No clear verdict twice: that is for you to look at, not for a loop.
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
        assert!(asked[0].contains("[2 images]") && asked[0].contains("found this defect: no beak"), "{}", asked[0]);
        let a = &set.items[0];
        assert_eq!((a.best.as_deref(), a.state, a.round), (Some("old"), State::Wanted, 2));
        assert_eq!(a.change.as_ref().unwrap().how, How::Edit);
    }

    #[test]
    fn an_unclear_verdict_is_asked_again_and_then_yours() {
        let vague = || verdict(json!({ "saw": "", "best": 1, "verdict": "redo", "defect": "", "instruction": "" }));
        let mut set = made();
        let asked = run(&mut set, true, vec![vague(), vague()]);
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
}
