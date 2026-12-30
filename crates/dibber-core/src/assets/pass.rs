//! One pass: every image that is ready, from every asset ticket, around a
//! single swap of the models. A plain list worked through in order, without
//! a model deciding anything.
//!
//! Each finished image is a file, written under another name first and then
//! renamed. A pass that starts again after a crash finds the files and only
//! makes what is missing. That is all the durability this needs.

use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

use super::ledger::{Asset, AssetSet, CANDIDATES, Change, How, State};
use super::maker::{Ask, AssetMaker, MakeError};
use super::picture;
use super::swap::{AssetSetup, Swap};
use crate::config::DIBBER_DIR;

/// Drawings per image and round at most, when some fail the code checks.
const TRIES: u32 = 4;
/// Drawings per sample at most, when some fail the code checks.
const SAMPLE_TRIES: u32 = 3;
const NO_SAMPLES: &str = "None of the looks could be drawn";
/// Seconds before each retry when the image server doesn't answer.
pub const RETRY_SECS: &[u64] = &[5, 15];

/// One ticket's share of the pass.
pub struct Work {
    pub ticket: String,
    pub set: AssetSet,
    /// The ticket's own folder under `.dibber/assets/`.
    pub folder: PathBuf,
    pub cancel: Arc<AtomicBool>,
}

/// Why a ticket's images aren't all made.
#[derive(Clone, PartialEq, Debug)]
pub enum Stop {
    Cancelled,
    /// Another program loaded the chat model again: try later.
    ChatCameBack(String),
    /// The image server or the machine can't do it now. For you.
    Trouble(String),
}

/// What the pass tells as it goes, always about one ticket.
pub enum Told {
    Say(String),
    Done(Result<AssetSet, Stop>),
}

/// What one pass cost: a line of `.dibber/assets/passes.jsonl`, for the retro.
#[derive(Serialize, Deserialize, Clone, PartialEq, Debug, Default)]
pub struct PassCost {
    pub at: DateTime<Utc>,
    pub images: usize,
    /// Were the chat model and the image model swapped?
    pub swapped: bool,
    /// Seconds until the graphics card was free, for making the images, and
    /// until the chat model was back.
    pub free_secs: f64,
    pub make_secs: f64,
    pub back_secs: f64,
}

impl PassCost {
    fn log(repo: &Path) -> PathBuf {
        repo.join(DIBBER_DIR).join("assets").join("passes.jsonl")
    }

    pub fn append(&self, repo: &Path) -> anyhow::Result<()> {
        let mut f = std::fs::OpenOptions::new().create(true).append(true).open(Self::log(repo))?;
        writeln!(f, "{}", serde_json::to_string(self)?)?;
        Ok(())
    }

    /// Every pass since `since`. Lines that don't parse are skipped.
    pub fn load(repo: &Path, since: Option<DateTime<Utc>>) -> Vec<Self> {
        let text = std::fs::read_to_string(Self::log(repo)).unwrap_or_default();
        let all = text.lines().filter_map(|l| serde_json::from_str::<Self>(l).ok());
        all.filter(|c| since.is_none_or(|s| c.at >= s)).collect()
    }
}

/// Make everything `work` wants. Every ticket gets exactly one `Done`.
/// None = it didn't get to start.
pub fn run(setup: &AssetSetup, work: Vec<Work>, retry: &[u64], tell: &dyn Fn(&str, Told)) -> Option<PassCost> {
    let all: Vec<(String, Arc<AtomicBool>)> = work.iter().map(|w| (w.ticket.clone(), w.cancel.clone())).collect();
    let cancelled = || all.iter().all(|(_, c)| c.load(Ordering::Relaxed));
    let say_all = |text: &str| all.iter().for_each(|(id, _)| tell(id, Told::Say(format!("{text}\n"))));
    let stop_all = |why: Stop| {
        all.iter().for_each(|(id, _)| tell(id, Told::Done(Err(why.clone()))));
        None
    };

    let started = Instant::now();
    let swap = match Swap::begin(setup, &cancelled, &mut |note| say_all(note)) {
        Ok(Some(s)) => s,
        Ok(None) => return stop_all(Stop::Cancelled),
        Err(e) => return stop_all(Stop::Trouble(format!("{e:#}"))),
    };
    let free_secs = started.elapsed().as_secs_f64();
    if setup.batch {
        say_all(&format!("The graphics card is free after {free_secs:.0} seconds."));
    }
    let count = |set: &AssetSet| match set.choosing() {
        Some(s) => s.options.len() * s.shows.len(),
        None => set.items.iter().filter(|a| set.ready(a)).count(),
    };
    let total: usize = work.iter().map(|w| count(&w.set)).sum();
    let (mut done, making) = (0, Instant::now());
    let mut stopped: Option<Stop> = None;
    for w in work {
        let Work { ticket, mut set, folder, cancel } = w;
        let maker = Maker { maker: setup.maker.as_ref(), swap: &swap, retry, cancel: &cancel };
        let style = set.style.clone();
        if set.choosing().is_some() && stopped.is_none() && !cancel.load(Ordering::Relaxed) {
            say_all("Drawing the main image in a few looks");
            swap.note(format!("{done} of {total} images"));
            let t = Instant::now();
            match maker.samples(&mut set, &ticket, &folder) {
                Ok(n) => {
                    done += n;
                    tell(&ticket, Told::Say(format!("{n} samples in {:.0} seconds\n", t.elapsed().as_secs_f64())));
                }
                Err(Stop::Cancelled) => {}
                Err(why) => stopped = Some(why),
            }
            let end = match &stopped {
                _ if cancel.load(Ordering::Relaxed) => Err(Stop::Cancelled),
                Some(why) => Err(why.clone()),
                None => Ok(set),
            };
            tell(&ticket, Told::Done(end));
            // Samples that didn't work out are this ticket's trouble only.
            if matches!(&stopped, Some(Stop::Trouble(why)) if why.starts_with(NO_SAMPLES)) {
                stopped = None;
            }
            continue;
        }
        let ready: Vec<usize> = (0..set.items.len()).filter(|i| set.ready(&set.items[*i])).collect();
        for i in ready {
            // Asked now, not before: the first of a set may have been drawn just now.
            let base = set.base_file(&set.items[i]);
            let a = &mut set.items[i];
            if stopped.is_some() || cancel.load(Ordering::Relaxed) {
                break;
            }
            if let Some(chat) = swap.chat_came_back() {
                stopped = Some(Stop::ChatCameBack(chat.to_string()));
                break;
            }
            swap.note(format!("{done} of {total} images"));
            // Everyone hears it: a ticket waiting its turn isn't stuck.
            say_all(&format!("Making image {} of {total}: `{}`", done + 1, a.path));
            let t = Instant::now();
            match maker.make(a, base.as_deref(), &style, &ticket, i, &folder) {
                Ok(()) => {
                    let n = a.made.len();
                    let took = t.elapsed().as_secs_f64();
                    tell(&ticket, Told::Say(format!("`{}`: {n} candidates in {took:.0} seconds\n", a.path)));
                    done += 1;
                }
                Err(Stop::Cancelled) => {}
                Err(why) => stopped = Some(why),
            }
        }
        let end = if cancel.load(Ordering::Relaxed) {
            Err(Stop::Cancelled)
        } else if let Some(why) = stopped.clone().filter(|_| set.wants()) {
            Err(why)
        } else {
            Ok(set)
        };
        if setup.batch && end.is_ok() {
            let took = making.elapsed().as_secs_f64();
            tell(&ticket, Told::Say(format!("{done} images in {took:.0} seconds, one swap.\n")));
        }
        tell(&ticket, Told::Done(end));
    }
    let make_secs = making.elapsed().as_secs_f64();
    let back = Instant::now();
    drop(swap); // brings the chat model back
    Some(PassCost {
        at: Utc::now(),
        images: done,
        swapped: setup.batch,
        free_secs,
        make_secs,
        back_secs: back.elapsed().as_secs_f64(),
    })
}

fn framed(a: &Asset) -> bool {
    a.based_on.is_none() && a.series.as_ref().is_some_and(|s| s.framed)
}

fn same_set(a: &Asset, b: &Asset) -> bool {
    matches!((&a.series, &b.series), (Some(x), Some(y)) if x.is(&y.name))
}

struct Maker<'a> {
    maker: &'a dyn AssetMaker,
    swap: &'a Swap,
    retry: &'a [u64],
    cancel: &'a AtomicBool,
}

impl Maker<'_> {
    /// Draw the looks you choose from. Returns how many samples there are.
    fn samples(&self, set: &mut AssetSet, ticket: &str, folder: &Path) -> Result<usize, Stop> {
        std::fs::create_dir_all(folder).map_err(|e| Stop::Trouble(format!("{}: {e}", folder.display())))?;
        let AssetSet { samples: Some(samples), items, .. } = set else { return Ok(0) };
        let (mut drawn, mut wrong, mut can_edit) = (0, String::new(), true);
        for (o, option) in samples.options.iter_mut().enumerate() {
            let mut made: Vec<Option<String>> = vec![];
            for (s, path) in samples.shows.iter().enumerate() {
                let Some((i, a)) = items.iter().enumerate().find(|(_, a)| a.path == *path) else { continue };
                let name = format!("look{}-{o}-{s}", samples.round);
                let mut found = folder.join(format!("{name}.png")).exists();
                let mate = |p: &String| items.iter().any(|b| b.path == *p && a.series.is_some() && same_set(a, b));
                let first: Option<String> =
                    samples.shows[..s].iter().zip(&made).find(|(p, _)| mate(p)).and_then(|(_, m)| m.clone());
                for n in 0..SAMPLE_TRIES {
                    if found {
                        break;
                    }
                    if let Some(chat) = self.swap.chat_came_back() {
                        return Err(Stop::ChatCameBack(chat.to_string()));
                    }
                    // The same seed for every look, so that only the look differs.
                    let n = samples.round * SAMPLE_TRIES + n;
                    let ask = || a.ask(&option.style, ticket, i, n);
                    // A set on one tile starts from its first member in this look.
                    let source = first
                        .as_ref()
                        .and_then(|f: &String| std::fs::read(folder.join(format!("{f}.raw"))).ok())
                        .filter(|_| can_edit);
                    let base = source.clone().filter(|_| a.transparent && framed(a));
                    let edit =
                        source.and_then(|raw| Some((raw, a.edit(first.as_deref(), &option.style, ticket, i, n)?.1)));
                    let raw = match edit {
                        Some((source, change)) => match self.call(|| self.maker.edit(&source, &change))? {
                            Ok(Some(raw)) => Ok(raw),
                            Ok(None) => {
                                can_edit = false;
                                self.draw(&ask())?
                            }
                            Err(e) => Err(e),
                        },
                        None => self.draw(&ask())?,
                    };
                    let done = |r: &[u8]| match &base {
                        Some(base) if can_edit => picture::finish_framed(r, base, a.width, a.height),
                        _ => finish(a, r),
                    };
                    match raw.and_then(|r| done(&r).map(|p| (r, p))) {
                        Ok((raw, png)) => {
                            save(folder, &name, &raw, &png)?;
                            found = true;
                        }
                        Err(e) => wrong = e,
                    }
                }
                drawn += usize::from(found);
                made.push(found.then_some(name));
            }
            option.made = made;
        }
        if drawn == 0 {
            return Err(Stop::Trouble(format!("{NO_SAMPLES}: {wrong}.")));
        }
        Ok(drawn)
    }

    /// Make this round's candidates for one image. A bad image is the next
    /// look's business; Err is only for what stops the whole pass.
    /// `base` is the drawing a variant starts from.
    fn make(
        &self,
        a: &mut Asset,
        base: Option<&str>,
        style: &str,
        ticket: &str,
        index: usize,
        folder: &Path,
    ) -> Result<(), Stop> {
        std::fs::create_dir_all(folder).map_err(|e| Stop::Trouble(format!("{}: {e}", folder.display())))?;
        let mut made = vec![];
        let mut wrong = String::new();
        let mut can_edit = true;
        let raw_of = |name: &str| std::fs::read(folder.join(format!("{name}.raw"))).ok();
        let base_raw = base.and_then(raw_of).filter(|_| a.transparent);
        for n in 0..TRIES {
            if made.len() as u32 == CANDIDATES {
                break;
            }
            let name = a.file(index, n);
            let file = folder.join(format!("{name}.png"));
            if file.exists() {
                made.push(name); // from a pass that didn't get to finish
                continue;
            }
            let edit = a.edit(base, style, ticket, index, n).filter(|_| can_edit);
            let edit = edit.and_then(|(src, ask)| Some((raw_of(&src)?, ask)));
            let drawn = match edit {
                Some((source, ask)) => match self.call(|| self.maker.edit(&source, &ask))? {
                    Ok(None) => {
                        can_edit = false;
                        self.draw(&a.ask(style, ticket, index, n))?
                    }
                    Ok(Some(raw)) => Ok(raw),
                    Err(e) => Err(e),
                },
                None => self.draw(&a.ask(style, ticket, index, n))?,
            };
            let finished = drawn.and_then(|raw| {
                let png = match &base_raw {
                    Some(base) if can_edit && framed(a) => picture::finish_framed(&raw, base, a.width, a.height)?,
                    Some(base) if can_edit => picture::finish_like(&raw, base, a.width, a.height)?,
                    _ => finish(a, &raw)?,
                };
                Ok((raw, png))
            });
            match finished {
                Ok((raw, png)) => {
                    save(folder, &name, &raw, &png)?;
                    made.push(name);
                }
                Err(e) => wrong = e,
            }
        }
        if made.is_empty() {
            a.change = Some(Change { how: How::Redo, defect: wrong, instruction: a.prompt.clone() });
        }
        a.made = made;
        a.state = State::Made;
        Ok(())
    }

    fn draw(&self, ask: &Ask) -> Result<Result<Vec<u8>, String>, Stop> {
        self.call(|| self.maker.make(ask))
    }

    /// Call the image server, waiting out short trouble. The inner Err is
    /// about this one image.
    fn call<T>(&self, f: impl Fn() -> Result<T, MakeError>) -> Result<Result<T, String>, Stop> {
        let mut waits = self.retry.iter();
        let mut freed = false;
        loop {
            if self.cancel.load(Ordering::Relaxed) {
                return Err(Stop::Cancelled);
            }
            match f() {
                Ok(v) => return Ok(Ok(v)),
                Err(MakeError::Refused(m)) => return Ok(Err(m)),
                Err(MakeError::OutOfMemory(_)) if !freed => {
                    freed = true;
                    self.swap.free_images();
                }
                Err(MakeError::OutOfMemory(m)) => return Err(Stop::Trouble(m)),
                Err(MakeError::Down(m)) => match waits.next() {
                    Some(s) => self.wait(Duration::from_secs(*s)),
                    None => return Err(Stop::Trouble(m)),
                },
            }
        }
    }

    fn wait(&self, total: Duration) {
        let end = Instant::now() + total;
        while Instant::now() < end && !self.cancel.load(Ordering::Relaxed) {
            std::thread::sleep(Duration::from_millis(200).min(total));
        }
    }
}

/// A drawing of its own, made into the file.
fn finish(a: &Asset, raw: &[u8]) -> Result<Vec<u8>, String> {
    let png = picture::finish(raw, a.width, a.height, a.transparent)?;
    if a.repeats { picture::repeating(&png) } else { Ok(png) }
}

/// The drawing first: the finished file is what says "done".
fn save(folder: &Path, name: &str, raw: &[u8], png: &[u8]) -> Result<(), Stop> {
    write(&folder.join(format!("{name}.raw")), raw)?;
    write(&folder.join(format!("{name}.png")), png)
}

fn write(path: &Path, bytes: &[u8]) -> Result<(), Stop> {
    let tmp = path.with_extension("tmp");
    std::fs::write(&tmp, bytes)
        .and_then(|()| std::fs::rename(&tmp, path))
        .map_err(|e| Stop::Trouble(format!("{}: {e}", path.display())))
}

#[cfg(test)]
pub(crate) mod tests {
    use super::super::ledger::tests::asset;
    use super::super::ledger::{BasedOn, Look, Series, Verdict};
    use super::super::picture::tests::drawn;
    use super::super::styles::{Samples, StyleOption};
    use super::*;
    use std::sync::Mutex;

    type Answer = Box<dyn Fn(usize, &Ask) -> Result<Vec<u8>, MakeError> + Send + Sync>;

    /// An image model that answers with what `make` says for call number n.
    pub(crate) struct Painter {
        pub(crate) make: Answer,
        pub(crate) asked: Mutex<Vec<String>>,
        pub(crate) edits: bool,
    }

    impl Painter {
        pub(crate) fn new(
            make: impl Fn(usize, &Ask) -> Result<Vec<u8>, MakeError> + Send + Sync + 'static,
        ) -> Arc<Self> {
            Arc::new(Self { make: Box::new(make), asked: Mutex::default(), edits: true })
        }

        pub(crate) fn good() -> Arc<Self> {
            Self::new(|_, _| Ok(drawn([250, 250, 250])))
        }

        fn note(&self, what: &str, ask: &Ask) -> usize {
            let mut asked = self.asked.lock().unwrap();
            asked.push(format!("{what}: {}", ask.prompt));
            asked.len() - 1
        }
    }

    impl AssetMaker for Painter {
        fn make(&self, ask: &Ask) -> Result<Vec<u8>, MakeError> {
            let n = self.note("make", ask);
            (self.make)(n, ask)
        }
        fn edit(&self, _: &[u8], ask: &Ask) -> Result<Option<Vec<u8>>, MakeError> {
            if !self.edits {
                return Ok(None);
            }
            let n = self.note("edit", ask);
            (self.make)(n, ask).map(Some)
        }
        fn unload(&self) -> Result<bool, MakeError> {
            self.asked.lock().unwrap().push("unload".into());
            Ok(true)
        }
    }

    pub(crate) fn setup(maker: Arc<dyn AssetMaker>) -> AssetSetup {
        AssetSetup {
            maker,
            model: "klein".into(),
            batch: true,
            chats: vec![],
            gpu: Default::default(),
            room: || Ok(()),
        }
    }

    fn folder(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("dibber-pass-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        dir
    }

    fn work(ticket: &str, paths: &[&str], folder: &Path) -> Work {
        let items = paths.iter().map(|p| asset(p)).collect();
        Work {
            ticket: ticket.into(),
            set: AssetSet { style: "Flat".into(), items, ..Default::default() },
            folder: folder.join(ticket),
            cancel: Default::default(),
        }
    }

    fn go(s: &AssetSetup, work: Vec<Work>) -> Vec<(String, Result<AssetSet, Stop>)> {
        let done = Mutex::new(vec![]);
        run(s, work, &[0], &|id, told| {
            if let Told::Done(r) = told {
                done.lock().unwrap().push((id.to_string(), r));
            }
        });
        done.into_inner().unwrap()
    }

    #[test]
    fn makes_every_tickets_images_in_one_go() {
        let dir = folder("one-go");
        let p = Painter::good();
        let done = go(&setup(p.clone()), vec![work("T-1", &["a.png", "b.png"], &dir), work("T-2", &["c.png"], &dir)]);
        assert_eq!(done.len(), 2);
        assert!(done.iter().all(|(_, r)| r.as_ref().unwrap().items.iter().all(|a| a.made.len() == 2)));
        let asked = p.asked.lock().unwrap();
        assert_eq!(asked.len(), 7, "two each, and one unload at the end");
        assert_eq!(asked[6], "unload");
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn a_framed_set_shares_its_first_members_frame_in_every_look() {
        let dir = folder("framed");
        let p = Painter::good();
        let mut w = work("T-1", &["crow.png", "fire.png", "ice.png", "wind.png"], &dir);
        for a in &mut w.set.items[1..] {
            a.series = Some(Series { name: "Spells".into(), design: "A tile".into(), framed: true, file: None });
        }
        let look = |name: &str| StyleOption { name: name.into(), style: format!("{name} lines"), made: vec![] };
        let shows = ["crow.png", "fire.png", "ice.png"].map(String::from).to_vec();
        w.set.samples = Some(Samples { options: vec![look("Ink"), look("Wool")], shows, ..Default::default() });
        let (_, done) = go(&setup(p.clone()), vec![w]).remove(0);
        let how = || p.asked.lock().unwrap().iter().map(|a| a[..4].to_string()).collect::<Vec<_>>().join(" ");
        assert_eq!(how(), "make make edit make make edit unlo", "crow, fire, then ice from fire, per look");

        let mut set = done.unwrap();
        assert!(set.answer_looks(Some("Wool"), ""));
        p.asked.lock().unwrap().clear();
        go(&setup(p.clone()), vec![Work { set, ..work("T-1", &[], &dir) }]);
        assert_eq!(how(), "edit edit unlo", "the wind too");
        assert!(p.asked.lock().unwrap()[0].contains("Wool lines"));
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn an_interrupted_pass_makes_only_what_is_missing() {
        let dir = folder("resume");
        let p = Painter::new(|n, _| if n < 3 { Ok(drawn([250; 3])) } else { Err(MakeError::Down("gone".into())) });
        let done = go(&setup(p), vec![work("T-1", &["a.png", "b.png"], &dir)]);
        assert_eq!(done[0].1, Err(Stop::Trouble("gone".into())));
        let p = Painter::good();
        let done = go(&setup(p.clone()), vec![work("T-1", &["a.png", "b.png"], &dir)]);
        assert!(done[0].1.as_ref().unwrap().items.iter().all(|a| a.made.len() == 2));
        assert_eq!(p.asked.lock().unwrap().iter().filter(|a| a.starts_with("make")).count(), 1);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn one_bad_image_does_not_sink_the_rest() {
        let dir = folder("bad-one");
        let p = Painter::new(|n, _| match n {
            0..4 => Err(MakeError::Refused("not that".into())),
            _ => Ok(drawn([250; 3])),
        });
        let done = go(&setup(p), vec![work("T-1", &["a.png", "b.png"], &dir)]);
        let set = done[0].1.as_ref().unwrap();
        assert_eq!((set.items[0].made.len(), set.items[1].made.len()), (0, 2));
        assert_eq!(set.items[0].change.as_ref().unwrap().defect, "not that");
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn out_of_memory_gets_one_clean_start() {
        let dir = folder("oom");
        let full = || Err(MakeError::OutOfMemory("full".into()));
        let once = Painter::new(move |n, _| if n == 0 { full() } else { Ok(drawn([250; 3])) });
        assert!(go(&setup(once.clone()), vec![work("T-1", &["a.png"], &dir)])[0].1.is_ok());
        assert_eq!(once.asked.lock().unwrap()[1], "unload");
        let always = Painter::new(move |_, _| full());
        let done = go(&setup(always), vec![work("T-2", &["a.png"], &dir)]);
        assert_eq!(done[0].1, Err(Stop::Trouble("full".into())));
        std::fs::remove_dir_all(dir).unwrap();
    }

    fn with_looks(ticket: &str, folder: &Path) -> Work {
        let mut w = work(ticket, &["crow.png", "gem.png"], folder);
        let option = |n: &str| StyleOption { name: n.into(), style: format!("{n} style"), made: vec![] };
        let options = vec![option("Ink"), option("Paper")];
        w.set.samples = Some(Samples { options, shows: vec!["crow.png".into()], ..Default::default() });
        w
    }

    #[test]
    fn only_the_looks_are_drawn_until_you_pick_one() {
        let dir = folder("looks");
        let p = Painter::new(|n, _| if n == 0 { Err(MakeError::Refused("no".into())) } else { Ok(drawn([250; 3])) });
        let done = go(&setup(p.clone()), vec![with_looks("T-1", &dir)]);
        let set = done[0].1.as_ref().unwrap();
        assert!(set.items.iter().all(|a| a.state == State::Wanted && a.made.is_empty()));
        let made: Vec<_> = set.samples.as_ref().unwrap().options.iter().map(|o| o.made[0].clone().unwrap()).collect();
        assert_eq!(made, ["look0-0-0", "look0-1-0"]);
        let asked = p.asked.lock().unwrap().clone();
        assert!(asked.len() == 4 && asked[2].starts_with("make: A crow. Paper style."), "{asked:?}");
        // Started again after a crash, it finds them.
        let again = Painter::good();
        assert!(go(&setup(again.clone()), vec![with_looks("T-1", &dir)])[0].1.is_ok());
        assert_eq!(*again.asked.lock().unwrap(), ["unload"]);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn looks_that_fail_are_a_card_and_do_not_stop_the_others() {
        let dir = folder("looks-fail");
        let p = Painter::new(|n, _| if n < 6 { Err(MakeError::Refused("no".into())) } else { Ok(drawn([250; 3])) });
        let done = go(&setup(p), vec![with_looks("T-1", &dir), work("T-2", &["a.png"], &dir)]);
        assert!(matches!(&done[0].1, Err(Stop::Trouble(why)) if why.contains("None of the looks")));
        assert!(done[1].1.is_ok());
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn a_variant_is_an_edit_of_its_base() {
        let dir = folder("variant");
        let mut w = work("T-1", &["crow.png", "dizzy.png"], &dir);
        w.set.items[1].based_on = Some(BasedOn { path: "crow.png".into(), change: "Make it dizzy".into(), file: None });
        let p = Painter::good();
        let mut set = go(&setup(p.clone()), vec![w]).remove(0).1.unwrap();
        assert_eq!((set.items[0].made.len(), set.items[1].state), (2, State::Wanted), "it waits for the crow");
        let crow = &mut set.items[0];
        (crow.state, crow.best) = (State::Accepted, crow.made.pop());
        let w = Work { ticket: "T-1".into(), set, folder: dir.join("T-1"), cancel: Default::default() };
        let set = go(&setup(p.clone()), vec![w]).remove(0).1.unwrap();
        assert_eq!(set.items[1].made.len(), 2);
        let edits = p.asked.lock().unwrap().iter().filter(|a| a.starts_with("edit: Make it dizzy. Keep")).count();
        assert_eq!(edits, 2);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn a_stopped_ticket_leaves_the_others_alone() {
        let dir = folder("cancel");
        let (a, b) = (work("T-1", &["a.png"], &dir), work("T-2", &["b.png"], &dir));
        a.cancel.store(true, Ordering::Relaxed);
        let done = go(&setup(Painter::good()), vec![a, b]);
        assert_eq!(done[0].1, Err(Stop::Cancelled));
        assert!(done[1].1.is_ok());
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn an_edit_starts_from_the_best_version_or_is_drawn_again() {
        for edits in [true, false] {
            let dir = folder(&format!("edit-{edits}"));
            let mut w = work("T-1", &["a.png"], &dir);
            std::fs::create_dir_all(&w.folder).unwrap();
            std::fs::write(w.folder.join("0-r1-0.raw"), b"before").unwrap();
            let a = &mut w.set.items[0];
            (a.round, a.best) = (1, Some("0-r1-0".into()));
            a.looks = vec![Look {
                number: 1,
                verdict: Verdict::Fix,
                saw: String::new(),
                defect: "no beak".into(),
                image: None,
            }];
            a.change = Some(Change { how: How::Edit, defect: "no beak".into(), instruction: "Add a beak".into() });
            let p = Arc::new(Painter { make: Box::new(|_, _| Ok(drawn([250; 3]))), asked: Mutex::default(), edits });
            let done = go(&setup(p.clone()), vec![w]);
            assert_eq!(done[0].1.as_ref().unwrap().items[0].made, ["0-r2-0", "0-r2-1"]);
            let first = p.asked.lock().unwrap()[0].clone();
            let want = if edits { "edit: Add a beak. Keep" } else { "make: A crow. Add a beak. Flat." };
            assert!(first.starts_with(want), "{first}");
            std::fs::remove_dir_all(dir).unwrap();
        }
    }
}
