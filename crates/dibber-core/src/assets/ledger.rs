//! What a ticket knows about its images: what is wanted, what was made, what
//! was wrong with it, and what happens next. Plain data and rules; the
//! orchestrator is the only one that saves it.
//!
//! An image goes round at most [`MAX_ROUNDS`] times: made (two candidates),
//! looked at, and accepted, edited or drawn again. The best version so far is
//! always kept, so a bad fix never loses a good image.

use std::path::Path;

use serde::{Deserialize, Serialize};

use super::maker::{Ask, render_size};
use super::picture::BACKDROP;

/// First try plus two corrections, then you decide.
pub const MAX_ROUNDS: u32 = 3;
/// Drawn per round. A second one costs seconds while the model is loaded; a
/// second round costs another swap.
pub const CANDIDATES: u32 = 2;

/// The images of a request's plan, or the ones an asset ticket makes.
#[derive(Serialize, Deserialize, Clone, PartialEq, Debug, Default)]
pub struct AssetSet {
    /// The one look they share.
    pub style: String,
    pub items: Vec<Asset>,
    /// The chat model can't read images, so nobody has looked at these yet.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub unseen: bool,
}

/// One image file.
#[derive(Serialize, Deserialize, Clone, PartialEq, Debug)]
pub struct Asset {
    /// Where it goes in the project.
    pub path: String,
    pub width: u32,
    pub height: u32,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub transparent: bool,
    /// What it shows.
    pub prompt: String,
    #[serde(default)]
    pub needed: Needed,
    /// In a plan: the proposed tickets that use it, counted from 0.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub used_by: Vec<usize>,
    #[serde(default, skip_serializing_if = "State::is_wanted")]
    pub state: State,
    /// Rounds already looked at, since the start or since you sent it back.
    #[serde(default, skip_serializing_if = "is_zero")]
    pub round: u32,
    /// This round's candidates that passed the code checks: file names,
    /// without extension, in the ticket's folder under `.dibber/assets/`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub made: Vec<String>,
    /// The best version so far, named the same way.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub best: Option<String>,
    /// What the next round should do differently.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub change: Option<Change>,
    /// What each look said.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub looks: Vec<Look>,
}

/// Does code wait for the image, or can a stand-in take its place?
#[derive(Serialize, Deserialize, Clone, Copy, PartialEq, Eq, Debug, Default)]
#[serde(rename_all = "snake_case")]
pub enum Needed {
    /// The code depends on how it looks, like a sprite or a tile.
    BeforeCode,
    /// Only its size matters, like a photo at the top of a page.
    #[default]
    PlaceholderOk,
}

/// Where an image stands.
#[derive(Serialize, Deserialize, Clone, Copy, PartialEq, Eq, Debug, Default)]
#[serde(rename_all = "snake_case")]
pub enum State {
    /// The next pass makes it.
    #[default]
    Wanted,
    /// Candidates are waiting for a look.
    Made,
    /// `best` is good.
    Accepted,
    /// Out of rounds: you decide.
    Stuck,
    /// You chose the placeholder.
    Placeholder,
}

impl State {
    fn is_wanted(&self) -> bool {
        *self == State::Wanted
    }
}

fn is_zero(n: &u32) -> bool {
    *n == 0
}

/// How to do better next time.
#[derive(Serialize, Deserialize, Clone, PartialEq, Debug)]
pub struct Change {
    pub how: How,
    /// What was wrong.
    pub defect: String,
    /// An edit: what to change. A redo: the new description.
    pub instruction: String,
}

#[derive(Serialize, Deserialize, Clone, Copy, PartialEq, Eq, Debug)]
#[serde(rename_all = "snake_case")]
pub enum How {
    /// The image is right but for one thing.
    Edit,
    /// Wrong subject or style.
    Redo,
}

/// One look at an image.
#[derive(Serialize, Deserialize, Clone, PartialEq, Debug)]
pub struct Look {
    /// Counted from 1.
    pub number: u32,
    pub verdict: Verdict,
    /// What the reviewer said it sees.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub saw: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub defect: String,
}

#[derive(Serialize, Deserialize, Clone, Copy, PartialEq, Eq, Debug)]
#[serde(rename_all = "snake_case")]
pub enum Verdict {
    Accept,
    Fix,
    Redo,
}

/// Options on the card for images that are out of rounds.
pub const USE_BEST: &str = "Use the best versions";
pub const TRY_AGAIN: &str = "Try again";
pub const USE_PLACEHOLDERS: &str = "Keep the placeholders";

impl Asset {
    /// The number of the next look. Unlike `round` it never starts over, so
    /// a file name is never used twice.
    pub fn next_look(&self) -> u32 {
        self.looks.len() as u32 + 1
    }

    /// The file name of candidate `n` for the next look.
    pub fn file(&self, index: usize, n: u32) -> String {
        format!("{index}-r{}-{n}", self.next_look())
    }

    /// What to ask the image model for. The seed follows from the ticket and
    /// the try, so a pass that starts again asks for the same thing.
    pub fn ask(&self, style: &str, ticket: &str, index: usize, n: u32) -> Ask {
        let (width, height) = render_size(self.width, self.height);
        let subject = match &self.change {
            Some(c) if c.how == How::Edit => format!("{}. {}", self.prompt, c.instruction),
            Some(c) => c.instruction.clone(),
            None => self.prompt.clone(),
        };
        let backdrop = if self.transparent { BACKDROP } else { "No text, no watermark." };
        let prompt = format!("{}. {}. {backdrop}", subject.trim_end_matches('.'), style.trim_end_matches('.'));
        Ask { prompt, width, height, seed: seed(&format!("{ticket}/{index}/{}/{n}", self.next_look())) }
    }

    /// The same for an edit of the best version so far, if that is what's next.
    pub fn edit(&self, ticket: &str, index: usize, n: u32) -> Option<(String, Ask)> {
        let change = self.change.as_ref().filter(|c| c.how == How::Edit)?;
        let source = self.best.clone()?;
        let backdrop = if self.transparent { " Keep the flat plain magenta background." } else { "" };
        let prompt =
            format!("{}. Keep everything else exactly the same.{backdrop}", change.instruction.trim_end_matches('.'));
        Some((source, Ask { prompt, ..self.ask("", ticket, index, n) }))
    }

    /// Record a look. `best` is the candidate it picked.
    pub fn judge(&mut self, look: Look, best: Option<String>, instruction: String) {
        self.round += 1;
        if best.is_some() {
            self.best = best;
        }
        self.made.clear();
        self.change = None;
        self.state = match look.verdict {
            Verdict::Accept if self.best.is_some() => State::Accepted,
            _ if self.round >= MAX_ROUNDS => State::Stuck,
            v => {
                // Nothing to edit without a version to start from.
                let edit = v == Verdict::Fix && self.best.is_some() && !instruction.trim().is_empty();
                let instruction = if instruction.trim().is_empty() { self.prompt.clone() } else { instruction };
                self.change = Some(Change {
                    how: if edit { How::Edit } else { How::Redo },
                    defect: look.defect.clone(),
                    instruction,
                });
                State::Wanted
            }
        };
        self.looks.push(look);
    }

    /// Start over with what you asked for: your word resets the count.
    fn send_back(&mut self, note: &str) {
        self.round = 0;
        self.made.clear();
        self.state = State::Wanted;
        self.change = (!note.trim().is_empty()).then(|| Change {
            how: if self.best.is_some() { How::Edit } else { How::Redo },
            defect: note.trim().to_string(),
            instruction: if self.best.is_some() {
                note.trim().to_string()
            } else {
                format!("{}. {}", self.prompt.trim_end_matches('.'), note.trim())
            },
        });
    }

    fn name(&self) -> &str {
        self.path.rsplit('/').next().unwrap_or(&self.path)
    }

    /// "64x64, transparent".
    pub fn size(&self) -> String {
        let clear = if self.transparent { ", transparent" } else { "" };
        format!("{}x{}{clear}", self.width, self.height)
    }
}

impl AssetSet {
    /// Anything left for a pass?
    pub fn wants(&self) -> bool {
        self.items.iter().any(|a| a.state == State::Wanted)
    }

    /// Every image is decided, one way or the other.
    pub fn settled(&self) -> bool {
        self.items.iter().all(|a| matches!(a.state, State::Accepted | State::Placeholder))
    }

    pub fn stuck(&self) -> impl Iterator<Item = &Asset> {
        self.items.iter().filter(|a| a.state == State::Stuck)
    }

    /// Your answer to the card about images that are stuck or couldn't be made.
    pub fn answered(&mut self, label: &str, note: &str) {
        for a in self.items.iter_mut().filter(|a| matches!(a.state, State::Stuck | State::Wanted)) {
            match label {
                TRY_AGAIN if a.state == State::Stuck => a.send_back(note),
                USE_BEST if a.best.is_some() => a.state = State::Accepted,
                USE_BEST | USE_PLACEHOLDERS => a.state = State::Placeholder,
                _ => {}
            }
        }
    }

    /// Your review sent images back: the ones a comment is on or the note
    /// names, else all of them.
    pub fn send_back(&mut self, comments: &[(String, String)], note: &str) {
        let named = |a: &Asset| note.contains(a.name());
        let some = !comments.is_empty() || self.items.iter().any(named);
        for a in &mut self.items {
            let mut words: Vec<&str> =
                comments.iter().filter(|(p, _)| *p == a.path).map(|(_, body)| body.as_str()).collect();
            if named(a) || !some {
                words.push(note);
            }
            if !words.is_empty() {
                a.send_back(&words.join(" "));
            }
        }
    }

    /// The Images section of a ticket.
    pub fn render(&self) -> String {
        let mut out = format!("Style: {}\n\n", self.style.trim());
        for a in &self.items {
            let state = match a.state {
                State::Wanted if a.round > 0 => "being corrected",
                State::Wanted => "not made yet",
                State::Made => "made, waiting for a look",
                State::Accepted => "accepted",
                State::Stuck => "waiting for you",
                State::Placeholder => "placeholder",
            };
            out.push_str(&format!("- `{}` {}, {state}. {}\n", a.path, a.size(), a.prompt.trim()));
            for l in &a.looks {
                let verdict = match l.verdict {
                    Verdict::Accept => "accepted",
                    Verdict::Fix => "sent back for an edit",
                    Verdict::Redo => "sent back to draw again",
                };
                let why = if l.defect.is_empty() { &l.saw } else { &l.defect };
                out.push_str(&format!("  - Look {}: {verdict}. {}\n", l.number, why.trim()));
            }
        }
        out
    }
}

/// Is this a path Dibber can write an image to? Inside the project, not in
/// git's or Dibber's own folders, in a format it can write.
pub fn usable_path(path: &str) -> bool {
    let p = Path::new(path);
    let plain = p.components().all(|c| matches!(c, std::path::Component::Normal(_)));
    let ours = path.split(['/', '\\']).next().is_some_and(|f| f == ".git" || f == ".dibber");
    let ext = p.extension().and_then(|e| e.to_str()).unwrap_or("").to_lowercase();
    !path.is_empty() && plain && !ours && ["png", "jpg", "jpeg", "webp"].contains(&ext.as_str())
}

/// FNV-1a, kept positive for servers that read a signed number.
fn seed(of: &str) -> u32 {
    of.bytes().fold(0x811c_9dc5_u32, |h, b| (h ^ u32::from(b)).wrapping_mul(0x0100_0193)) & 0x7fff_ffff
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    pub(crate) fn asset(path: &str) -> Asset {
        Asset {
            path: path.into(),
            width: 64,
            height: 64,
            transparent: true,
            prompt: "A crow".into(),
            needed: Needed::BeforeCode,
            used_by: vec![],
            state: State::Wanted,
            round: 0,
            made: vec![],
            best: None,
            change: None,
            looks: vec![],
        }
    }

    fn look(verdict: Verdict, defect: &str) -> Look {
        Look { number: 1, verdict, saw: "a crow".into(), defect: defect.into() }
    }

    #[test]
    fn an_image_gets_two_corrections_and_keeps_its_best_version() {
        let mut a = asset("crow.png");
        a.judge(look(Verdict::Fix, "no beak"), Some("0-r1-0".into()), "Add a yellow beak".into());
        assert_eq!(a.state, State::Wanted);
        let (source, ask) = a.edit("T-1", 0, 0).unwrap();
        assert_eq!(source, "0-r1-0");
        assert!(ask.prompt.starts_with("Add a yellow beak. Keep everything else"));
        // The fix made it worse: the reviewer still prefers the first.
        a.judge(look(Verdict::Redo, "a blob"), Some("0-r1-0".into()), "A black crow, side view".into());
        assert_eq!(a.best.as_deref(), Some("0-r1-0"));
        assert!(a.edit("T-1", 0, 0).is_none());
        assert!(a.ask("Flat", "T-1", 0, 0).prompt.starts_with("A black crow, side view. Flat. "));
        a.judge(look(Verdict::Fix, "still odd"), None, "Fix it".into());
        assert_eq!((a.state, a.best.as_deref()), (State::Stuck, Some("0-r1-0")));
    }

    #[test]
    fn accepting_needs_an_image() {
        let mut a = asset("crow.png");
        a.judge(look(Verdict::Accept, ""), None, String::new());
        assert_eq!(a.state, State::Wanted);
    }

    #[test]
    fn your_answer_settles_what_is_stuck() {
        let mut with = asset("a.png");
        (with.state, with.best, with.round) = (State::Stuck, Some("0-r3-1".into()), 3);
        let mut without = asset("b.png");
        without.state = State::Stuck;
        let set = AssetSet { style: "Flat".into(), items: vec![with, without], unseen: false };
        let states = |label: &str| {
            let mut s = set.clone();
            s.answered(label, "make it blue");
            (s.items[0].state, s.items[1].state, s.settled(), s)
        };
        assert!(matches!(states(USE_BEST), (State::Accepted, State::Placeholder, true, _)));
        assert!(matches!(states(USE_PLACEHOLDERS), (State::Placeholder, State::Placeholder, true, _)));
        let (_, _, settled, again) = states(TRY_AGAIN);
        assert!(!settled && again.wants());
        assert_eq!(again.items[0].change.as_ref().unwrap().how, How::Edit);
        assert_eq!(again.items[1].change.as_ref().unwrap().instruction, "A crow. make it blue");
        assert_eq!(again.items[0].round, 0);
        assert_eq!(states("Retry").3, set, "another card's answer changes nothing");
    }

    #[test]
    fn your_review_sends_back_only_what_it_names() {
        let mut set = AssetSet { items: vec![asset("art/a.png"), asset("art/b.png")], ..Default::default() };
        set.items.iter_mut().for_each(|a| (a.state, a.best) = (State::Accepted, Some("x".into())));
        let back = |comments: &[(String, String)], note: &str| {
            let mut s = set.clone();
            s.send_back(comments, note);
            s.items.iter().map(|a| a.state == State::Wanted).collect::<Vec<_>>()
        };
        assert_eq!(back(&[("art/b.png".into(), "too dark".into())], ""), [false, true]);
        assert_eq!(back(&[], "a.png is too dark"), [true, false]);
        assert_eq!(back(&[], "all too dark"), [true, true]);
    }

    #[test]
    fn only_image_files_inside_the_project() {
        assert!(usable_path("public/art/crow.png") && usable_path("a.JPG"));
        for bad in ["", "../a.png", "/a.png", "C:/a.png", ".git/a.png", ".dibber/a.png", "a.svg", "a"] {
            assert!(!usable_path(bad), "{bad}");
        }
    }

    #[test]
    fn a_ticket_round_trips() {
        let set = AssetSet { style: "Flat".into(), items: vec![asset("a.png")], unseen: false };
        let yaml = serde_yaml::to_string(&set).unwrap();
        assert!(!yaml.contains("looks") && !yaml.contains("state"), "nothing to say yet:\n{yaml}");
        assert_eq!(serde_yaml::from_str::<AssetSet>(&yaml).unwrap(), set);
    }
}
