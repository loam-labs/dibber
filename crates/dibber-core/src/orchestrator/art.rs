//! Asset tickets: when a pass starts, running it, the look afterwards, and
//! putting the finished images on the ticket's branch. See `assets/`.
//!
//! Code decides when to swap models, never a model: an agent sees one ticket,
//! this sees them all. With batching, a pass waits until nothing quicker is
//! left to do, and then makes every image that is ready.

use std::cell::RefCell;
use std::collections::BTreeMap;

use super::*;
use crate::assets::desk::{Asked, Desk};
use crate::assets::judge::in_set;
use crate::assets::ledger::{Asset, AssetSet, Needed, Series, State, TRY_AGAIN, USE_PLACEHOLDERS};
use crate::assets::pass::{self, Stop, Told, Work};
use crate::assets::styles;
use crate::assets::swap::{AssetSetup, Swap};
use crate::assets::{picture, references};

/// How long to leave the chat model to another program that took it back.
const CHAT_CAME_BACK: Duration = Duration::from_secs(120);

/// What the refiner is told, so it doesn't plan the drawing itself.
pub(super) const PICTURES: &str = "\
Dibber makes the pictures this project needs, with an image model. Right after you propose the tickets it plans every \
picture from them, and shows the plan to the product manager with your spec. So write no ticket for making, finding or \
swapping in art, and no placeholder art into a ticket. Each ticket that shows a picture says what it shows, where, and \
how large it looks beside the other things. Name no files and no pixel sizes for pictures: the plan sets both, and \
Dibber adds them to the tickets. After the spec they pick the look from real pictures, so don't offer art styles \
to choose from. Only when the request says nothing about the look, ask once whether they have a direction in mind, with \
the options \"No, show me a few looks\" and \"Yes\", and say that a note can describe it, name something it should feel \
like, or give the path of a picture they like. A direction they gave goes into the tickets in their words.";

/// Who makes images, for the orchestrator (None in its config = nobody).
#[derive(Clone)]
pub struct AssetSource {
    /// The image model's name.
    pub model: String,
    /// Images and chat take turns on one graphics card.
    pub batch: bool,
    /// Connects to the server; called on the pass's own thread.
    pub connect: Arc<dyn Fn() -> Result<AssetSetup> + Send + Sync>,
    /// Seconds before each retry of a server that doesn't answer.
    pub retry_secs: &'static [u64],
}

impl AssetSource {
    /// What `[assets]` in the global config says.
    pub fn from_config(g: &GlobalConfig) -> Option<Self> {
        if g.assets.image_model.trim().is_empty() {
            return None;
        }
        let config = g.clone();
        Some(Self {
            model: g.assets.image_model.clone(),
            batch: g.batches_assets(),
            connect: Arc::new(move || AssetSetup::from_config(&config)?.context("no image model is picked")),
            retry_secs: pass::RETRY_SECS,
        })
    }
}

/// The part of a run that is about images.
pub(super) enum ImageStep {
    /// The refiner: plan them right after the spec.
    Plan(PlanImages),
    /// Not an agent run, but a look at what a pass made.
    Look(Look),
    /// The reviewer: after it approves, a look at the images where they're used.
    InPlace { desk: Desk, prompt: String },
    /// The tester: after its scenarios, a look at the screenshots it took, and a
    /// second question about what that look complains of.
    Screens { prompt: String, doubts: String, request: String, pictures: String },
}

/// What the refiner's run needs to plan images after its spec.
pub(super) struct PlanImages {
    pub(super) prompt: String,
    pub(super) request: String,
    pub(super) project: String,
    /// The look the project has already. None = you pick one (`styles.rs`).
    pub(super) style: Option<String>,
    pub(super) styles_prompt: String,
    /// Pictures you named as inspiration.
    pub(super) references: Vec<PathBuf>,
}

/// What the look at an asset ticket's images needs.
pub(super) struct Look {
    pub(super) set: AssetSet,
    pub(super) folder: PathBuf,
    pub(super) prompt: String,
    /// For the look at all of them together, with finished ones from before.
    pub(super) set_prompt: String,
    pub(super) others: Vec<(String, PathBuf)>,
    /// For writing other looks, when you asked for them.
    pub(super) styles_prompt: String,
    pub(super) request: String,
    pub(super) references: Vec<PathBuf>,
}

/// Finished images from earlier tickets that new ones are compared with.
const MAX_OTHERS: usize = 5;

impl Orchestrator {
    pub(super) fn asset_folder(&self, id: &str) -> PathBuf {
        self.cfg.repo.join(DIBBER_DIR).join("assets").join(id)
    }

    /// Start a pass if this is the moment for one. `ready` is every other
    /// ticket that could start. True = start nothing else now: a pass is
    /// running, or waits for the running agents to finish.
    pub(super) fn schedule_images(&mut self, ready: &[String]) -> bool {
        let batch = self.cfg.assets.as_ref().is_some_and(|a| a.batch);
        if self.running.values().any(|r| r.role == Role::Artist) {
            return batch;
        }
        if self.images_hold.is_some_and(|until| Instant::now() < until) {
            return false;
        }
        let images: Vec<String> = self
            .board
            .all()
            .filter(|t| matches!(workflow::claim_for(t), Some((Role::Artist, _))))
            // Looks to choose from touch no code: the sooner you see them, the better.
            .filter(|t| !self.running.contains_key(t.id()) && (self.board.deps_done(t) || choosing(t)))
            .map(|t| t.id().to_string())
            .collect();
        if images.is_empty() || !self.setup.code_ready {
            return false;
        }
        if batch {
            // Code that can go on goes on, unless other work waits for the images.
            let waited_for = self.board.all().any(|t| {
                !matches!(t.meta.status, Status::Done | Status::Dismissed)
                    && t.meta.depends_on.iter().any(|d| images.contains(d))
            });
            // Specs, reviews and fixes first: each may add images to the batch.
            // But a code ticket that goes back and forth can't hold up art that
            // others wait for: it kept a set of icons waiting for minutes.
            let first = |id: &String| {
                let t = self.board.get(id);
                t.is_none_or(|t| t.meta.status != Status::Todo && !(waited_for && t.meta.kind == Kind::Task))
            };
            if ready.iter().any(first) {
                return false;
            }
            if !ready.is_empty() && !waited_for {
                return false;
            }
            if !self.running.is_empty() {
                return true; // let them finish, and start nothing new
            }
        }
        if self.start_pass(images) {
            // No worker will report back about those, so nothing else would
            // wake the scheduler for their review.
            self.schedule();
            return true;
        }
        batch
    }

    /// True = no pass is needed, and tickets with nothing left to draw moved
    /// on to their review.
    fn start_pass(&mut self, ids: Vec<String>) -> bool {
        let mut work = vec![];
        let mut moved_on = false;
        let mut runs: HashMap<String, u64> = HashMap::new();
        for id in ids {
            match self.claim_images(&id) {
                Ok(Some((w, run))) => {
                    runs.insert(id, run);
                    work.push(w);
                }
                Ok(None) => moved_on = true,
                Err(e) => self.emit(Event::Error(format!("{id}: could not start: {e:#}"))),
            }
        }
        if work.is_empty() {
            return moved_on;
        }
        let Some(source) = self.cfg.assets.clone() else {
            for id in runs.into_keys() {
                let out = trouble("No image model is picked in Settings, so these images can't be made.");
                if let Err(e) = self.finish(&id, out, Usage::default(), String::new()) {
                    self.emit(Event::Error(format!("{id}: {e:#}")));
                }
            }
            return false;
        };
        let logs: HashMap<String, Transcript> =
            runs.keys().map(|id| (id.clone(), Transcript::open(&self.transcript_path(id, Role::Artist)))).collect();
        let repo = self.cfg.repo.clone();
        let tx = self.tx.clone();
        let spawned = std::thread::Builder::new().name("dibber-images".into()).spawn(move || {
            let logs = RefCell::new(logs);
            let send = |id: &str, msg: WorkerMsg| {
                let run = runs.get(id).copied().unwrap_or_default();
                let _ = tx.send(Input::Worker { ticket: id.to_string(), run, msg });
            };
            let tell = |id: &str, told: Told| match told {
                Told::Say(text) => {
                    let e = AgentEvent::Text { text };
                    if let Some(l) = logs.borrow_mut().get_mut(id) {
                        l.write(&e);
                    }
                    send(id, WorkerMsg::Event(e));
                }
                Told::Done(result) => {
                    let outcome = match result {
                        Ok(set) => Outcome::Images(Box::new(set)),
                        Err(Stop::Cancelled) => Outcome::Cancelled,
                        Err(Stop::ChatCameBack(chat)) => {
                            let _ = tx.send(Input::ImagesLater(format!(
                                "{chat} was loaded again by another program, so Dibber stopped making images. It \
                                 carries on in {} minutes; finished images are kept.",
                                CHAT_CAME_BACK.as_secs() / 60
                            )));
                            Outcome::Cancelled
                        }
                        Err(Stop::Trouble(why)) => trouble(&why),
                    };
                    if let Some(l) = logs.borrow_mut().get_mut(id) {
                        l.finish(&outcome);
                    }
                    let model = source.model.clone();
                    send(id, WorkerMsg::Done { outcome: Box::new(outcome), usage: Usage::default(), model });
                }
            };
            match (source.connect)() {
                Ok(setup) => {
                    if let Some(cost) = pass::run(&setup, work, source.retry_secs, &tell) {
                        let _ = cost.append(&repo); // only the retro misses it
                    }
                }
                Err(e) => work.iter().for_each(|w| tell(&w.ticket, Told::Done(Err(Stop::Trouble(format!("{e:#}")))))),
            }
        });
        match spawned {
            Ok(thread) => self.pass_thread = Some(thread),
            Err(e) => self.emit(Event::Error(format!("the images could not start: {e}"))), // the watchdog frees the tickets
        }
        false
    }

    /// Take an asset ticket for the pass. None = there is nothing left to
    /// make (its branch only needs its images again), so it is done already.
    fn claim_images(&mut self, id: &str) -> Result<Option<(Work, u64)>> {
        let mut t = self.board.get(id).cloned().context("no such ticket")?;
        let from = t.meta.status;
        let mut set = t.meta.assets.clone().context("the ticket lists no images")?;
        // The art guide counts, also when you edited it since the plan.
        if set.choosing().is_none()
            && let Some((style, series)) = self.art_guide()
        {
            set.style = style;
            for s in set.items.iter_mut().filter_map(|a| a.series.as_mut()) {
                if let Some(known) = series.iter().find(|k| k.is(&s.name)) {
                    s.design = known.design.clone();
                }
            }
            t.meta.assets = Some(set.clone());
        }
        workflow::start_claim(&mut t)?;
        self.save(t, Some(from), "dibber", None)?;
        let cancel = Arc::new(AtomicBool::new(false));
        let run = self.track(id, Role::Artist, cancel.clone());
        if !set.wants() {
            self.finish(id, Outcome::Images(Box::new(set)), Usage::default(), String::new())?;
            return Ok(None);
        }
        let model = self.cfg.assets.as_ref().map(|a| a.model.clone()).unwrap_or_default();
        self.emit(Event::RunStarted { ticket: id.to_string(), role: Role::Artist, model });
        Ok(Some((Work { ticket: id.to_string(), set, folder: self.asset_folder(id), cancel }, run)))
    }

    /// The reviewer's look at the images: the chat model, but not an agent run.
    pub(super) fn prepare_look(&mut self, t: &Ticket, cancel: Arc<AtomicBool>) -> Result<Job> {
        let role = Role::Reviewer;
        let provider = (self.cfg.providers)(&ModelPick::Role { role, ticket_tier: t.meta.tier.clone() })?;
        let model = provider.model_name();
        self.emit(Event::RunStarted { ticket: t.id().to_string(), role, model: model.clone() });
        let repo = self.cfg.repo.clone();
        let mut ctx = ToolCtx::new(repo.clone(), self.cfg.project.shell_prefix());
        ctx.cancel = cancel;
        let request = self.request_of(t);
        let note = t.meta.assets.as_ref().and_then(|s| s.samples.as_ref()?.note.as_deref()).unwrap_or("");
        // What you say on the card is the latest, so it comes first.
        let references = references::named(&format!("{note}\n{request}"), &repo);
        Ok(Job {
            spec: roles::build(role, &repo, &self.cfg.project)?,
            input: RunInput::default(),
            provider,
            model,
            ctx,
            max_turns: 1,
            transcript: self.transcript_path(t.id(), role),
            first_look: None,
            images: Some(ImageStep::Look(Look {
                set: t.meta.assets.clone().context("the ticket lists no images")?,
                folder: self.asset_folder(t.id()),
                prompt: roles::load_prompt("asset_reviewer", &repo)?,
                set_prompt: roles::load_prompt("asset_set", &repo)?,
                others: self.finished_images(t),
                styles_prompt: roles::load_prompt("asset_styles", &repo)?,
                request,
                references,
            })),
        })
    }

    /// The style and the sets in the project's art guide, as merged.
    fn art_guide(&self) -> Option<(String, Vec<Series>)> {
        let file = format!("{}:.agents/skills/{}/{}", self.base_ref(), styles::GUIDE, crate::skills::SKILL_FILE);
        let text = git::git(&self.cfg.repo, &["show", &file]).ok()?;
        Some((styles::read_guide(&text)?, styles::read_series(&text)))
    }

    /// What the images share already: the art guide's style, or the one of
    /// the latest images in a project from before there were guides.
    fn known_style(&self) -> Option<(String, Vec<Series>)> {
        self.art_guide().or_else(|| {
            let made = |t: &&Ticket| t.meta.kind == Kind::Asset && t.meta.status == Status::Done;
            let style = |t: &Ticket| t.meta.assets.as_ref().map(|s| s.style.clone()).filter(|s| !s.is_empty());
            Some((self.board.all().filter(made).filter_map(style).last()?, vec![]))
        })
    }

    /// Merged images from other tickets to compare with: the ones of the same
    /// sets first, then the latest.
    fn finished_images(&self, t: &Ticket) -> Vec<(String, PathBuf)> {
        let mine = |path: &str| t.meta.assets.iter().flat_map(|s| &s.items).any(|a| a.path == path);
        let sets = t.meta.assets.as_ref().map(AssetSet::series).unwrap_or_default();
        let ours = |a: &Asset| a.series.as_ref().is_some_and(|s| sets.iter().any(|m| m.is(&s.name)));
        let mut found: Vec<((bool, String), String, PathBuf)> = self
            .desk(t.id())
            .into_iter()
            .flat_map(|d| d.known)
            .filter(|(path, (_, a, merged))| *merged && a.state == State::Accepted && !mine(path))
            .filter_map(|(path, (id, a, _))| {
                let what = format!("{path}{}", in_set(&a));
                let rank = (ours(&a), id.clone());
                Some((rank, what, self.asset_folder(&id).join(format!("{}.png", a.best?))))
            })
            .collect();
        found.sort_by(|a, b| b.0.cmp(&a.0));
        found.into_iter().take(MAX_OTHERS).map(|(_, path, file)| (path, file)).collect()
    }

    /// What was asked for, for whoever writes the looks.
    fn request_of(&self, t: &Ticket) -> String {
        let parent = t.meta.parent.as_ref().and_then(|p| self.board.get(p)).unwrap_or(t);
        let text = [sections::USER_STORY, sections::CONVERSATION].iter().filter_map(|s| parent.section(s));
        format!("{}\n\n{}", parent.meta.title, text.collect::<Vec<_>>().join("\n\n"))
    }

    /// A variant of an image that an earlier ticket made needs that drawing
    /// in its own folder. Without it, it is drawn from its description.
    fn bring_base(&self, a: &mut Asset, inside: &[String], folder: &Path, n: usize) {
        self.bring_frame(a, folder);
        let Some(on) = a.based_on.as_mut().filter(|b| !inside.contains(&b.path)) else { return };
        let known = self.desk("").and_then(|mut d| d.known.remove(&on.path));
        let best = known.filter(|(_, a, _)| a.state == State::Accepted).and_then(|(id, a, _)| Some((id, a.best?)));
        let name = format!("{n}-base");
        let copied = best.is_some_and(|(id, best)| {
            let from = self.asset_folder(&id).join(format!("{best}.raw"));
            std::fs::create_dir_all(folder)
                .and_then(|()| std::fs::copy(from, folder.join(format!("{name}.raw"))))
                .is_ok()
        });
        if copied {
            on.file = Some(name);
        } else {
            a.based_on = None;
        }
    }

    /// One more image for a framed set of an earlier ticket: a drawing with
    /// that frame comes along, so the new one sits on the very same tile. It is
    /// the one that ticket started from: copies of copies drift in colour.
    fn bring_frame(&self, a: &mut Asset, folder: &Path) {
        let Some(s) = &mut a.series else { return };
        s.file = None;
        let known = self.desk("").map(|d| d.known).unwrap_or_default();
        let made = known.into_values().filter(|(_, b, _)| b.state == State::Accepted && b.based_on.is_none());
        let mut ours = made.filter(|(_, b, _)| b.series.as_ref().is_some_and(|x| x.framed && x.is(&s.name)));
        let Some((id, ..)) = ours.next() else { return };
        let set = self.board.get(&id).and_then(|t| t.meta.assets.as_ref());
        let Some(best) = set.and_then(|set| set.frame(&s.name)) else { return };
        s.framed = true;
        let name = if best.starts_with("frame-") { best.clone() } else { format!("frame-{id}-{best}") };
        let copied = std::fs::create_dir_all(folder).and_then(|()| {
            let from = self.asset_folder(&id).join(format!("{best}.raw"));
            std::fs::copy(from, folder.join(format!("{name}.raw")))
        });
        s.file = copied.ok().map(|_| name);
    }

    pub(super) fn transcript_path(&self, id: &str, role: Role) -> PathBuf {
        let name = format!("{}-{}.jsonl", Utc::now().format("%Y%m%d-%H%M%S"), role.as_str());
        self.cfg.repo.join(DIBBER_DIR).join("runs").join(id).join(name)
    }

    /// The refiner's run also plans the images, when someone can make them.
    pub(super) fn image_planning(&self, t: &Ticket) -> Option<PlanImages> {
        self.cfg.assets.as_ref()?;
        let repo = &self.cfg.repo;
        let files = git::git(repo, &["ls-files"]).unwrap_or_default();
        let is_image = |f: &&str| crate::assets::ledger::usable_path(f) || f.ends_with(".svg");
        let images: Vec<&str> = files.lines().filter(is_image).take(60).collect();
        let mut folders: Vec<&str> = files
            .lines()
            .filter_map(|f| f.rsplit_once('/'))
            .map(|(dir, _)| dir)
            .filter(|d| !d.starts_with('.'))
            .collect();
        folders.dedup();
        folders.truncate(60);
        let list = |of: &[&str]| if of.is_empty() { "none".to_string() } else { of.join(", ") };
        let known = self.known_style();
        let mut project = format!("Folders: {}\nImages it already has: {}", list(&folders), list(&images));
        if let Some((style, series)) = &known {
            project.push_str(&format!("\nIts art style: {style}"));
            for s in series {
                project.push_str(&format!("\nIts set {}: {}", s.name, s.design));
            }
        }
        let style = known.map(|(style, _)| style);
        let bases: String = self
            .desk(t.id())
            .into_iter()
            .flat_map(|d| d.known.into_values())
            .filter(|(_, a, merged)| *merged && a.state == State::Accepted && a.based_on.is_none())
            .map(|(_, a, _)| format!("- `{}` {}: {}\n", a.path, a.size(), a.prompt))
            .collect();
        if !bases.is_empty() {
            project.push_str(&format!("\nPossible bases for variants:\n{bases}"));
        }
        let request = format!("{}\n\n{}", t.meta.title, t.section(sections::CONVERSATION).unwrap_or(""));
        Some(PlanImages {
            references: references::named(&request, repo),
            style,
            styles_prompt: roles::load_prompt("asset_styles", repo).ok()?,
            prompt: roles::load_prompt("asset_planner", repo).ok()?,
            request,
            project,
        })
    }

    /// The images of an approved spec become asset tickets, at most two: what
    /// code waits for, and what a placeholder stands in for until the code
    /// is merged. `tasks` are the request's new tickets, in the plan's order.
    pub(super) fn fan_out_images(&mut self, parent: &Ticket, tasks: &[String]) -> Result<()> {
        let Some(plan) = parent.meta.assets.clone() else { return Ok(()) };
        // Tickets that come later, from a walkthrough, find them made.
        if self.board.all().any(|t| t.meta.kind == Kind::Asset && t.meta.parent.as_deref() == Some(parent.id())) {
            return Ok(());
        }
        let skeleton = roles::open_skeleton(self.board.all()).map(|t| t.id().to_string());
        let can_wait: Vec<String> = tasks.iter().filter(|id| Some(*id) != skeleton.as_ref()).cloned().collect();
        let mut first = None;
        for needed in [Needed::BeforeCode, Needed::PlaceholderOk] {
            let mut items: Vec<Asset> = plan.items.iter().filter(|a| a.needed == needed).cloned().collect();
            if items.is_empty() {
                continue;
            }
            let mut users: Vec<String> = vec![];
            for a in &mut items {
                let named: Vec<String> = a.used_by.drain(..).filter_map(|i| tasks.get(i).cloned()).collect();
                users.extend(if named.is_empty() { can_wait.clone() } else { named });
            }
            users.sort();
            users.dedup();
            let id = self.board.next_id(Kind::Asset);
            let title = match needed {
                Needed::BeforeCode => format!("Make the images for {}", parent.meta.title),
                Needed::PlaceholderOk => format!("Replace the placeholder images in {}", parent.meta.title),
            };
            let mut t = Ticket::new(&id, title, Kind::Asset, Status::Todo);
            t.meta.parent = Some(parent.id().to_string());
            t.meta.size = Some(crate::ticket::Size::S);
            t.meta.priority = parent.meta.priority.clone();
            t.meta.goal = parent.meta.goal.clone();
            // A new project's folders come with its skeleton.
            t.meta.depends_on = match needed {
                Needed::BeforeCode => skeleton.iter().cloned().collect(),
                Needed::PlaceholderOk => users.clone(),
            };
            let samples = plan.samples.clone().filter(|s| items.iter().any(|a| s.shows.contains(&a.path)));
            if samples.is_some() {
                first = Some(id.clone());
            } else {
                t.meta.depends_on.extend(first.clone()); // it has the look the others follow
            }
            let inside: Vec<String> = items.iter().map(|a| a.path.clone()).collect();
            let folder = self.asset_folder(&id);
            items.iter_mut().enumerate().for_each(|(n, a)| self.bring_base(a, &inside, &folder, n));
            t.set_section(sections::GOAL, "Make these images in one shared style.");
            t.set_section(sections::CONTEXT, format!("Part of {}: {}", parent.id(), parent.meta.title));
            let files: String = items.iter().map(Asset::line).collect();
            let set = AssetSet { style: plan.style.clone(), samples, items, unseen: false };
            t.set_section(sections::IMAGES, set.render());
            t.meta.assets = Some(set);
            self.save(t, None, "dibber", None)?;
            for user in users {
                let Some(mut task) = self.board.get(&user).cloned() else { continue };
                let waits = needed == Needed::BeforeCode && can_wait.contains(&user);
                let when = if waits {
                    "These images are in the project already"
                } else {
                    "Placeholders of the right size are at these paths, and Dibber replaces them with the finished \
                     images after this ticket"
                };
                if waits {
                    task.meta.depends_on.push(id.clone());
                }
                task.append_section(
                    sections::CONTEXT,
                    &format!(
                        "{when}. Use the ones this ticket needs from their paths. The files are \
                         larger than they should look on screen, so scale each to the size given here (skill \
                         `using-pictures`). Don't draw, replace or inline your \
                         own.\n\n{files}"
                    ),
                );
                let status = task.meta.status;
                self.save(task, Some(status), "dibber", None)?;
            }
        }
        Ok(())
    }

    /// The finished images of a request.
    pub(super) fn pictures_of(&self, request: &str) -> Vec<Asset> {
        let made = |t: &&Ticket| t.meta.kind == Kind::Asset && t.meta.status == Status::Done;
        let ours = self.board.all().filter(made).filter(|t| t.meta.parent.as_deref() == Some(request));
        let items = ours.filter_map(|t| t.meta.assets.as_ref()).flat_map(|s| &s.items);
        items.filter(|a| a.state == State::Accepted).cloned().collect()
    }

    /// Images of a request whose name appears in no file of the project. Made
    /// and then forgotten: a map stayed bare with its trees in the repo.
    pub(super) fn unused_pictures(&self, request: &str) -> Option<String> {
        let base = self.base_ref();
        let unused = |a: &Asset| {
            let file = a.path.rsplit('/').next().unwrap_or(&a.path);
            !git::code_names(&self.cfg.repo, &base, file.rsplit_once('.').map_or(file, |(stem, _)| stem))
        };
        let list: String = self
            .pictures_of(request)
            .iter()
            .filter(|a| unused(a))
            .map(|a| format!("- `{}`: {}\n", a.path, a.prompt))
            .collect();
        (!list.is_empty()).then_some(list)
    }

    /// What a ticket's agent may ask for (`assets/desk.rs`), if anyone can make it.
    pub(super) fn desk(&self, id: &str) -> Option<Desk> {
        self.cfg.assets.as_ref()?;
        let request = self.board.get(id).and_then(|t| t.meta.parent.as_ref());
        let mut known: BTreeMap<String, (String, Asset, bool)> = BTreeMap::new();
        let mut settled = BTreeMap::new();
        // In ticket order: the last ticket to make an image is the one that knows it.
        for t in self.board.all().filter(|t| t.meta.kind == Kind::Asset) {
            let (maker, status) = (t.id(), &t.meta.status);
            for a in t.meta.assets.iter().flat_map(|s| &s.items) {
                let finished = known.get(&a.path).is_some_and(|(.., merged)| *merged);
                match status {
                    Status::Done => {
                        settled.remove(&a.path);
                    }
                    // A new request may ask for what was turned down in this one.
                    Status::Dismissed => {
                        if finished && request.is_some() && t.meta.parent.as_ref() == request {
                            let why = format!("The product manager turned down {maker}, which would have changed it.");
                            settled.insert(a.path.clone(), why);
                        }
                        continue;
                    }
                    // A correction that waits: until it is merged, the finished image stands.
                    _ if finished => {
                        settled.insert(a.path.clone(), format!("{maker} corrects it already."));
                        continue;
                    }
                    _ => {}
                }
                known.insert(a.path.clone(), (maker.to_string(), a.clone(), *status == Status::Done));
            }
        }
        Some(Desk { file: self.asset_folder(id).join("asked.json"), known, settled })
    }

    /// The agent on `id` handed in its work: the images it asked for become an
    /// asset ticket that follows it, or join one that hasn't started.
    pub(super) fn file_asked(&mut self, id: &str) -> Result<()> {
        let Some(desk) = self.desk(id) else { return Ok(()) };
        let mut asked = desk.asked()?;
        if asked.is_empty() {
            return Ok(());
        }
        let from = self.board.get(id).cloned().context("ticket vanished")?;
        let parent = from.meta.parent.as_ref().and_then(|p| self.board.get(p)).cloned();
        let open = |t: &&Ticket| {
            t.meta.kind == Kind::Asset
                && t.meta.status == Status::Todo
                && t.meta.parent.is_some()
                && t.meta.parent == from.meta.parent
                && !self.running.contains_key(t.id())
                && !self.board.all().any(|x| x.meta.depends_on.iter().any(|d| d == t.id()))
        };
        let open = self.board.all().find(open).cloned();
        let is_new = open.is_none();
        let mut t = open.unwrap_or_else(|| {
            let what = parent.as_ref().map_or(from.meta.title.as_str(), |p| p.meta.title.as_str());
            let title = format!("Make the images {id} asked for, for {what}");
            let mut t = Ticket::new(self.board.next_id(Kind::Asset), title, Kind::Asset, Status::Todo);
            t.meta.parent = from.meta.parent.clone();
            t.meta.size = Some(crate::ticket::Size::S);
            t.meta.priority = from.meta.priority.clone();
            t.meta.goal = from.meta.goal.clone();
            t.set_section(sections::GOAL, "Make these images in one shared style.");
            t.set_section(sections::CONTEXT, format!("Asked for while working on {id}: {}", from.meta.title));
            t
        });
        // The request's own look, else the look of the image that comes back,
        // else the one the project's latest images share.
        let style_of = |t: &Ticket| t.meta.assets.as_ref().map(|s| s.style.clone()).filter(|s| !s.is_empty());
        let maker = asked.iter().find_map(|a| a.from.as_ref()).and_then(|id| self.board.get(id));
        let latest = || self.board.all().filter(|t| t.meta.kind == Kind::Asset).filter_map(style_of).last();
        let style = parent.as_ref().and_then(style_of).or(maker.and_then(style_of)).or_else(latest).unwrap_or_default();
        let mut set = t.meta.assets.take().unwrap_or(AssetSet { style, ..Default::default() });
        asked.retain(|a| !set.items.iter().any(|b| b.path == a.asset.path));
        let folder = self.asset_folder(t.id());
        for Asked { mut asset, from } in asked {
            // Its best version comes along: an edit starts from it.
            if let (Some(maker), Some(best)) = (from, asset.best.take()) {
                let name = format!("{}-sent", set.items.len());
                std::fs::create_dir_all(&folder)?;
                for ext in ["png", "raw"] {
                    let source = self.asset_folder(&maker).join(format!("{best}.{ext}"));
                    std::fs::copy(&source, folder.join(format!("{name}.{ext}")))
                        .with_context(|| format!("copying {}", source.display()))?;
                }
                asset.best = Some(name);
                // And so does what each look was about, or the ticket shows empty frames.
                for l in &mut asset.looks {
                    let name = format!("{}-was-{}", set.items.len(), l.number);
                    let brought = l.image.take().is_some_and(|image| {
                        let source = self.asset_folder(&maker).join(format!("{image}.png"));
                        std::fs::copy(source, folder.join(format!("{name}.png"))).is_ok()
                    });
                    l.image = brought.then_some(name);
                }
            }
            let inside: Vec<String> = set.items.iter().map(|a| a.path.clone()).collect();
            if asset.series.is_some() || asset.based_on.as_ref().is_some_and(|b| b.file.is_none()) {
                self.bring_base(&mut asset, &inside, &folder, set.items.len());
            }
            set.items.push(asset);
        }
        if !t.meta.depends_on.iter().any(|d| d == id) {
            t.meta.depends_on.push(id.to_string());
        }
        t.set_section(sections::IMAGES, set.render());
        t.meta.assets = Some(set);
        let art = t.id().to_string();
        self.save(t, (!is_new).then_some(Status::Todo), "dibber", None)?;
        std::fs::remove_file(&desk.file)?;
        self.emit(Event::Info(format!("{id} asked for images. {art} makes them once {id} is merged.")));
        Ok(())
    }

    /// Stand-ins for the images this ticket's code uses before they are made.
    /// The same image gives the same bytes, so two branches never conflict.
    pub(super) fn place_placeholders(&self, id: &str, worktree: &Path) -> Result<()> {
        let sets = self.board.all().filter(|t| t.meta.kind == Kind::Asset && t.meta.status != Status::Dismissed);
        for t in sets.filter(|t| t.meta.depends_on.iter().any(|d| d == id)) {
            for a in t.meta.assets.iter().flat_map(|s| &s.items) {
                write_placeholder(a, worktree)?;
            }
        }
        Ok(())
    }

    /// Put decided images on the ticket's branch, where they get merged like
    /// any other work.
    pub(super) fn place_images(&self, id: &str, set: &AssetSet) -> Result<()> {
        let t = self.board.get(id).context("ticket vanished")?;
        let worktree = self.worktree_path(id);
        let branch = t.meta.branch.clone().context("ticket has no branch")?;
        git::ensure_worktree(&self.cfg.repo, &worktree, &branch, &self.base_ref())?;
        let folder = self.asset_folder(id);
        for a in &set.items {
            match (&a.state, &a.best) {
                (State::Accepted, Some(best)) => {
                    let to = worktree.join(&a.path);
                    let png = std::fs::read(folder.join(format!("{best}.png")))
                        .with_context(|| format!("the finished image for {} is gone", a.path))?;
                    if let Some(dir) = to.parent() {
                        std::fs::create_dir_all(dir)?;
                    }
                    std::fs::write(&to, picture::encode(&png, &to)?)?;
                }
                _ => write_placeholder(a, &worktree)?,
            }
        }
        self.write_guide(set, &folder, &worktree)?;
        git::commit_work(&worktree, &format!("{id}: {}\n\nAssisted-by: Dibber", t.meta.title))?;
        Ok(())
    }

    /// The look you picked goes in the repo with its first images, for every
    /// image and agent that comes later. A guide that is there is yours.
    /// Only sets it doesn't know yet are added.
    fn write_guide(&self, set: &AssetSet, folder: &Path, worktree: &Path) -> Result<()> {
        let dir = crate::skills::project_dir(worktree).join(styles::GUIDE);
        let file = dir.join(crate::skills::SKILL_FILE);
        let series = set.series();
        if file.exists() {
            let text = std::fs::read_to_string(&file)?;
            let more = styles::add_series(&text, &series);
            if more != text {
                std::fs::write(&file, more).with_context(|| format!("writing {}", file.display()))?;
            }
            return Ok(());
        }
        let Some((samples, picked)) = set.samples.as_ref().and_then(|s| Some((s, s.options.get(s.picked?)?))) else {
            return Ok(());
        };
        let shown = set.items.iter().filter(|a| samples.shows.contains(&a.path) && a.state == State::Accepted);
        let pngs: Vec<Vec<u8>> =
            shown.filter_map(|a| std::fs::read(folder.join(format!("{}.png", a.best.as_ref()?))).ok()).collect();
        std::fs::create_dir_all(&dir)?;
        std::fs::write(&file, styles::guide(&picked.name, &picked.style, &picture::palette(&pngs), &series))
            .with_context(|| format!("writing {}", file.display()))
    }

    /// Dibber closed in the middle of a pass: the image model may still be in
    /// memory with the chat model out. Put that right before any agent runs.
    pub(super) fn clean_up_pass(&mut self) {
        let interrupted = |t: &Ticket| t.meta.kind == Kind::Asset && t.meta.status == Status::InProgress;
        let Some(source) = self.cfg.assets.clone().filter(|a| a.batch) else { return };
        if !self.board.all().any(interrupted) {
            return;
        }
        let tx = self.tx.clone();
        self.pass_thread = std::thread::Builder::new()
            .name("dibber-images".into())
            .spawn(move || {
                let tidy = (source.connect)().and_then(|s| Swap::begin(&s, &|| false, &mut |_| {}));
                if let Err(e) = tidy {
                    let _ = tx.send(Input::Notice(format!("clearing up after an interrupted batch of images: {e:#}")));
                }
            })
            .ok();
    }

    /// Dibber is closing: give the pass a moment to bring the chat model back.
    pub(super) fn wait_for_pass(&mut self) {
        let Some(thread) = self.pass_thread.take() else { return };
        let end = Instant::now() + Duration::from_secs(45);
        while !thread.is_finished() && Instant::now() < end {
            std::thread::sleep(Duration::from_millis(100));
        }
    }

    /// Another program uses the chat model: leave it alone for a while.
    pub(super) fn images_later(&mut self, why: String) {
        self.images_hold = Some(Instant::now() + CHAT_CAME_BACK);
        self.emit(Event::Info(why));
    }
}

/// Does this ticket have looks to draw for you?
pub(super) fn choosing(t: &Ticket) -> bool {
    t.meta.kind == Kind::Asset && t.meta.assets.as_ref().is_some_and(|s| s.choosing().is_some())
}

fn write_placeholder(a: &Asset, worktree: &Path) -> Result<()> {
    let to = worktree.join(&a.path);
    if to.exists() {
        return Ok(());
    }
    if let Some(dir) = to.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let png = picture::placeholder(&a.path, a.width, a.height, a.transparent)?;
    std::fs::write(&to, picture::encode(&png, &to)?).with_context(|| format!("writing {}", to.display()))
}

/// The card for images that can't be made right now.
fn trouble(why: &str) -> Outcome {
    Outcome::Escalate(Escalation::system(
        format!("The images couldn't be made. {why}"),
        "Try again, or carry on without them?",
        vec![
            Choice::new(TRY_AGAIN, "Finished images are kept, and the rest are made", None),
            Choice::new(USE_PLACEHOLDERS, "The project keeps grey stand-ins of the right size", Some(Status::Review)),
        ],
    ))
}
