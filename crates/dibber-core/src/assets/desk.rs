//! Images an agent asks for while it works: a new one the plan missed, or one
//! that doesn't work where it's used. The agent only leaves a note here; the
//! orchestrator turns the notes into an asset ticket once the agent hands in
//! its work. The notes are a file, so a run that is cut off loses nothing.

use std::collections::BTreeMap;
use std::path::PathBuf;

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use super::ledger::{Asset, BasedOn, MAX_ROUNDS, Series, State};
use super::picture;
use crate::tools::{Tool, ToolCtx, ToolResult, arg_opt_u64, arg_str};

/// One image an agent asked for.
#[derive(Serialize, Deserialize, Clone, PartialEq, Debug)]
pub struct Asked {
    pub asset: Asset,
    /// Sent back: the asset ticket that made it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub from: Option<String>,
}

/// What a ticket's agent may ask for.
#[derive(Clone, Default)]
pub struct Desk {
    /// Where the notes go.
    pub file: PathBuf,
    /// Images that asset tickets make or made: path, ticket, and is it merged.
    pub known: BTreeMap<String, (String, Asset, bool)>,
    /// Finished images that stay as they are for now, and why.
    pub settled: BTreeMap<String, String>,
}

impl Desk {
    pub fn asked(&self) -> Result<Vec<Asked>> {
        match std::fs::read(&self.file) {
            Ok(b) => serde_json::from_slice(&b).with_context(|| format!("reading {}", self.file.display())),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(vec![]),
            Err(e) => Err(e).with_context(|| format!("reading {}", self.file.display())),
        }
    }

    fn note(&self, one: Asked) -> Result<()> {
        let mut all = self.asked()?;
        all.retain(|a| a.asset.path != one.asset.path);
        all.push(one);
        if let Some(dir) = self.file.parent() {
            std::fs::create_dir_all(dir)?;
        }
        let tmp = self.file.with_extension("tmp");
        std::fs::write(&tmp, serde_json::to_vec_pretty(&all)?)?;
        std::fs::rename(&tmp, &self.file)?;
        Ok(())
    }
}

impl Desk {
    /// The sets a new image can join.
    fn series(&self) -> Vec<&Series> {
        let mut all: Vec<&Series> = self.known.values().filter_map(|(_, a, _)| a.series.as_ref()).collect();
        all.sort_by_key(|s| s.name.to_lowercase());
        all.dedup_by(|a, b| a.is(&b.name));
        all
    }

    /// The merged images that can still be corrected.
    pub fn correctable(&self) -> impl Iterator<Item = &Asset> {
        let open = |a: &Asset| a.state == State::Accepted && a.round < MAX_ROUNDS;
        let images = self.known.iter().filter(|(path, _)| !self.settled.contains_key(*path));
        images.filter(move |(_, (_, a, merged))| *merged && open(a)).map(|(_, (_, a, _))| a)
    }

    /// The files that are placeholders for now, for the coder and the reviewer.
    /// Without this a reviewer blocks on the grey box, and the coder can't fix it.
    pub fn placeholders(&self) -> Option<String> {
        let mut list = String::new();
        for (path, (ticket, a, merged)) in &self.known {
            if !merged {
                list.push_str(&format!("- `{path}`: {ticket} makes the real one\n"));
            } else if a.state != State::Accepted {
                list.push_str(&format!("- `{path}`: the product manager chose to keep the placeholder\n"));
            }
        }
        (!list.is_empty()).then(|| {
            format!(
                "These image files are placeholders of the right size, on purpose, whatever the ticket says about \
                 placeholder art: each a box in its own colour with a grid. Dibber puts the real image at the same path, \
                 with no change to the code. So such a box is never a problem to fix, block on or escalate. Check \
                 that the code loads the file and shows it in the right place and size. The squares of the grid are \
                 {} pixels wide in the file: on a screenshot they show whether an image is stretched, cut or far too \
                 large.\n\n{list}",
                picture::GRID
            )
        })
    }

    /// Ask for a correction of a merged image. Err says why it can't be.
    pub fn send_back(&self, path: &str, problem: &str, change: &str, new_prompt: Option<&str>) -> Result<()> {
        let Some((ticket, asset, merged)) = self.known.get(path) else {
            bail!("`{path}` isn't an image Dibber made, so it can't be sent back.");
        };
        if !merged {
            bail!(
                "`{path}` is still a placeholder. {ticket} makes the real one later, so there's nothing to correct yet."
            );
        }
        if let Some(why) = self.settled.get(path) {
            bail!("`{path}` stays as it is. {why} Carry on with it.");
        }
        if asset.state != State::Accepted {
            bail!("The product manager chose to keep the placeholder at `{path}`.");
        }
        if asset.round >= MAX_ROUNDS {
            bail!("`{path}` was corrected {MAX_ROUNDS} times already. Say what's wrong in your notes instead.");
        }
        let mut asset = asset.clone();
        asset.fix(problem, change, new_prompt);
        self.note(Asked { asset, from: Some(ticket.clone()) })
    }
}

fn path_arg(args: &Value) -> Result<String> {
    Ok(arg_str(args, "path")?.trim().trim_start_matches("./").replace('\\', "/"))
}

/// The coder's `request_asset`: an image the plan missed.
pub struct RequestAsset(pub Desk);
impl Tool for RequestAsset {
    fn name(&self) -> &str {
        "request_asset"
    }
    fn description(&self) -> &str {
        "Ask for an image file this ticket needs and the project doesn't have. A placeholder of the right size is put \
         at the path now, so you can build against it; an image model makes the real one after this ticket. Only for \
         pictures: draw simple shapes, icons and gradients in code. One still image each, no sprite sheets."
    }
    fn parameters(&self) -> Value {
        let mut all = json!({"type":"object","properties":{
            "path":{"type":"string","description":"Where it goes, e.g. a .png beside the project's other images."},
            "width":{"type":"integer"},"height":{"type":"integer"},
            "transparent":{"type":"boolean","description":"True for things drawn over a background."},
            "repeats":{"type":"boolean","description":"True for a surface you lay side by side with itself: its edges will match."},
            "prompt":{"type":"string","description":"What it shows, in one or two sentences. The project's art style is added to it."},
            "based_on":{"type":"string","description":"Only for the same character or object in another state: the path of the generated image it is a changed version of."},
            "change":{"type":"string","description":"With based_on: what is different, as an instruction."}
        },"required":["path","width","height","transparent","prompt"]});
        let sets: Vec<&str> = self.0.series().iter().map(|s| s.name.as_str()).collect();
        if !sets.is_empty() {
            all["properties"]["series"] = json!({"type":"string","enum":sets,"description":
                "The set it joins, when it is one more of them. Then `prompt` names only its subject."});
        }
        all
    }
    fn run(&self, args: Value, ctx: &ToolCtx) -> Result<ToolResult> {
        let path = path_arg(&args)?;
        let to = ctx.resolve(&path)?;
        if let Some((ticket, ..)) = self.0.known.get(&path) {
            bail!("`{path}` is one of the images {ticket} makes. Use it from its path as it is.");
        }
        if to.exists() && !self.0.asked()?.iter().any(|a| a.asset.path == path) {
            bail!("`{path}` exists already. Use it, or pick another path.");
        }
        let side = |key: &str| arg_opt_u64(&args, key).with_context(|| format!("missing number '{key}'"));
        let clear = args.get("transparent").and_then(Value::as_bool).unwrap_or(false);
        let (w, h) = (side("width")?.min(9999) as u32, side("height")?.min(9999) as u32);
        let mut asset = Asset::new(&path, w, h, clear, &arg_str(&args, "prompt")?).map_err(anyhow::Error::msg)?;
        asset.repeats = !clear && args.get("repeats").and_then(Value::as_bool).unwrap_or(false);
        if let Some(on) = args.get("based_on").and_then(Value::as_str).map(str::trim).filter(|s| !s.is_empty()) {
            let on = on.trim_start_matches("./").replace('\\', "/");
            if !self.0.known.get(&on).is_some_and(|(_, a, merged)| *merged && a.state == State::Accepted) {
                bail!(
                    "`{on}` isn't a finished image Dibber made, so nothing can be based on it. Leave `based_on` out."
                );
            }
            asset.based_on = Some(BasedOn { path: on, change: arg_str(&args, "change")?, file: None });
        }
        if let Some(name) = args.get("series").and_then(Value::as_str).filter(|s| !s.trim().is_empty()) {
            let known = self.0.series().into_iter().find(|s| s.is(name)).cloned();
            asset.series = Some(known.with_context(|| format!("there is no set `{name}`. Leave `series` out."))?);
        }
        let png = picture::placeholder(&asset.path, asset.width, asset.height, clear)?;
        if let Some(dir) = to.parent() {
            std::fs::create_dir_all(dir)?;
        }
        std::fs::write(&to, picture::encode(&png, &to)?)?;
        let size = asset.size();
        self.0.note(Asked { asset, from: None })?;
        Ok(ToolResult::Output(format!(
            "A placeholder is at `{path}`, {size}. The real image replaces it after this ticket."
        )))
    }
}

/// `send_back_asset`, for the coder and the reviewer: an image that looked
/// fine alone but doesn't work on the page.
pub struct SendBackAsset(pub Desk);
impl Tool for SendBackAsset {
    fn name(&self) -> &str {
        "send_back_asset"
    }
    fn description(&self) -> &str {
        "Send back a generated image that doesn't work where it's used, after you saw it on the page with check_page: \
         unreadable at its size, cut off, clashing with what's around it. It is corrected after this ticket, so carry \
         on with the image as it is, and don't block the ticket on it. Not for matters of taste, nor for how it is \
         drawn: the product manager approved it."
    }
    fn parameters(&self) -> Value {
        json!({"type":"object","properties":{
            "path":{"type":"string"},
            "problem":{"type":"string","description":"What is wrong on the page."},
            "change":{"type":"string","description":"The one thing to change in the image."},
            "new_prompt":{"type":"string","description":"Only when it has to be drawn again from nothing: the whole new description."}
        },"required":["path","problem","change"]})
    }
    fn run(&self, args: Value, _: &ToolCtx) -> Result<ToolResult> {
        let path = path_arg(&args)?;
        let new_prompt = args.get("new_prompt").and_then(Value::as_str);
        self.0.send_back(&path, &arg_str(&args, "problem")?, &arg_str(&args, "change")?, new_prompt)?;
        Ok(ToolResult::Output(format!("`{path}` will be corrected after this ticket. Carry on with it as it is.")))
    }
}

#[cfg(test)]
mod tests {
    use super::super::ledger::How;
    use super::super::ledger::tests::asset;
    use super::*;

    fn desk(name: &str) -> (Desk, ToolCtx) {
        let root = std::env::temp_dir().join(format!("dibber-desk-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        let known = |state, round, merged| {
            let mut a = asset("x.png");
            (a.state, a.round, a.best) = (state, round, Some("0-r1-0".into()));
            ("T-9".to_string(), a, merged)
        };
        let desk = Desk {
            file: root.join("notes/asked.json"),
            known: BTreeMap::from([
                ("crow.png".into(), known(State::Accepted, 1, true)),
                ("worn.png".into(), known(State::Accepted, 3, true)),
                ("later.png".into(), known(State::Wanted, 0, false)),
                ("kept.png".into(), known(State::Accepted, 0, true)),
            ]),
            settled: BTreeMap::from([("kept.png".into(), "T-10 was turned down.".into())]),
        };
        (desk, ToolCtx::new(root, vec![]))
    }

    #[test]
    fn a_request_leaves_a_placeholder_and_a_note() {
        let (d, ctx) = desk("new");
        let ask = |path: &str, w: u32| {
            let args = json!({"path": path, "width": w, "height": 32, "transparent": true, "prompt": "A gem"});
            RequestAsset(d.clone()).run(args, &ctx)
        };
        ask("art/gem.png", 48).unwrap();
        ask("art/gem.png", 64).unwrap(); // changed its mind: still one image
        let asked = d.asked().unwrap();
        assert_eq!((asked.len(), asked[0].asset.width), (1, 64));
        let variant = |on: &str| {
            let args = json!({"path": "sad.png", "width": 32, "height": 32, "transparent": true, "prompt": "A sad crow",
                              "based_on": on, "change": "Make it sad"});
            RequestAsset(d.clone()).run(args, &ctx)
        };
        assert!(variant("later.png").is_err() && variant("crow.png").is_ok());
        assert_eq!(d.asked().unwrap()[1].asset.based_on.as_ref().unwrap().change, "Make it sad");
        let png = std::fs::read(ctx.root.join("art/gem.png")).unwrap();
        assert_eq!(png, picture::placeholder("art/gem.png", 64, 32, true).unwrap());
        std::fs::write(ctx.root.join("mine.png"), "x").unwrap();
        for bad in ["crow.png", "mine.png", "../out.png", "notes.txt"] {
            assert!(ask(bad, 32).is_err(), "{bad}");
        }
        std::fs::remove_dir_all(&ctx.root).unwrap();
    }

    #[test]
    fn agents_are_told_which_files_are_placeholders() {
        let (mut d, _) = desk("standing");
        assert_eq!(d.correctable().count(), 1, "not the worn, the later or the kept one");
        let kept = d.send_back("kept.png", "dry", "green", None).unwrap_err().to_string();
        assert!(kept.contains("T-10 was turned down") && d.asked().unwrap().is_empty(), "{kept}");
        let said = d.placeholders().unwrap();
        assert!(said.contains("- `later.png`: T-9 makes") && !said.contains("crow.png"), "{said}");
        d.known.remove("later.png");
        assert_eq!(d.placeholders(), None);
    }

    #[test]
    fn an_image_goes_back_within_the_same_limit() {
        let (d, ctx) = desk("back");
        let send = |path: &str| {
            SendBackAsset(d.clone())
                .run(json!({"path": path, "problem": "Too dark on the sky", "change": "Make it lighter"}), &ctx)
        };
        send("crow.png").unwrap();
        let a = d.asked().unwrap().remove(0);
        assert_eq!((a.from.as_deref(), a.asset.round, a.asset.state), (Some("T-9"), 1, State::Wanted));
        assert_eq!(a.asset.change.as_ref().unwrap().how, How::Edit);
        assert_eq!(a.asset.looks.last().unwrap().defect, "Too dark on the sky");
        assert!(send("worn.png").err().unwrap().to_string().contains("3 times already"));
        assert!(send("later.png").err().unwrap().to_string().contains("still a placeholder"));
        assert!(send("other.png").is_err());
        std::fs::remove_dir_all(&ctx.root).unwrap();
    }
}
