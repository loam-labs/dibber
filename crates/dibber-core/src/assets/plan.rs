//! Which images does a request need? A short model step of its own, right
//! after the refiner proposed the tickets and before you approve them. As
//! part of the refiner's prompt it went wrong; alone it works.

use serde::Deserialize;
use serde_json::{Value, json};

use super::ledger::{Asset, AssetSet, Needed, State, usable_path};
use crate::llm::{ChatResponse, Msg, ToolSpec};
use crate::workflow::{Outcome, SpecProposal};

/// More than this is a sign of a model listing variations.
const MAX_IMAGES: usize = 20;
const MIN_SIDE: u32 = 16;
const MAX_SIDE: u32 = 2048;

/// One call to the chat model, waiting for its turn and retrying as usual.
pub type AskModel<'a> = dyn FnMut(&[Msg], &[ToolSpec]) -> Result<ChatResponse, Box<Outcome>> + 'a;

#[derive(Deserialize)]
struct Plan {
    #[serde(default)]
    style: String,
    #[serde(default)]
    images: Vec<Planned>,
}

#[derive(Deserialize)]
struct Planned {
    path: String,
    width: u32,
    height: u32,
    #[serde(default)]
    transparent: bool,
    prompt: String,
    #[serde(default)]
    needed: Needed,
    #[serde(default)]
    used_by: Vec<usize>,
}

fn tool() -> ToolSpec {
    ToolSpec {
        name: "plan_images".into(),
        description: "List every image file the work needs. An empty list is a fine answer.".into(),
        parameters: json!({
            "type": "object",
            "required": ["style", "images"],
            "properties": {
                "style": { "type": "string", "description": "The one look all images share" },
                "images": { "type": "array", "items": {
                    "type": "object",
                    "required": ["path", "width", "height", "transparent", "needed", "used_by", "prompt"],
                    "properties": {
                        "path": { "type": "string" },
                        "width": { "type": "integer" },
                        "height": { "type": "integer" },
                        "transparent": { "type": "boolean" },
                        "needed": { "type": "string", "enum": ["before_code", "placeholder_ok"] },
                        "used_by": { "type": "array", "items": { "type": "integer" } },
                        "prompt": { "type": "string" }
                    }
                } }
            }
        }),
    }
}

/// Plan the images for `spec`. `project` says what is already there. Err =
/// why there is no plan; the spec is fine without one.
pub fn plan(
    prompt: &str,
    request: &str,
    spec: &SpecProposal,
    project: &str,
    ask: &mut AskModel,
) -> Result<Option<AssetSet>, Box<Outcome>> {
    let mut text = format!("# Request\n\n{}\n\n{}\n\n# Tickets\n", request.trim(), spec.user_story.trim());
    for (i, t) in spec.tickets.iter().enumerate() {
        text.push_str(&format!("\n{i}. {}: {}\n", t.title, t.goal.trim()));
        if !t.pointers.trim().is_empty() {
            text.push_str(&format!("   {}\n", t.pointers.trim().replace('\n', "\n   ")));
        }
    }
    text.push_str(&format!("\n# The project now\n\n{}", project.trim()));
    let mut msgs = vec![Msg::System(prompt.to_string()), Msg::User(text)];
    let tools = [tool()];
    let mut wrong = String::new();
    for _ in 0..2 {
        let reply = ask(&msgs, &tools)?;
        match reply.tool_calls.first().map(|c| read(&c.arguments, spec.tickets.len())) {
            Some(Ok(set)) => return Ok((!set.items.is_empty()).then_some(set)),
            Some(Err(e)) => wrong = e,
            None => wrong = "no `plan_images` call".into(),
        }
        // Said again in plain words, so the history stays valid for every server.
        msgs.push(Msg::User(format!("That didn't work: {wrong}. Call `plan_images` again with the whole plan.")));
    }
    Err(Box::new(Outcome::Failed { error: wrong }))
}

/// Check the model's plan and make it usable: small slips are corrected,
/// images that can't work go back to the model.
fn read(arguments: &str, tickets: usize) -> Result<AssetSet, String> {
    let v: Value = serde_json::from_str(arguments).map_err(|e| format!("the arguments are not JSON: {e}"))?;
    let plan: Plan = serde_json::from_value(v).map_err(|e| format!("{e}"))?;
    if plan.images.len() > MAX_IMAGES {
        return Err(format!("{} images is too many; list the {MAX_IMAGES} that matter most", plan.images.len()));
    }
    let mut items: Vec<Asset> = vec![];
    for p in plan.images {
        let path = p.path.trim().trim_start_matches("./").trim_start_matches('/').replace('\\', "/");
        if !usable_path(&path) {
            return Err(format!("`{}` must be a .png, .jpg or .webp file inside the project", p.path));
        }
        if p.prompt.trim().is_empty() {
            return Err(format!("`{path}` has no prompt"));
        }
        if p.transparent && path.to_lowercase().ends_with("jpg") {
            return Err(format!("`{path}` is transparent, so it must be a .png"));
        }
        if items.iter().any(|a| a.path == path) {
            continue;
        }
        items.push(Asset {
            path,
            width: p.width.clamp(MIN_SIDE, MAX_SIDE),
            height: p.height.clamp(MIN_SIDE, MAX_SIDE),
            transparent: p.transparent,
            prompt: p.prompt.trim().to_string(),
            needed: p.needed,
            used_by: p.used_by.into_iter().filter(|i| *i < tickets).collect(),
            state: State::Wanted,
            round: 0,
            made: vec![],
            best: None,
            change: None,
            looks: vec![],
        });
    }
    Ok(AssetSet { style: plan.style.trim().to_string(), items, unseen: false })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::llm::ScriptedProvider as S;

    fn spec() -> SpecProposal {
        serde_json::from_value(json!({
            "user_story": "As a player I want crows", "scenarios": "",
            "tickets": [{ "title": "Crows", "user_story": "", "goal": "Crows fly", "bdd": "", "size": "S" }]
        }))
        .unwrap()
    }

    fn image(path: &str) -> Value {
        json!({ "path": path, "width": 9000, "height": 64, "transparent": true, "needed": "before_code",
                "used_by": [0, 7], "prompt": "A crow" })
    }

    #[test]
    fn a_bad_plan_is_corrected_once() {
        let mut said = vec![];
        let mut replies = vec![
            S::call("plan_images", json!({ "style": "Flat", "images": [image("../crow.svg")] })),
            S::call(
                "plan_images",
                json!({ "style": "Flat", "images": [image("/art/crow.png"), image("art/crow.png")] }),
            ),
        ]
        .into_iter();
        let set = plan("p", "Crows please", &spec(), "empty", &mut |m, _| {
            said.push(format!("{m:?}"));
            Ok(replies.next().unwrap())
        })
        .unwrap()
        .unwrap();
        assert!(said[0].contains("0. Crows: Crows fly") && said[1].contains("inside the project"));
        assert_eq!(set.items.len(), 1, "listed twice");
        let a = &set.items[0];
        assert_eq!((a.path.as_str(), a.width, a.used_by.clone()), ("art/crow.png", 2048, vec![0]));
    }

    #[test]
    fn no_images_is_an_answer() {
        let none = || Ok(S::call("plan_images", json!({ "style": "", "images": [] })));
        assert_eq!(plan("p", "Fix it", &spec(), "", &mut |_, _| none()).unwrap(), None);
    }
}
