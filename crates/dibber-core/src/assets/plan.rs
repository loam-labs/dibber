//! Which images does a request need? A short model step of its own, right
//! after the refiner proposed the tickets and before you approve them. As
//! part of the refiner's prompt it went wrong; alone it works.

use serde::Deserialize;
use serde_json::{Value, json};

use super::ledger::{Asset, AssetSet, BasedOn, Needed, Series};
use crate::llm::{ChatResponse, Msg, ToolSpec};
use crate::workflow::{Outcome, SpecProposal};

/// More than this is a sign of a model listing variations.
const MAX_IMAGES: usize = 20;

/// One call to the chat model, waiting for its turn and retrying as usual.
pub type AskModel<'a> = dyn FnMut(&[Msg], &[ToolSpec]) -> Result<ChatResponse, Box<Outcome>> + 'a;

#[derive(Deserialize)]
struct Plan {
    #[serde(default)]
    style: String,
    #[serde(default)]
    series: Vec<PlannedSeries>,
    #[serde(default)]
    images: Vec<Planned>,
}

#[derive(Deserialize)]
struct PlannedSeries {
    name: String,
    design: String,
    #[serde(default)]
    framed: bool,
    /// The paths of its images. Asked for here, not on each image: there, the
    /// model put the wizard and the monster among the spell icons.
    images: Vec<String>,
}

#[derive(Deserialize)]
struct Planned {
    path: String,
    width: u32,
    height: u32,
    #[serde(default)]
    transparent: bool,
    #[serde(default)]
    repeats: bool,
    prompt: String,
    #[serde(default)]
    needed: Needed,
    #[serde(default)]
    used_by: Vec<usize>,
    #[serde(default)]
    based_on: String,
    #[serde(default)]
    change: String,
}

fn tool() -> ToolSpec {
    ToolSpec {
        name: "plan_images".into(),
        description: "List every image file the work needs. An empty list is a fine answer.".into(),
        parameters: json!({
            "type": "object",
            "required": ["style", "series", "images"],
            "properties": {
                "style": { "type": "string", "description": "The one look all images share" },
                "series": { "type": "array", "description": "Every set of images that are seen together, such as a row of icons. Empty when there is none", "items": {
                    "type": "object",
                    "required": ["name", "design", "framed", "images"],
                    "properties": {
                        "name": { "type": "string", "description": "Such as: Spell icons" },
                        "design": { "type": "string", "description": "The frame, view and size every image of the set shares" },
                        "framed": { "type": "boolean", "description": "True when every image sits on the same tile, badge or frame" },
                        "images": { "type": "array", "items": { "type": "string" }, "description": "The paths of its images, and no others" }
                    }
                } },
                "images": { "type": "array", "items": {
                    "type": "object",
                    "required": ["path", "width", "height", "transparent", "needed", "used_by", "prompt"],
                    "properties": {
                        "path": { "type": "string" },
                        "width": { "type": "integer" },
                        "height": { "type": "integer" },
                        "transparent": { "type": "boolean" },
                        "repeats": { "type": "boolean", "description": "True for a surface that code lays side by side with itself, such as grass or paper" },
                        "needed": { "type": "string", "enum": ["before_code", "placeholder_ok"] },
                        "used_by": { "type": "array", "items": { "type": "integer" } },
                        "prompt": { "type": "string" },
                        "based_on": { "type": "string", "description": "Only for a variant: the path of the image it is a changed version of" },
                        "change": { "type": "string", "description": "Only for a variant: what is different, as an instruction" }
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
    let mut asked = false;
    for _ in 0..3 {
        let reply = ask(&msgs, &tools)?;
        match reply.tool_calls.first().map(|c| read(&c.arguments, spec.tickets.len(), project)) {
            // Once: only the model can tell whether they are one.
            Some(Ok(set)) if !asked && loose_series(&set.items).is_some() => {
                asked = true;
                let paths = loose_series(&set.items).unwrap_or_default().join(", ");
                wrong = format!(
                    "these images have one size and one folder, but no set: {paths}. If people see them side by side, \
                     list them in `series` with the design they share. If they don't belong together, leave it"
                );
            }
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
fn read(arguments: &str, tickets: usize, project: &str) -> Result<AssetSet, String> {
    let v: Value = serde_json::from_str(arguments).map_err(|e| format!("the arguments are not JSON: {e}"))?;
    let plan: Plan = serde_json::from_value(v).map_err(|e| format!("{e}"))?;
    if plan.images.len() > MAX_IMAGES {
        return Err(format!("{} images is too many; list the {MAX_IMAGES} that matter most", plan.images.len()));
    }
    let mut items: Vec<Asset> = vec![];
    for p in plan.images {
        let mut asset = Asset::new(&p.path, p.width, p.height, p.transparent, &p.prompt)?;
        if items.iter().any(|a| a.path == asset.path) {
            continue;
        }
        asset.needed = p.needed;
        asset.repeats = p.repeats && !p.transparent;
        asset.used_by = p.used_by.into_iter().filter(|i| *i < tickets).collect();
        let (path, change) = (p.based_on.trim().trim_start_matches('/'), p.change.trim());
        if !path.is_empty() && path != asset.path && still_shows(&asset, path) {
            if change.is_empty() {
                return Err(format!("`{}` is based on `{path}`, so say in `change` what is different", asset.path));
            }
            asset.based_on = Some(BasedOn { path: path.to_string(), change: change.to_string(), file: None });
        }
        items.push(asset);
    }
    let known = |p: &str| items.iter().any(|a| a.path == p) || project.contains(&format!("`{p}`"));
    if let Some((a, b)) = items.iter().find_map(|a| a.based_on.as_ref().filter(|b| !known(&b.path)).map(|b| (a, b))) {
        return Err(format!("`{}` is based on `{}`, which isn't in the plan. Plan that image too", a.path, b.path));
    }
    settle_series(&mut items, &plan.series)?;
    settle_variants(&mut items);
    Ok(AssetSet { style: plan.style.trim().to_string(), items, ..Default::default() })
}

/// Does a variant still say what it is a variant of? "A dizzy crow" on
/// `crow.png` does. A slime based on `wizard.png` is another character, however
/// the change is worded, and is drawn from its own description.
fn still_shows(a: &Asset, base: &str) -> bool {
    let file = base.rsplit('/').next().unwrap_or(base).to_lowercase();
    let name = file.rsplit_once('.').map_or(file.as_str(), |(stem, _)| stem);
    let said = format!("{} {}", a.path, a.prompt).to_lowercase();
    name.split(|c: char| !c.is_alphanumeric()).any(|w| w.len() > 2 && said.contains(w))
}

/// Images that look like a series the plan forgot to name: one folder, one
/// size. The same request gave a designed set of icons once, and none the next time.
fn loose_series(items: &[Asset]) -> Option<Vec<String>> {
    let folder = |a: &Asset| a.path.rsplit_once('/').map(|(dir, _)| dir.to_string());
    let loose = |a: &&Asset| a.series.is_none() && a.based_on.is_none();
    items.iter().filter(loose).find_map(|a| {
        let alike = items.iter().filter(loose).filter(|b| folder(b) == folder(a) && b.size() == a.size());
        let paths: Vec<String> = alike.map(|b| b.path.clone()).collect();
        (paths.len() >= 3).then_some(paths)
    })
}

/// Give every member of a series its design. On a tile they have one size: a
/// frame that is square on one and tall on another is not the same frame. Loose
/// ones may differ: a boss came out as small as a slime.
fn settle_series(items: &mut [Asset], series: &[PlannedSeries]) -> Result<(), String> {
    for s in series {
        let (name, design) = (s.name.trim(), s.design.split_whitespace().collect::<Vec<_>>().join(" "));
        if name.is_empty() || design.is_empty() {
            continue;
        }
        let ours = |a: &Asset| s.images.iter().any(|p| p.trim().trim_start_matches('/') == a.path);
        let mut first: Option<(String, String)> = None;
        for a in items.iter_mut().filter(|a| ours(a)) {
            match first.as_ref().filter(|_| s.framed) {
                Some((path, size)) if *size != a.size() => {
                    return Err(format!(
                        "`{}` is {} and `{path}` is {size}, so they can't both be in the set {name}. Give them one \
                         size, or leave out the one that isn't really part of it",
                        a.path,
                        a.size()
                    ));
                }
                Some(_) => {}
                None => first = first.or(Some((a.path.clone(), a.size()))),
            }
            if s.framed {
                // It starts from the set's tile. Icons based on the towers they
                // stand for came out as bare towers.
                a.based_on = None;
            }
            a.series = Some(Series { name: name.to_string(), design: design.clone(), framed: s.framed, file: None });
            // A tile has rounded corners, and the plan forgot them once: white
            // corners on a dark page.
            a.transparent |= s.framed && a.path.to_lowercase().ends_with(".png");
        }
        // Another state or two of one member are variants. A whole set "based
        // on" the fireball isn't: those are other spells, and an edited
        // fireball keeps showing through.
        let bases: Vec<String> = items.iter().filter(|a| ours(a)).map(|a| a.path.clone()).collect();
        for base in bases {
            let from = |a: &Asset| a.based_on.as_ref().is_some_and(|b| b.path == base);
            if items.iter().filter(|a| ours(a) && from(a)).count() >= 3 {
                items.iter_mut().filter(|a| ours(a) && from(a)).for_each(|a| a.based_on = None);
            }
        }
    }
    Ok(())
}

/// A variant and its base are made by the same ticket, and nothing is a
/// variant of a variant: each edit moves a little further from the original.
fn settle_variants(items: &mut [Asset]) {
    let on: Vec<Option<String>> = items.iter().map(|a| a.based_on.as_ref().map(|b| b.path.clone())).collect();
    let find = |path: &str, items: &[Asset]| items.iter().position(|a| a.path == path);
    for i in 0..items.len() {
        let Some(first) = &on[i] else { continue };
        let Some(b) = find(first, items) else { continue }; // an image from before
        if on[b].is_some() {
            items[i].based_on = None;
        } else if [items[i].needed, items[b].needed].contains(&Needed::BeforeCode) {
            (items[i].needed, items[b].needed) = (Needed::BeforeCode, Needed::BeforeCode);
        }
    }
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
    fn what_sits_on_a_tile_has_clear_corners() {
        let made = |framed: bool| {
            let mut items = ["a.png", "b.png", "c.jpg"].map(|p| Asset::new(p, 64, 64, false, "A spell").unwrap());
            let images = items.iter().map(|a| a.path.clone()).collect();
            let set = PlannedSeries { name: "Spells".into(), design: "A tile".into(), framed, images };
            settle_series(&mut items, &[set]).unwrap();
            items.map(|a| a.transparent)
        };
        assert_eq!(made(true), [true, true, false], "a .jpg can't");
        assert_eq!(made(false), [false; 3]);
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
    fn variants_stay_with_the_image_they_start_from() {
        let plan = |change: &str| {
            let mut dizzy = image("dizzy.png");
            (dizzy["based_on"], dizzy["change"]) = (json!("/crow.png"), json!(change));
            let (mut crow, mut dizzier) = (image("crow.png"), image("dizzier.png"));
            crow["needed"] = json!("placeholder_ok");
            (dizzier["based_on"], dizzier["change"]) = (json!("dizzy.png"), json!("More stars"));
            read(&json!({ "style": "Flat", "images": [dizzy, crow, dizzier] }).to_string(), 1, "")
        };
        assert!(plan("").unwrap_err().contains("say in `change`"));
        let set = plan("Add stars").unwrap();
        assert_eq!(set.items[0].based_on.as_ref().unwrap().path, "crow.png");
        let slime = Asset::new("art/slime.png", 32, 32, true, "A green slime with big eyes").unwrap();
        assert!(!still_shows(&slime, "art/wizard.png"), "another character");
        assert!(still_shows(&slime, "art/slime-idle.png"));
        assert_eq!(set.items[1].needed, Needed::BeforeCode, "one ticket makes both");
        assert_eq!(set.items[2].based_on, None, "no variants of variants");
    }

    #[test]
    fn a_series_gives_its_design_to_every_member() {
        let plan_as = |framed: bool, members: Value, tall: u32| {
            let mut crow = image("crow.png");
            crow["height"] = json!(tall);
            let series =
                json!([{ "name": "Spell icons", "design": "A round\n tile", "framed": framed, "images": members }]);
            let images = [image("fire.png"), image("ice.png"), crow];
            read(&json!({ "style": "Flat", "series": series, "images": images }).to_string(), 1, "")
        };
        let plan = |members: Value, tall: u32| plan_as(true, members, tall);
        let all = || json!(["fire.png", "ice.png", "crow.png"]);
        let loose = plan_as(false, all(), 90).unwrap();
        assert!(loose.items.iter().all(|a| a.series.is_some()), "a boss may be larger than a slime");
        let wrong = plan(all(), 90).unwrap_err();
        assert!(wrong.contains("`crow.png` is 2048x90") && wrong.contains("one size"), "{wrong}");
        let set = plan(json!(["/fire.png", "ice.png"]), 90).unwrap();
        assert_eq!(set.series().iter().map(|s| s.design.as_str()).collect::<Vec<_>>(), ["A round tile"]);
        assert_eq!((set.items[1].series.is_some(), set.items[2].series.is_some()), (true, false));
        let ask = |i: usize| set.items[i].ask("Flat", "T-001", i, 0);
        assert!(ask(0).prompt.starts_with("A round tile. A crow. Flat. "), "{}", ask(0).prompt);
        assert_eq!(ask(0).seed, set.items[1].ask("Flat", "T-009", 7, 0).seed, "the same frame, also next month");
        let second = set.items[0].ask("Flat", "T-001", 0, 1);
        assert_eq!(second.seed, ask(0).seed, "other words, not another frame");
        assert_ne!(second.prompt, ask(0).prompt);
        assert_ne!(ask(0).seed, ask(2).seed);
        assert!(set.render().contains("Spell icons, all drawn like this: A round tile"));
    }

    #[test]
    fn a_set_is_not_made_of_variants_of_its_first_member() {
        let bases = |n: usize| {
            let mut images = vec![image("fire.png")];
            for other in ["ice.png", "wind.png", "heal.png"].iter().take(n) {
                let mut a = image(other);
                a["prompt"] = json!("Not a fire");
                (a["based_on"], a["change"]) = (json!("fire.png"), json!("Turn it into something else"));
                images.push(a);
            }
            let all = json!([{ "name": "Spells", "design": "Tile", "images": ["fire.png", "ice.png", "wind.png", "heal.png"] }]);
            let set = read(&json!({ "style": "Flat", "series": all, "images": images }).to_string(), 1, "").unwrap();
            set.items.iter().filter(|a| a.based_on.is_some()).count()
        };
        assert_eq!((bases(2), bases(3)), (2, 0));
    }

    #[test]
    fn an_icon_with_the_sets_tile_is_not_a_changed_tower() {
        let mut icon = image("icon.png");
        icon["prompt"] = json!("A tower on a tile");
        (icon["based_on"], icon["change"]) = (json!("tower.png"), json!("On a tile"));
        let from = |framed: bool| {
            let all = json!([{ "name": "Icons", "design": "Tile", "framed": framed, "images": ["icon.png", "b.png"] }]);
            let images = [image("tower.png"), icon.clone(), image("b.png")];
            let set = read(&json!({ "style": "Flat", "series": all, "images": images }).to_string(), 1, "").unwrap();
            set.items.iter().find(|a| a.path == "icon.png").unwrap().based_on.is_some()
        };
        assert_eq!((from(true), from(false)), (false, true));
    }

    #[test]
    fn a_forgotten_set_or_original_is_asked_for() {
        let icons = |series: Value| {
            let images = ["fire.png", "ice.png", "heal.png"].map(image);
            S::call("plan_images", json!({ "style": "Flat", "series": series, "images": images }))
        };
        let run = |replies: Vec<ChatResponse>| {
            let (mut said, mut replies) = (vec![], replies.into_iter());
            let set = plan("p", "Spells", &spec(), "", &mut |m, _| {
                said.push(format!("{m:?}"));
                Ok(replies.next().unwrap())
            });
            (said, set.unwrap().unwrap())
        };
        let all = json!([{ "name": "Spells", "design": "A tile", "images": ["fire.png", "ice.png", "heal.png"] }]);
        let (said, set) = run(vec![icons(json!([])), icons(all)]);
        assert!(said[1].contains("fire.png, ice.png, heal.png"), "{}", said[1]);
        assert_eq!(set.series().len(), 1);
        let (said, set) = run(vec![icons(json!([])), icons(json!([]))]);
        assert_eq!((said.len(), set.series().len()), (2, 0), "asked once, and no is an answer");

        let mut dizzy = image("dizzy.png");
        (dizzy["based_on"], dizzy["change"]) = (json!("crow.png"), json!("Add stars"));
        let plan = json!({ "style": "Flat", "images": [dizzy] }).to_string();
        assert!(read(&plan, 1, "").unwrap_err().contains("Plan that image too"));
        assert!(read(&plan, 1, "- `crow.png` 32x32: A crow").is_ok(), "an earlier ticket made it");
    }

    #[test]
    fn no_images_is_an_answer() {
        let none = || Ok(S::call("plan_images", json!({ "style": "", "images": [] })));
        assert_eq!(plan("p", "Fix it", &spec(), "", &mut |_, _| none()).unwrap(), None);
    }
}
