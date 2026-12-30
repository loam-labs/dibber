//! The look a project's images share. You pick it from pictures, before the
//! rest is made: the main image is drawn in a few looks, first thing after
//! you approve the spec. What you pick becomes the project's art guide, an
//! Agent Skill in the repo, and every later image follows it.

use serde::{Deserialize, Serialize};
use serde_json::json;

use super::ledger::{Asset, AssetSet, Look, Needed, Series, State, Verdict};
use super::plan::AskModel;
use crate::escalation::{Choice, Escalation};
use crate::llm::{Msg, ToolSpec};
use crate::ticket::Status;
use crate::workflow::Outcome;

/// Looks on one card. More take longer to draw than to choose from.
const MAX_LOOKS: usize = 3;
/// The card's way to ask for new ones.
pub const OTHER_LOOKS: &str = "Show me other looks";
/// The art guide's folder under `.agents/skills/`.
pub const GUIDE: &str = "art-style";
const STYLE_HEADING: &str = "## Style";
const SETS_HEADING: &str = "## Sets";
/// Images of one series on a look: one says how it is drawn, but only a few
/// together show whether they look like a set.
const SHOWN_OF_A_SERIES: usize = 3;

/// Looks to choose from.
#[derive(Serialize, Deserialize, Clone, PartialEq, Debug, Default)]
pub struct Samples {
    pub options: Vec<StyleOption>,
    /// The images drawn in every look, by path. The main one comes first.
    pub shows: Vec<String>,
    /// The option you picked.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub picked: Option<usize>,
    /// Counts the times you asked for other looks, so nothing is drawn twice.
    #[serde(default)]
    pub round: u32,
    /// You want other looks, and this is what you said.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub note: Option<String>,
}

#[derive(Serialize, Deserialize, Clone, PartialEq, Debug, Default)]
pub struct StyleOption {
    /// What the card calls it.
    pub name: String,
    /// The words that go to the image model.
    pub style: String,
    /// The samples, in the order of `Samples::shows`; None = it didn't work
    /// out. File names like `Asset::made`. Empty = not drawn yet.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub made: Vec<Option<String>>,
}

impl StyleOption {
    pub fn drawn(&self) -> bool {
        self.made.iter().any(Option::is_some)
    }
}

impl Samples {
    /// The card that shows them.
    pub fn card(&self) -> Escalation {
        let mut options: Vec<Choice> = self
            .options
            .iter()
            .filter(|o| o.drawn())
            .map(|o| Choice::new(&o.name, &o.style, Some(Status::Todo)))
            .collect();
        options.push(Choice::new(OTHER_LOOKS, "Say what to change in the note", Some(Status::Review)));
        Escalation::system(
            "Here are the first images in a few looks. Nothing else is drawn until you pick one. If you like a look \
             but want one of its images changed, pick it and say so in the note.",
            "Which look should all images have?",
            options,
        )
    }
}

impl AssetSet {
    /// The looks that wait to be drawn or picked.
    pub fn choosing(&self) -> Option<&Samples> {
        self.samples.as_ref().filter(|s| s.picked.is_none() && self.items.iter().any(|a| a.state == State::Wanted))
    }

    /// Your answer to the card with the looks. `label` is None when you left
    /// the choice to Dibber. False = this wasn't about the looks.
    pub fn answer_looks(&mut self, label: Option<&str>, note: &str) -> bool {
        let Some(s) = self.choosing().filter(|s| s.options.iter().any(StyleOption::drawn)) else { return false };
        let picked = match label {
            Some(OTHER_LOOKS) => None,
            None if !note.trim().is_empty() => None,
            None => s.options.iter().position(StyleOption::drawn),
            Some(l) => match s.options.iter().position(|o| o.name == l) {
                Some(i) => Some(i),
                None => return false,
            },
        };
        match picked {
            Some(i) => self.pick(i, note),
            None => self.samples.as_mut().expect("choosing").note = Some(note.trim().to_string()),
        }
        true
    }

    /// The picked look is the style of all images, and its samples are done:
    /// you have seen them. What you say with it changes the samples it names,
    /// or all of them when it names none.
    fn pick(&mut self, i: usize, note: &str) {
        let Some(s) = &mut self.samples else { return };
        s.picked = Some(i);
        let option = &s.options[i];
        self.style = option.style.clone();
        for (path, made) in s.shows.iter().zip(&option.made) {
            let Some(a) = self.items.iter_mut().find(|a| a.path == *path && made.is_some()) else { continue };
            a.looks.push(Look {
                number: a.next_look(),
                verdict: Verdict::Accept,
                saw: format!("You picked the look “{}”", option.name),
                defect: String::new(),
                image: made.clone(),
            });
            (a.best, a.state) = (made.clone(), State::Accepted);
        }
        if note.trim().is_empty() {
            return;
        }
        let shown = |a: &Asset| s.shows.contains(&a.path) && a.state == State::Accepted;
        let named = self.items.iter().any(|a| shown(a) && a.is_named_in(note));
        for a in self.items.iter_mut().filter(|a| shown(a) && (!named || a.is_named_in(note))) {
            a.send_back(note);
        }
    }
}

#[derive(Deserialize)]
struct Offer {
    main_image: String,
    looks: Vec<Offered>,
    #[serde(default)]
    series: Vec<Redesign>,
}

#[derive(Deserialize)]
struct Redesign {
    name: String,
    design: String,
    #[serde(default)]
    framed: bool,
}

#[derive(Deserialize)]
struct Offered {
    name: String,
    style: String,
}

fn tool() -> ToolSpec {
    ToolSpec {
        name: "offer_looks".into(),
        description: "The looks the product manager chooses from.".into(),
        parameters: json!({
            "type": "object",
            "required": ["main_image", "looks"],
            "properties": {
                "main_image": { "type": "string", "description": "The path of the image that shows a look best" },
                "looks": { "type": "array", "items": {
                    "type": "object",
                    "required": ["name", "style"],
                    "properties": {
                        "name": { "type": "string", "description": "Two to four words" },
                        "style": { "type": "string", "description": "The whole look, for the image model" }
                    }
                } },
                "series": { "type": "array", "description": "Only when they want a set laid out differently: its new design", "items": {
                    "type": "object",
                    "required": ["name", "design"],
                    "properties": { "name": { "type": "string" }, "design": { "type": "string" },
                        "framed": { "type": "boolean", "description": "Every image sits on the same tile, badge or frame" } }
                } }
            }
        }),
    }
}

/// Write the looks to choose from, for a new plan or because you asked for
/// others. `references` are pictures you named as inspiration. Err = there are
/// none; the plan's own style still stands.
pub fn offer(
    set: &mut AssetSet,
    prompt: &str,
    request: &str,
    references: Vec<Vec<u8>>,
    ask: &mut AskModel,
) -> Result<(), Box<Outcome>> {
    // A variant looks like its base, so it can't show a look of its own.
    let can_show = |a: &&Asset| a.based_on.is_none();
    if !set.items.iter().any(|a| can_show(&a)) {
        return Ok(());
    }
    let mut text =
        format!("# Request\n\n{}\n\n# First idea for the style\n\n{}\n\n# Images\n\n", request.trim(), set.style);
    for a in set.items.iter().filter(can_show) {
        text.push_str(&format!("- `{}`: {}\n", a.path, a.prompt));
    }
    if !set.series().is_empty() {
        text.push_str("\n# Sets among them, and what each shares\n\n");
        set.series().iter().for_each(|s| text.push_str(&format!("- {}: {}\n", s.name, s.design)));
    }
    let before = set.samples.take().unwrap_or_default();
    if let Some(note) = &before.note {
        text.push_str("\n# Looks they didn't want\n\n");
        for o in &before.options {
            text.push_str(&format!("- {}: {}\n", o.name, o.style));
        }
        let note = if note.is_empty() { "Something clearly different." } else { note };
        text.push_str(&format!("\nWhat they said: {note}\n"));
    }
    let request = if references.is_empty() {
        Msg::User(text)
    } else {
        text.push_str(&format!("\n# Reference pictures\n\nThey gave {}, attached here.\n", references.len()));
        Msg::UserImages { text, images: references }
    };
    let mut msgs = vec![Msg::System(prompt.to_string()), request];
    let mut wrong = String::new();
    for _ in 0..2 {
        let reply = ask(&msgs, &[tool()])?;
        let read = reply.tool_calls.first().ok_or("no `offer_looks` call".to_string()).and_then(|c| {
            let o: Offer = serde_json::from_str(&c.arguments).map_err(|e| e.to_string())?;
            let mut options: Vec<StyleOption> = vec![];
            for l in o.looks {
                let (name, style) = (l.name.trim().to_string(), l.style.trim().to_string());
                let known = options.iter().any(|x| x.name.eq_ignore_ascii_case(&name)) || name == OTHER_LOOKS;
                if !name.is_empty() && !style.is_empty() && !known {
                    options.push(StyleOption { name, style, made: vec![] });
                }
            }
            options.truncate(MAX_LOOKS);
            if options.len() < 2 {
                return Err("offer three looks, each with its own name and style".into());
            }
            Ok((o.main_image, options, o.series))
        });
        match read {
            Ok((main, options, redesigned)) => {
                for s in set.items.iter_mut().filter_map(|a| a.series.as_mut()) {
                    let new = redesigned.iter().find(|n| s.is(&n.name) && !n.design.trim().is_empty());
                    if let Some(new) = new.filter(|_| before.note.is_some()) {
                        s.design = new.design.split_whitespace().collect::<Vec<_>>().join(" ");
                        s.framed = new.framed;
                    }
                }
                let shown = |a: &&Asset| can_show(a) && a.path == main.trim().trim_start_matches('/');
                let main = set.items.iter().find(shown).or(set.items.iter().find(can_show)).expect("checked above");
                // A figure and a scene together say more than either alone.
                let other = set.items.iter().filter(can_show).find(|a| a.transparent != main.transparent);
                let mut shows: Vec<String> =
                    [Some(main), other].into_iter().flatten().map(|a| a.path.clone()).collect();
                let of = |s: &Series| {
                    let mine = |a: &&Asset| can_show(a) && a.series.as_ref().is_some_and(|x| x.is(&s.name));
                    set.items.iter().filter(mine).map(|a| a.path.clone()).collect::<Vec<_>>()
                };
                // The first of the biggest ones, as the plan lists them.
                let biggest = set.series().into_iter().map(of).rev().max_by_key(Vec::len).unwrap_or_default();
                let missing = SHOWN_OF_A_SERIES.saturating_sub(biggest.iter().filter(|p| shows.contains(p)).count());
                let more: Vec<String> = biggest.into_iter().filter(|p| !shows.contains(p)).take(missing).collect();
                shows.extend(more);
                for a in set.items.iter_mut().filter(|a| shows.contains(&a.path)) {
                    a.needed = Needed::BeforeCode; // you see it now, so code can have it too
                }
                let round = if before.options.is_empty() { 0 } else { before.round + 1 };
                set.samples = Some(Samples { options, shows, picked: None, round, note: None });
                return Ok(());
            }
            Err(e) => wrong = e,
        }
        msgs.push(Msg::User(format!("That didn't work: {wrong}. Call `offer_looks` again with all looks.")));
    }
    Err(Box::new(Outcome::Failed { error: wrong }))
}

/// The art guide's `SKILL.md`. `palette` is measured on the images you picked.
pub fn guide(name: &str, style: &str, palette: &[String], series: &[&Series]) -> String {
    let mut out = format!(
        "---\nname: {GUIDE}\ndescription: The look of this project's pictures. Read it before adding or styling \
         anything visual.\n---\n\n# Art style: {}\n\nDibber draws every image in this style. Edit it to change the \
         images that come next.\n\n{STYLE_HEADING}\n\n{}\n",
        name.trim(),
        style.trim()
    );
    if !palette.is_empty() {
        out.push_str(&format!("\n## Palette\n\nThe main colours of the first images: {}.\n", palette.join(", ")));
    }
    add_series(&out, series)
}

/// The guide with the series it doesn't list yet. What it says already is yours.
pub fn add_series(guide: &str, series: &[&Series]) -> String {
    let known = read_series(guide);
    let new: String = series
        .iter()
        .filter(|s| !known.iter().any(|k| k.is(&s.name)))
        .map(|s| format!("- **{}**: {}\n", s.name.trim(), s.design.trim()))
        .collect();
    if new.is_empty() {
        return guide.to_string();
    }
    let text = guide.replace("\r\n", "\n");
    match text.split_once(&format!("\n{SETS_HEADING}\n")) {
        Some((before, rest)) => {
            let end = rest.find("\n## ").unwrap_or(rest.len());
            let (sets, after) = rest.split_at(end);
            format!("{before}\n{SETS_HEADING}\n{}\n{new}{after}", sets.trim_end())
        }
        None => format!(
            "{}\n\n{SETS_HEADING}\n\nImages of one set are laid out the same way. A new one follows its line here.\n\n{new}",
            text.trim_end()
        ),
    }
}

/// The series an art guide lists.
pub fn read_series(guide: &str) -> Vec<Series> {
    let sets = guide.lines().skip_while(|l| l.trim_end() != SETS_HEADING).skip(1);
    sets.take_while(|l| !l.starts_with("## "))
        .filter_map(|l| l.trim().strip_prefix("- **")?.split_once("**:"))
        .map(|(name, design)| Series {
            name: name.trim().to_string(),
            design: design.trim().to_string(),
            framed: false,
            file: None,
        })
        .filter(|s| !s.design.is_empty())
        .collect()
}

/// The style an art guide asks for: its Style section, else all of it.
pub fn read_guide(text: &str) -> Option<String> {
    let body = crate::skills::parse(GUIDE, text).body;
    let style = match body.split_once(&format!("{STYLE_HEADING}\n")) {
        Some((_, rest)) => rest.split("\n## ").next().unwrap_or(rest),
        None => &body,
    };
    let style = style.split_whitespace().collect::<Vec<_>>().join(" ");
    (!style.is_empty()).then_some(style)
}

#[cfg(test)]
mod tests {
    use super::super::ledger::tests::asset;
    use super::*;
    use crate::llm::ScriptedProvider as S;

    fn set() -> AssetSet {
        let mut field = asset("field.png");
        (field.transparent, field.needed) = (false, Needed::PlaceholderOk);
        AssetSet { style: "Flat".into(), items: vec![asset("gem.png"), field, asset("crow.png")], ..Default::default() }
    }

    fn looks(names: &[&str]) -> serde_json::Value {
        let looks: Vec<_> = names.iter().map(|n| json!({ "name": n, "style": format!("{n} style") })).collect();
        json!({ "main_image": "crow.png", "looks": looks })
    }

    fn offered(set: &mut AssetSet, replies: Vec<serde_json::Value>) -> Vec<String> {
        let (mut said, mut replies) = (vec![], replies.into_iter());
        offer(set, "p", "A crow game", vec![], &mut |m, _| {
            said.push(format!("{m:?}"));
            Ok(S::call("offer_looks", replies.next().expect("a reply")))
        })
        .unwrap();
        said
    }

    fn drawn() -> AssetSet {
        let mut s = set();
        offered(&mut s, vec![looks(&["Ink", "Paper"])]);
        for (i, o) in s.samples.as_mut().unwrap().options.iter_mut().enumerate() {
            o.made = vec![Some(format!("look0-{i}-0")), None];
        }
        s
    }

    #[test]
    fn a_figure_and_a_scene_show_each_look() {
        let mut s = set();
        let said = offered(&mut s, vec![looks(&["Ink"]), looks(&["Ink", "ink", "Paper", "Clay", "Neon"])]);
        assert!(said[1].contains("offer three looks"));
        let samples = s.choosing().unwrap();
        assert_eq!(samples.shows, ["crow.png", "field.png"]);
        assert_eq!(samples.options.iter().map(|o| o.name.as_str()).collect::<Vec<_>>(), ["Ink", "Paper", "Clay"]);
        assert_eq!(s.items[1].needed, Needed::BeforeCode, "drawn now, so nothing waits for it later");
    }

    #[test]
    fn a_look_shows_a_few_of_a_series_and_your_words_can_change_its_design() {
        let mut s = set();
        for n in ["fire.png", "ice.png", "heal.png", "wind.png"] {
            s.items.push(Asset {
                series: Some(Series { name: "Spells".into(), design: "Round tile".into(), framed: true, file: None }),
                ..asset(n)
            });
        }
        let mut other = looks(&["Ink", "Paper"]);
        other["series"] = json!([{ "name": "spells", "design": "No tile" }]);
        let said = offered(&mut s, vec![other.clone()]);
        assert!(said[0].contains("- Spells: Round tile"), "{}", said[0]);
        assert_eq!(s.samples.as_ref().unwrap().shows, ["crow.png", "field.png", "fire.png", "ice.png", "heal.png"]);
        assert_eq!(s.series()[0].design, "Round tile", "nobody asked for another one");
        s.samples.as_mut().unwrap().note = Some("No tiles please".into());
        offered(&mut s, vec![other]);
        assert_eq!(s.series()[0].design, "No tile");
    }

    #[test]
    fn a_pick_sets_the_style_and_finishes_what_you_saw() {
        let mut s = drawn();
        assert!(!s.answer_looks(Some("Try again"), ""), "another card's answer");
        assert!(s.answer_looks(Some("Paper"), ""));
        assert_eq!(s.style, "Paper style");
        assert_eq!((s.items[2].state, s.items[2].best.as_deref()), (State::Accepted, Some("look0-1-0")));
        assert_eq!(s.items[1].state, State::Wanted, "its sample didn't work out");
        assert!(s.choosing().is_none());

        let mut s = drawn();
        assert!(s.answer_looks(None, ""));
        assert_eq!(s.style, "Ink style", "left to Dibber: the recommended one");
    }

    #[test]
    fn what_you_say_with_a_pick_changes_the_images_it_names() {
        let picked = |note: &str| {
            let mut s = drawn();
            s.samples.as_mut().unwrap().options[1].made[1] = Some("look0-1-1".into());
            assert!(s.answer_looks(Some("Paper"), note));
            assert_eq!(s.style, "Paper style");
            let wanted = s.items.iter().filter(|a| a.state == State::Wanted && a.change.is_some());
            wanted.map(|a| (a.path.clone(), a.best.clone().unwrap())).collect::<Vec<_>>()
        };
        let (field, crow) = (("field.png".into(), "look0-1-1".into()), ("crow.png".into(), "look0-1-0".into()));
        assert_eq!(picked("The field must not have a white frame"), std::slice::from_ref(&field));
        assert_eq!(picked("A bit darker"), [field, crow], "it names none, so it is about all you saw");
        assert_eq!(picked(" "), []);
    }

    #[test]
    fn your_words_bring_other_looks() {
        for label in [Some(OTHER_LOOKS), None] {
            let mut s = drawn();
            assert!(s.answer_looks(label, "Softer, please"));
            assert_eq!(s.style, "Flat");
            let said = offered(&mut s, vec![looks(&["Wool", "Chalk"])]);
            assert!(said[0].contains("Softer, please") && said[0].contains("Ink: Ink style"), "{}", said[0]);
            let samples = s.choosing().unwrap();
            assert_eq!((samples.round, samples.note.as_ref()), (1, None));
        }
    }

    fn read_style_of(text: &str) -> String {
        read_guide(text).unwrap()
    }

    #[test]
    fn a_guide_gives_its_style_back() {
        let series = |n: &str| Series { name: n.into(), design: format!("{n} on a tile"), framed: false, file: None };
        let (spells, items) = (series("Spells"), series("Items"));
        let text = guide("Ink", "Thick lines,\nmuted colours", &["#101010".into()], &[&spells]);
        let more = add_series(&text.replace('\n', "\r\n"), &[&spells, &items]);
        assert_eq!(read_series(&more), [spells, items]);
        assert_eq!(add_series(&more, &[&series("ITEMS")]), more, "yours stays as it is");
        assert_eq!(read_style_of(&more), "Thick lines, muted colours");
        let text = guide("Ink", "Thick lines,\nmuted colours", &["#101010".into()], &[]);
        assert_eq!(read_guide(&text).unwrap(), "Thick lines, muted colours");
        assert_eq!(read_guide(&text.replace('\n', "\r\n")).unwrap(), "Thick lines, muted colours");
        assert_eq!(read_guide("---\nname: x\n---\nMy own words").unwrap(), "My own words");
        assert_eq!(read_guide("---\nname: x\n---\n"), None);
        assert_eq!(crate::skills::parse(GUIDE, &text).name, GUIDE);
    }
}
