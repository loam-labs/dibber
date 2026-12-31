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
use super::styles::Samples;

/// First try plus two corrections, then you decide.
pub const MAX_ROUNDS: u32 = 3;
/// Drawn per round. A second one costs seconds while the model is loaded; a
/// second round costs another swap.
pub const CANDIDATES: u32 = 2;

/// A variant is made by changing its original, so it stays the same crow. When
/// that was sent back to draw again this often, the change is too big for an
/// edit: thirsty plants kept their upright leaves round after round. It is
/// then drawn from its own description.
const VARIANT_EDITS: usize = 2;

/// How the drawings of one image in a series differ. Another seed would draw
/// another frame; other words with the same seed keep it.
const WORDINGS: [&str; 4] =
    ["", ", in its simplest and boldest shape", ", with a little more detail", ", drawn a little larger"];

const MIN_SIDE: u32 = 16;
const MAX_SIDE: u32 = 2048;

/// The images of a request's plan, or the ones an asset ticket makes.
#[derive(Serialize, Deserialize, Clone, PartialEq, Debug, Default)]
pub struct AssetSet {
    /// The one look they share.
    pub style: String,
    /// The looks you choose from, before anything else is made (`styles.rs`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub samples: Option<Samples>,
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
    /// A surface the code lays side by side with itself, such as grass.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub repeats: bool,
    /// What it shows.
    pub prompt: String,
    /// The same thing as another image, in another state: made by changing
    /// that one, because a new drawing is never quite the same crow.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub based_on: Option<BasedOn>,
    /// The set it belongs to, like the other spell icons.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub series: Option<Series>,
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
    /// What you said when you last sent it back. It counts in every later round.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub asked: String,
    /// What each look said.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub looks: Vec<Look>,
}

/// Images that are seen together and look designed together. The style says how
/// they are drawn; this says how they are laid out. With the style alone, eight
/// spell icons came out as eight good stickers, each with its own shape.
#[derive(Serialize, Deserialize, Clone, PartialEq, Debug)]
pub struct Series {
    /// "Spell icons".
    pub name: String,
    /// What every one of them shares: the frame, the view, how big the subject is.
    pub design: String,
    /// They all sit on the same tile or badge. Words alone draw a slightly
    /// different one each time, so the others are made by changing the first.
    /// Without a frame that goes wrong: a calendar kept the coffee bag it
    /// started from.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub framed: bool,
    /// A drawing with the frame, when an earlier ticket made it: a file name
    /// like `Asset::best`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub file: Option<String>,
}

impl Series {
    pub fn is(&self, name: &str) -> bool {
        self.name.trim().eq_ignore_ascii_case(name.trim())
    }
}

/// The image a variant starts from.
#[derive(Serialize, Deserialize, Clone, PartialEq, Debug)]
pub struct BasedOn {
    pub path: String,
    /// What is different, as an instruction: "Make the crow dizzy: ...".
    pub change: String,
    /// Its drawing, when an earlier ticket made it: a file name like
    /// `Asset::best`. None = it is in the same set.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub file: Option<String>,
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
    /// The best version at that point, named like `Asset::best`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub image: Option<String>,
}

impl Look {
    /// The verdict in words.
    pub fn said(&self) -> &'static str {
        match self.verdict {
            Verdict::Accept => "accepted",
            Verdict::Fix => "sent back for an edit",
            Verdict::Redo => "sent back to draw again",
        }
    }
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
    /// A wanted image. Small slips are corrected; Err says what can't work.
    pub fn new(path: &str, width: u32, height: u32, transparent: bool, prompt: &str) -> Result<Self, String> {
        let clean = path.trim().trim_start_matches("./").trim_start_matches('/').replace('\\', "/");
        if !usable_path(&clean) {
            return Err(format!("`{path}` must be a .png, .jpg or .webp file inside the project"));
        }
        if prompt.trim().is_empty() {
            return Err(format!("`{clean}` has no prompt"));
        }
        if transparent && [".jpg", ".jpeg"].iter().any(|e| clean.to_lowercase().ends_with(e)) {
            return Err(format!("`{clean}` is transparent, so it must be a .png"));
        }
        Ok(Self {
            path: clean,
            width: width.clamp(MIN_SIDE, MAX_SIDE),
            height: height.clamp(MIN_SIDE, MAX_SIDE),
            transparent,
            repeats: false,
            prompt: prompt.trim().to_string(),
            based_on: None,
            asked: String::new(),
            series: None,
            needed: Needed::default(),
            used_by: vec![],
            state: State::Wanted,
            round: 0,
            made: vec![],
            best: None,
            change: None,
            looks: vec![],
        })
    }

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
    /// the try, so a pass that starts again asks for the same thing. A series
    /// has one seed, also across tickets: the same frame comes out.
    pub fn ask(&self, style: &str, ticket: &str, index: usize, n: u32) -> Ask {
        let (width, height) = render_size(self.width, self.height);
        let subject = match &self.change {
            Some(c) if c.how == How::Edit => format!("{}. {}", self.prompt, c.instruction),
            Some(c) => c.instruction.clone(),
            None => self.prompt.clone(),
        };
        let clear = self.transparent;
        let backdrop = match (clear, self.repeats) {
            (true, _) => "",
            (_, true) => {
                "An even texture that looks the same everywhere and fills the picture to all four edges. Nothing large, \
                 nothing unique, no border, no text."
            }
            _ => {
                "It fills the picture to all four edges and is cropped by them, with no margin and no border. No text, \
                 no watermark."
            }
        };
        let say =
            |s: &str| if s.trim().is_empty() { String::new() } else { format!("{}. ", s.trim().trim_end_matches('.')) };
        let Some(s) = &self.series else {
            let prompt = format!("{}{}{backdrop}", say(subject.as_str()), say(style));
            let seed = seed(&format!("{ticket}/{index}/{}/{n}", self.next_look()));
            return Ask { prompt, width, height, seed, clear };
        };
        let wording = WORDINGS[n as usize % WORDINGS.len()];
        let drawn = format!("{}{wording}", subject.trim().trim_end_matches('.'));
        // The same words again: nothing usable came out, so only luck can help.
        let again = self.change.as_ref().is_some_and(|c| c.instruction == self.prompt);
        let luck = if again { self.next_look() } else { 0 };
        let prompt = format!("{}{}{}{backdrop}", say(&s.design), say(&drawn), say(style));
        Ask { prompt, width, height, seed: seed(&format!("{}/{luck}", s.name.trim().to_lowercase())), clear }
    }

    /// The same for an edit, if that is what's next: of the best version so
    /// far, or of `base`, the drawing a variant or a framed image starts from.
    pub fn edit(&self, base: Option<&str>, style: &str, ticket: &str, index: usize, n: u32) -> Option<(String, Ask)> {
        // Your note may ask for another view or another size, and an edit keeps
        // both: a window stayed small and askew. So every other try is drawn
        // anew, and the look picks. A tile or a variant would lose what it shares.
        let alone = self.based_on.is_none() && !self.series.as_ref().is_some_and(|s| s.framed);
        if self.note_is_new() && alone && n % 2 == 1 {
            return None;
        }
        let (source, what) = match (&self.change, &self.best, &self.based_on) {
            (Some(c), Some(best), _) if c.how == How::Edit => (best.as_str(), c.instruction.clone()),
            (Some(c), _, Some(_)) if c.how == How::Redo && self.redos() >= VARIANT_EDITS => return None,
            (Some(c), _, Some(_)) => (base?, format!("Change it to show this: {}", c.instruction)),
            (None, _, Some(b)) => (base?, b.change.clone()),
            (_, _, None) if self.series.as_ref().is_some_and(|s| s.framed) => {
                let subject = self.change.as_ref().map_or(&self.prompt, |c| &c.instruction);
                // What stays comes first: asked to "replace the subject" with a
                // stone shield, the model made the tile of stone too. And the
                // old one must go, or an ice shard is a blue fireball.
                let what = format!(
                    "Keep the tile, its border and its flat colour inside exactly as they are. Remove the object in \
                     the middle completely, and draw a different one in its place with a shape of its own, just as \
                     big: {}{}. {}",
                    subject.trim().trim_end_matches('.'),
                    WORDINGS[n as usize % WORDINGS.len()],
                    style.trim(),
                );
                return Some((base?.to_string(), Ask { prompt: what, ..self.ask("", ticket, index, n) }));
            }
            _ => return None,
        };
        let what = what.trim().trim_end_matches('.');
        let prompt = format!("{what}. Keep everything else exactly the same.");
        Some((source.to_string(), Ask { prompt, ..self.ask("", ticket, index, n) }))
    }

    /// You sent it back, and nobody has looked at it since.
    pub fn note_is_new(&self) -> bool {
        self.round == 0 && !self.asked.is_empty()
    }

    /// How often a look sent it back to be drawn again.
    fn redos(&self) -> usize {
        self.looks.iter().filter(|l| l.verdict == Verdict::Redo).count()
    }

    /// Record a look. `best` is the candidate it picked.
    pub fn judge(&mut self, look: Look, best: Option<String>, instruction: String) {
        // An edit that brought nothing better won't the second time: a slime's
        // eye stayed cut off through three rounds. Draw it again instead.
        let edited = self.change.take().is_some_and(|c| c.how == How::Edit);
        let in_vain = edited && (best.is_none() || best == self.best);
        self.round += 1;
        if best.is_some() {
            self.best = best;
        }
        self.made.clear();
        self.state = match look.verdict {
            Verdict::Accept if self.best.is_some() => State::Accepted,
            _ if self.round >= MAX_ROUNDS => State::Stuck,
            v => {
                // Nothing to edit without a version to start from.
                let edit = v == Verdict::Fix && self.best.is_some() && !instruction.trim().is_empty() && !in_vain;
                let instruction = match instruction.trim() {
                    "" => self.prompt.clone(),
                    // It says what to change, and a drawing needs all of it.
                    i if v == Verdict::Fix && !edit => format!("{}. {i}", self.prompt.trim_end_matches('.')),
                    _ => instruction,
                };
                self.change = Some(Change {
                    how: if edit { How::Edit } else { How::Redo },
                    defect: look.defect.clone(),
                    instruction,
                });
                State::Wanted
            }
        };
        self.looks.push(Look { image: self.best.clone(), ..look });
    }

    /// Does `note` speak of it? "The gate has a white frame" means `gate.png`,
    /// and "the slime" means `enemy_slime.png`.
    pub fn is_named_in(&self, note: &str) -> bool {
        let stem = self.name().rsplit_once('.').map_or(self.name(), |(stem, _)| stem).to_lowercase();
        let note = note.to_lowercase();
        let said: Vec<&str> = note.split(|c: char| !c.is_alphanumeric()).collect();
        stem.split(|c: char| !c.is_alphanumeric()).any(|w| w.len() > 2 && said.contains(&w))
    }

    /// Start over with what you asked for: your word resets the count.
    pub fn send_back(&mut self, note: &str) {
        self.round = 0;
        self.asked = note.trim().to_string();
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

    /// An agent saw a flaw where the image is used. Unlike your word, this
    /// counts toward the limit.
    pub fn fix(&mut self, problem: &str, change: &str, new_prompt: Option<&str>) {
        let redraw = new_prompt.map(str::trim).filter(|p| !p.is_empty());
        self.looks.push(Look {
            number: self.next_look(),
            verdict: if redraw.is_some() { Verdict::Redo } else { Verdict::Fix },
            saw: "Seen in place".into(),
            defect: problem.trim().to_string(),
            image: self.best.clone(),
        });
        self.change = Some(Change {
            how: if redraw.is_some() { How::Redo } else { How::Edit },
            defect: problem.trim().to_string(),
            instruction: redraw.unwrap_or(change.trim()).to_string(),
        });
        self.state = State::Wanted;
    }

    /// It was accepted alone, but doesn't belong with the others.
    pub fn odd_one_out(&mut self, why: &str, description: &str) {
        self.looks.push(Look {
            number: self.next_look(),
            verdict: Verdict::Redo,
            saw: "Seen beside the others".into(),
            defect: why.trim().to_string(),
            image: self.best.clone(),
        });
        let new = if description.trim().is_empty() { &self.prompt } else { description.trim() };
        self.change = Some(Change { how: How::Redo, defect: why.trim().to_string(), instruction: new.to_string() });
        // Alone it looks fine, so it would win against the new ones again.
        self.best = None;
        self.state = State::Wanted;
    }

    /// The image it starts from was changed, so it is made again from the new one.
    fn start_over(&mut self) {
        (self.state, self.round, self.best, self.change) = (State::Wanted, 0, None, None);
        self.made.clear();
    }

    fn name(&self) -> &str {
        self.path.rsplit('/').next().unwrap_or(&self.path)
    }

    /// Where it stands, in a few words.
    pub fn standing(&self) -> &'static str {
        match self.state {
            State::Wanted if self.round > 0 => "being corrected",
            State::Wanted => "not made yet",
            State::Made => "made, waiting for a look",
            State::Accepted => "accepted",
            State::Stuck => "waiting for you",
            State::Placeholder => "placeholder",
        }
    }

    /// For the code that shows it: the file's size and the one it is planned to
    /// have on screen. Told only that files are twice as large, a coder drew
    /// enemies at the size of their files, wider than their road.
    pub fn line(&self) -> String {
        let shown = if self.repeats {
            "Shown at its own size, repeated".into()
        } else {
            format!("Show it about {} pixels wide and {} high", self.width.div_ceil(2), self.height.div_ceil(2))
        };
        format!("- `{}` file {}. {shown}. {}\n", self.path, self.size(), self.prompt)
    }

    /// "64x64, transparent".
    pub fn size(&self) -> String {
        let clear = match (self.transparent, self.repeats) {
            (true, _) => ", transparent",
            (_, true) => ", repeats without a seam",
            _ => "",
        };
        format!("{}x{}{clear}", self.width, self.height)
    }
}

impl AssetSet {
    /// Anything left for a pass?
    pub fn wants(&self) -> bool {
        self.items.iter().any(|a| self.ready(a))
    }

    /// Can a pass make it now? A variant waits until its base is decided.
    pub fn ready(&self, a: &Asset) -> bool {
        a.state == State::Wanted && self.base(a).is_none_or(|b| matches!(b.state, State::Accepted | State::Placeholder))
    }

    /// The image in this set that `a` is a variant of.
    fn base(&self, a: &Asset) -> Option<&Asset> {
        let on = a.based_on.as_ref()?;
        self.items.iter().find(|b| b.path == on.path)
    }

    /// The drawing that a framed set's other members were made from.
    pub fn frame(&self, name: &str) -> Option<String> {
        let ours = || {
            let member = |a: &&Asset| a.based_on.is_none() && a.series.as_ref().is_some_and(|s| s.is(name));
            self.items.iter().filter(member)
        };
        let brought = ours().find_map(|a| a.series.as_ref()?.file.clone());
        brought.or_else(|| ours().filter(|a| a.state == State::Accepted).find_map(|a| a.best.clone()))
    }

    /// The drawing a variant or a framed image starts from: a file name like
    /// `Asset::best`. None for the first of a set, which is drawn from words.
    pub fn base_file(&self, a: &Asset) -> Option<String> {
        if let (None, Some(s)) = (&a.based_on, a.series.as_ref().filter(|s| s.framed)) {
            let others = || {
                let ours = |b: &&Asset| b.path != a.path && b.series.as_ref().is_some_and(|x| x.is(&s.name));
                self.items.iter().filter(ours).filter(|b| b.based_on.is_none())
            };
            let accepted = || others().filter(|b| b.state == State::Accepted).find_map(|b| b.best.clone());
            return s.file.clone().or_else(accepted).or_else(|| others().find_map(|b| b.made.first().cloned()));
        }
        match self.base(a) {
            Some(b) => b.best.clone().filter(|_| b.state == State::Accepted),
            None => a.based_on.as_ref()?.file.clone(),
        }
    }

    /// The series its images belong to, each once.
    pub fn series(&self) -> Vec<&Series> {
        let mut found: Vec<&Series> = vec![];
        for s in self.items.iter().filter_map(|a| a.series.as_ref()) {
            if !found.iter().any(|f| f.is(&s.name)) {
                found.push(s);
            }
        }
        found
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
        // The same looks with other seeds: the last ones may have failed.
        if label == TRY_AGAIN
            && self.choosing().is_some()
            && let Some(s) = &mut self.samples
        {
            s.round += 1;
        }
        for a in self.items.iter_mut().filter(|a| matches!(a.state, State::Stuck | State::Wanted)) {
            match label {
                TRY_AGAIN if a.state == State::Stuck => a.send_back(note),
                // A variant may still wait for the image this is about.
                USE_BEST if a.state == State::Wanted => {}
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
        let changed: Vec<String> =
            self.items.iter().filter(|a| a.state == State::Wanted).map(|a| a.path.clone()).collect();
        for a in self.items.iter_mut().filter(|a| a.state == State::Accepted) {
            if a.based_on.as_ref().is_some_and(|b| changed.contains(&b.path)) {
                a.start_over();
            }
        }
    }

    /// The Images section of a ticket.
    pub fn render(&self) -> String {
        let mut out = match self.choosing() {
            Some(s) => {
                let mut out =
                    "You pick the style from pictures before anything else is drawn. The looks:\n\n".to_string();
                s.options.iter().for_each(|o| out.push_str(&format!("- **{}**: {}\n", o.name, o.style)));
                let shows: Vec<String> = s.shows.iter().map(|p| format!("`{p}`")).collect();
                format!("{out}\nEach is shown with {}.\n\n", shows.join(" and "))
            }
            None => format!("Style: {}\n\n", self.style.trim()),
        };
        for s in self.series() {
            out.push_str(&format!("{}, all drawn like this: {}\n\n", s.name.trim(), s.design.trim()));
        }
        for a in &self.items {
            out.push_str(&format!("- `{}` {}, {}. {}\n", a.path, a.size(), a.standing(), a.prompt.trim()));
            if let Some(b) = &a.based_on {
                out.push_str(&format!("  - Made from `{}`: {}\n", b.path, b.change.trim()));
            }
            for l in &a.looks {
                let why = if l.defect.is_empty() { &l.saw } else { &l.defect };
                out.push_str(&format!("  - Look {}: {}. {}\n", l.number, l.said(), why.trim()));
            }
        }
        out
    }
}

/// Is this a path Dibber can write an image to? Inside the project, not in
/// git's or Dibber's own folders, in a format it can write.
pub fn usable_path(path: &str) -> bool {
    let p = Path::new(path);
    // A colon is a drive on Windows and a plain letter elsewhere: refused on both.
    let plain = !path.contains(':') && p.components().all(|c| matches!(c, std::path::Component::Normal(_)));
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
        Asset { needed: Needed::BeforeCode, ..Asset::new(path, 64, 64, true, "A crow").unwrap() }
    }

    fn look(verdict: Verdict, defect: &str) -> Look {
        Look { number: 1, verdict, saw: "a crow".into(), defect: defect.into(), image: None }
    }

    #[test]
    fn an_image_gets_two_corrections_and_keeps_its_best_version() {
        let mut a = asset("crow.png");
        a.judge(look(Verdict::Fix, "no beak"), Some("0-r1-0".into()), "Add a yellow beak".into());
        assert_eq!(a.state, State::Wanted);
        let (source, ask) = a.edit(None, "Flat", "T-1", 0, 0).unwrap();
        assert_eq!(source, "0-r1-0");
        assert!(ask.prompt.starts_with("Add a yellow beak. Keep everything else"));
        // The fix made it worse: the reviewer still prefers the first.
        a.judge(look(Verdict::Redo, "a blob"), Some("0-r1-0".into()), "A black crow, side view".into());
        assert_eq!(a.best.as_deref(), Some("0-r1-0"));
        assert!(a.edit(None, "Flat", "T-1", 0, 0).is_none());
        assert!(a.ask("Flat", "T-1", 0, 0).prompt.starts_with("A black crow, side view. Flat. "));
        a.judge(look(Verdict::Fix, "still odd"), None, "Fix it".into());
        assert_eq!((a.state, a.best.as_deref()), (State::Stuck, Some("0-r1-0")));
    }

    #[test]
    fn what_you_ask_for_is_edited_and_also_drawn_anew() {
        let mut a = asset("window.png");
        (a.best, a.state) = (Some("0-r1-0".into()), State::Accepted);
        a.send_back("Straight on, edge to edge");
        assert!(a.edit(None, "Flat", "T-1", 0, 0).is_some());
        assert!(a.edit(None, "Flat", "T-1", 0, 1).is_none());
        let drawn = a.ask("Flat", "T-1", 0, 1).prompt;
        assert!(drawn.starts_with("A crow. Straight on, edge to edge. Flat."), "{drawn}");
        // A set on one tile keeps its tile.
        let series = Series { name: "S".into(), design: "A tile".into(), framed: true, file: None };
        let framed = Asset { series: Some(series), ..a.clone() };
        assert!(framed.edit(None, "Flat", "T-1", 0, 1).is_some());
        // After that the look decides, as for any other image.
        a.judge(look(Verdict::Fix, "too dark"), Some("0-r1-1".into()), "Make it lighter".into());
        assert!(a.edit(None, "Flat", "T-1", 0, 1).is_some());
    }

    #[test]
    fn an_edit_is_repeated_only_if_the_last_one_helped() {
        for (second, how) in [("0-r2-0", How::Edit), ("0-r1-0", How::Redo)] {
            let mut a = asset("slime.png");
            a.judge(look(Verdict::Fix, "eye cut off"), Some("0-r1-0".into()), "Move the eye".into());
            a.judge(look(Verdict::Fix, "no mouth"), Some(second.into()), "Add a mouth".into());
            let c = a.change.unwrap();
            assert_eq!(c.how, how, "{second}");
            assert_eq!(c.instruction.starts_with(&a.prompt), how == How::Redo, "a drawing needs the whole description");
        }
    }

    #[test]
    fn a_framed_set_starts_from_its_first_member_and_a_loose_one_from_words() {
        let set = |framed: bool, file: Option<String>| {
            let series = Some(Series { name: "Spells".into(), design: "A tile".into(), framed, file });
            let spell = |p: &str| Asset { series: series.clone(), ..asset(p) };
            AssetSet { items: vec![spell("fire.png"), spell("ice.png")], ..Default::default() }
        };
        let mut s = set(true, None);
        assert_eq!(s.base_file(&s.items[1]), None, "nothing is drawn yet");
        s.items[0].made = vec!["0-r1-0".into()];
        assert_eq!(s.base_file(&s.items[1]).as_deref(), Some("0-r1-0"), "drawn in this pass");
        (s.items[0].state, s.items[0].best) = (State::Accepted, Some("0-r1-1".into()));
        let base = s.base_file(&s.items[1]);
        assert_eq!(base.as_deref(), Some("0-r1-1"));
        let (from, ask) = s.items[1].edit(base.as_deref(), "Flat lines", "T-1", 1, 0).unwrap();
        assert_eq!(from, "0-r1-1");
        assert!(ask.prompt.starts_with("Keep the tile") && ask.prompt.contains("Flat lines"), "{}", ask.prompt);
        assert_eq!(s.base_file(&s.items[0]), None, "the first one has only itself");
        assert_eq!(s.frame("spells").as_deref(), Some("0-r1-1"));

        let s = set(true, Some("frame-T-1-x".into()));
        assert_eq!(s.base_file(&s.items[0]).as_deref(), Some("frame-T-1-x"), "from an earlier ticket");
        let mut s = set(false, None);
        s.items[0].made = vec!["0-r1-0".into()];
        assert_eq!(s.base_file(&s.items[1]), None);
        assert!(s.items[1].edit(Some("0-r1-0"), "Flat", "T-1", 1, 0).is_none());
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
        let set = AssetSet { style: "Flat".into(), items: vec![with, without], ..Default::default() };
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
    fn a_variant_waits_for_its_base_and_starts_from_it() {
        let mut dizzy = asset("dizzy.png");
        dizzy.based_on = Some(BasedOn { path: "crow.png".into(), change: "Make it dizzy".into(), file: None });
        let mut set = AssetSet { items: vec![dizzy, asset("crow.png")], ..Default::default() };
        let ready = |s: &AssetSet| (s.ready(&s.items[0]), s.wants());
        assert_eq!(ready(&set), (false, true));
        (set.items[1].state, set.items[1].best) = (State::Stuck, Some("1-r3-0".into()));
        assert_eq!(ready(&set), (false, false), "your answer about the crow comes first");
        set.answered(USE_BEST, "");
        assert_eq!((set.items[0].state, ready(&set)), (State::Wanted, (true, true)));
        let base = set.base_file(&set.items[0]);
        let (source, ask) = set.items[0].edit(base.as_deref(), "Flat", "T-1", 0, 0).unwrap();
        assert_eq!(source, "1-r3-0");
        assert!(ask.prompt.starts_with("Make it dizzy. Keep everything else"), "{}", ask.prompt);
        // Drawn wrong: again from the crow, not from nothing.
        set.items[0].judge(look(Verdict::Redo, "a penguin"), Some("0-r1-0".into()), "A crow with stars".into());
        let (source, ask) = set.items[0].edit(base.as_deref(), "Flat", "T-1", 0, 0).unwrap();
        assert!(source == "1-r3-0" && ask.prompt.starts_with("Change it to show this: A crow with stars."));
        // Wrong again: changing the crow doesn't get there, so it is drawn from its description.
        set.items[0].judge(look(Verdict::Redo, "not dizzy"), Some("0-r2-0".into()), "A crow seeing stars".into());
        assert!(set.items[0].edit(base.as_deref(), "Flat", "T-1", 0, 0).is_none());
        assert!(set.items[0].ask("Flat", "T-1", 0, 0).prompt.starts_with("A crow seeing stars. Flat."));
        // Another crow means another dizzy crow.
        (set.items[0].state, set.items[0].round) = (State::Accepted, 2);
        set.send_back(&[("crow.png".into(), "rounder".into())], "");
        let d = &set.items[0];
        assert_eq!((d.state, d.round, d.best.as_ref(), set.ready(d)), (State::Wanted, 0, None, false));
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
        let set = AssetSet { style: "Flat".into(), items: vec![asset("a.png")], ..Default::default() };
        let yaml = serde_yaml::to_string(&set).unwrap();
        assert!(!yaml.contains("looks") && !yaml.contains("state"), "nothing to say yet:\n{yaml}");
        assert_eq!(serde_yaml::from_str::<AssetSet>(&yaml).unwrap(), set);
    }
}
