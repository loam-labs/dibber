//! Asset tickets end to end: planned with the spec, made in one pass, looked
//! at, corrected, and merged before or after the code that uses them.

use super::*;
use crate::assets::ledger::{AssetSet, State, TRY_AGAIN, USE_BEST, USE_PLACEHOLDERS};
use crate::assets::maker::MakeError;
use crate::assets::pass::tests::{Painter, setup};
use crate::assets::picture;
use crate::assets::styles::OTHER_LOOKS;

/// A scripted chat model that can (or can't) see.
struct Eyes(Arc<S>);
impl Provider for Eyes {
    fn chat(&self, m: &[Msg], t: &[ToolSpec], f: &mut dyn FnMut(Delta)) -> Result<ChatResponse> {
        self.0.chat(m, t, f)
    }
    fn model_name(&self) -> String {
        "eyes".into()
    }
    fn vision(&self) -> bool {
        self.0.vision
    }
}

fn world(name: &str, script: Vec<ChatResponse>, maker: Arc<Painter>, before: impl FnOnce(&Path)) -> (World, Arc<S>) {
    let mut model = S::new(script);
    model.vision = true;
    seeing(name, model, maker, before)
}

fn seeing(name: &str, model: S, maker: Arc<Painter>, before: impl FnOnce(&Path)) -> (World, Arc<S>) {
    let repo = temp_repo(name);
    init_project(&repo).unwrap();
    before(&repo);
    git::commit_path(&repo, DIBBER_DIR, "init dibber").unwrap();
    let model = Arc::new(model);
    let chat = model.clone();
    let cfg = OrchestratorConfig {
        repo: repo.clone(),
        project: ProjectConfig { autonomy: Default::default(), max_parallel: 1, ..ProjectConfig::load(&repo).unwrap() },
        worktrees_dir: std::env::temp_dir().join(format!("dibber-wt-{name}-{}", std::process::id())),
        providers: Arc::new(move |_| Ok(Box::new(Eyes(chat.clone())) as Box<dyn Provider>)),
        code_host: Arc::new(GhCli),
        reloadable: false,
        secret_vars: Default::default(),
        onboard: false,
        assets: Some(AssetSource {
            model: "klein".into(),
            batch: true,
            connect: Arc::new(move || Ok(setup(maker.clone()))),
            retry_secs: &[0],
        }),
    };
    let (handle, events, _) = spawn(cfg).unwrap();
    let w = World {
        repo,
        handle,
        events,
        board: HashMap::new(),
        log: Arc::default(),
        ceremonies: vec![],
        runnable: false,
        merges_wait: None,
    };
    (w, model)
}

fn image(path: &str, needed: &str, used_by: usize) -> serde_json::Value {
    json!({ "path": path, "width": 32, "height": 32, "transparent": true, "needed": needed,
            "used_by": [used_by], "prompt": format!("The {path}") })
}

fn looks(names: [&str; 2]) -> ChatResponse {
    let looks = names.map(|n| json!({ "name": n, "style": format!("{n} lines") }));
    S::call("offer_looks", json!({ "main_image": "art/crow.png", "looks": looks }))
}

fn belongs() -> ChatResponse {
    S::call("compare_images", json!({ "shared": "discs", "odd": [] }))
}

fn verdict(best: usize, v: &str, defect: &str) -> ChatResponse {
    S::call(
        "judge_image",
        json!({ "saw": "a disc", "best": best, "verdict": v, "defect": defect, "instruction": defect }),
    )
}

/// A lone asset ticket, T-001, with these images.
fn asset_ticket(repo: &Path, paths: &[&str], status: Status) {
    let mut b = Board::load(repo).unwrap();
    let mut t = b.create(Kind::Asset, "Make images", status).unwrap();
    let items: Vec<serde_json::Value> = paths
        .iter()
        .map(|p| json!({ "path": p, "width": 32, "height": 32, "transparent": true, "prompt": "A disc" }))
        .collect();
    t.meta.assets = Some(serde_json::from_value(json!({ "style": "Flat", "items": items })).unwrap());
    if status == Status::InProgress {
        t.meta.claimed_from = Some(Status::Todo);
    }
    b.save(t).unwrap();
}

fn set(t: &Ticket) -> &AssetSet {
    t.meta.assets.as_ref().unwrap()
}

fn made(p: &Painter, what: &str) -> usize {
    p.asked.lock().unwrap().iter().filter(|a| a.starts_with(what)).count()
}

#[test]
fn images_are_planned_made_in_a_pass_and_used() {
    let ticket = |title: &str| {
        json!({ "title": title, "user_story": "As a player...", "goal": "it shows",
                "bdd": "GIVEN the game WHEN it opens THEN it shows", "size": "S" })
    };
    let spec = json!({
        "user_story": "As a player, I want crows",
        "scenarios": "",
        "tickets": [ticket("Crows fly"), ticket("Title screen")]
    });
    let code = |file: &str| {
        [
            S::call("write_file", json!({ "path": file, "content": "code\n" })),
            S::call("submit_for_review", json!({ "work_log": "done" })),
            S::call("approve", json!({ "notes": "ok", "summary": "ok" })),
        ]
    };
    let mut script = vec![
        S::call("propose_spec", spec),
        S::call(
            "plan_images",
            json!({ "style": "Flat",
                    "images": [image("art/crow.png", "before_code", 0), image("art/title.png", "placeholder_ok", 1)] }),
        ),
        looks(["Ink", "Paper"]),
    ];
    script.extend(code("a.txt")); // the title screen, while you look at the card
    script.push(looks(["Wool", "Clay"])); // you didn't like the first ones
    script.extend(code("b.txt"));
    script.push(verdict(2, "accept", "")); // the title, after its code merged
    script.push(belongs());
    let p = Painter::good();
    // A formatter that leaves a mark on what it formats.
    let format = r#"echo formatted>> ".agents/skills/art-style/SKILL.md""#;
    let (mut w, model) = world("art-flow", script, p.clone(), |r| {
        let file = r.join(".dibber/project.toml");
        let old = std::fs::read_to_string(&file).unwrap();
        let mut toml: toml_edit::DocumentMut = old.parse().unwrap();
        toml["format"] = toml_edit::value(toml_edit::Array::from_iter([format]));
        std::fs::write(&file, toml.to_string()).unwrap();
    });

    w.handle.send(Command::NewRequest { title: "Crows".into(), text: "A game with crows".into() });
    let r = w.wait("R-001", Status::SpecReview);
    assert!(r.section(sections::IMAGES).unwrap().contains("`art/crow.png` 32x32, transparent"));
    let refiner = format!("{:?}", model.seen.lock().unwrap()[0]);
    assert!(refiner.contains("write no ticket for making"), "the refiner knows who draws");
    w.human("R-001", HumanAction::ApproveSpec { note: String::new() });

    // First you see the crow in a few looks, and nothing else is made.
    let card = w.wait("T-003", Status::NeedsHuman).meta.escalation.unwrap();
    let labels: Vec<&str> = card.options.iter().map(|o| o.label.as_str()).collect();
    assert_eq!(labels, ["Ink", "Paper", OTHER_LOOKS]);
    assert_eq!(made(&p, "make"), 2, "one crow per look");
    w.wait("T-002", Status::MergeReview); // code that needs no crow goes on
    w.human("T-003", HumanAction::ResolveEscalation { choice: Some(2), note: "Softer".into() });
    let t = w.wait_until("T-003", "other looks", |t| {
        t.meta.escalation.as_ref().is_some_and(|e| e.options[0].label == "Wool")
    });
    assert!(set(&t).choosing().is_some());
    assert!(format!("{:?}", model.seen.lock().unwrap()[6]).contains("What they said: Softer"));
    w.human("T-003", HumanAction::ResolveEscalation { choice: Some(1), note: String::new() });

    // Code that needs the crow waits for it; the title art waits for its code.
    let crow = w.wait("T-003", Status::MergeReview);
    assert_eq!(set(&crow).style, "Clay lines");
    assert_eq!(crow.meta.kind, Kind::Asset);
    assert_eq!(w.board["T-001"].meta.depends_on, ["T-003"]);
    assert_eq!(w.board["T-004"].meta.depends_on, ["T-002", "T-003"]);
    assert!(w.board["T-001"].section(sections::CONTEXT).unwrap().contains("in the project already"));
    w.human("T-003", HumanAction::ApproveMerge);
    w.wait("T-003", Status::Done);
    assert!(w.repo.join("art/crow.png").exists());
    let guide = std::fs::read_to_string(w.repo.join(".agents/skills/art-style/SKILL.md")).unwrap();
    assert!(guide.contains("## Style\n\nClay lines") && guide.contains("## Palette"), "{guide}");
    assert!(guide.trim_end().ends_with("formatted"), "the project's formatter ran on what Dibber wrote: {guide}");

    let placeholder = picture::placeholder("art/title.png", 32, 32, true).unwrap();
    for id in ["T-002", "T-001"] {
        let t = w.wait(id, Status::MergeReview);
        w.human(t.id(), HumanAction::ApproveMerge);
        w.wait(id, Status::Done);
    }
    assert_eq!(std::fs::read(w.repo.join("art/title.png")).unwrap(), placeholder, "the code had something to load");
    w.wait("T-004", Status::MergeReview);
    w.human("T-004", HumanAction::ApproveMerge);
    w.wait("R-001", Status::Done);
    assert_ne!(std::fs::read(w.repo.join("art/title.png")).unwrap(), placeholder, "the real art is in");
    assert_eq!((made(&p, "make"), made(&p, "unload")), (6, 3), "two rounds of looks, then the title");
    assert_eq!(made(&p, "make: The art/title.png. Clay lines."), 2, "in the look you picked");
    w.handle.send(Command::Shutdown);
}

#[test]
fn a_flaw_is_edited_away_and_a_bad_fix_never_wins() {
    let script = vec![
        verdict(2, "fix", "Remove the text"),
        verdict(1, "accept", ""),
        verdict(3, "fix", "Add a beak"), // both edits are worse than the best one from before
        verdict(3, "accept", ""),        // out of rounds, so there is nothing to compare
    ];
    let p = Painter::good();
    let (mut w, model) = world("art-fix", script, p.clone(), |r| asset_ticket(r, &["a.png", "b.png"], Status::Todo));
    let t = w.wait("T-001", Status::MergeReview);
    let [a, b] = &set(&t).items[..] else { panic!() };
    assert_eq!((a.best.as_deref(), a.round), (Some("0-r1-1"), 3), "the first drawing won twice");
    assert_eq!((b.best.as_deref(), b.round), (Some("1-r1-0"), 1), "accepted images aren't made again");
    assert_eq!((made(&p, "make"), made(&p, "edit"), made(&p, "unload")), (6, 2, 3), "no second edit");
    let seen = format!("{:?}", model.seen.lock().unwrap()[2]);
    assert!(seen.contains("defect: Remove the text") && seen.contains("Number 3 is the best one"), "{seen:.900}");
    let log = t.section(sections::IMAGES).unwrap();
    assert!(log.contains("Look 1: sent back for an edit. Remove the text"), "{log}");
    w.handle.send(Command::Shutdown);
}

#[test]
fn out_of_rounds_is_your_call() {
    let bad = || verdict(1, "redo", "It's a square");
    let (mut w, _) = world("art-stuck", vec![bad(), bad(), bad(), bad()], Painter::good(), |r| {
        asset_ticket(r, &["a.png"], Status::Todo)
    });
    let t = w.wait("T-001", Status::NeedsHuman);
    let card = t.meta.escalation.clone().unwrap();
    assert!(card.summary.contains("`a.png` still isn't right after 3 rounds"), "{}", card.summary);
    let pick = |label: &str| card.options.iter().position(|o| o.label == label);
    let again = HumanAction::ResolveEscalation { choice: pick(TRY_AGAIN), note: "A round disc".into() };
    w.human("T-001", again);
    // Your words start a new count, and the next look sends it back once more.
    let t = w.wait_until("T-001", "a look at the new try", |t| set(t).items[0].looks.len() == 4);
    assert_eq!(set(&t).items[0].round, 1);
    // The script is out of replies now, so the run fails: answer that card with the best one so far.
    let t = w.wait("T-001", Status::NeedsHuman);
    assert_eq!(set(&t).items[0].state, State::Made);
    w.handle.send(Command::Shutdown);
}

#[test]
fn the_best_version_can_be_used_as_it_is() {
    let bad = || verdict(2, "redo", "Not quite");
    let (mut w, _) =
        world("art-best", vec![bad(), bad(), bad()], Painter::good(), |r| asset_ticket(r, &["a.png"], Status::Todo));
    let t = w.wait("T-001", Status::NeedsHuman);
    assert_eq!(t.meta.escalation.as_ref().unwrap().options[0].label, USE_BEST);
    w.human("T-001", HumanAction::ResolveEscalation { choice: Some(0), note: String::new() });
    let t = w.wait("T-001", Status::MergeReview);
    assert_eq!(set(&t).items[0].state, State::Accepted);
    w.human("T-001", HumanAction::ApproveMerge);
    w.wait("T-001", Status::Done);
    assert_ne!(std::fs::read(w.repo.join("a.png")).unwrap(), picture::placeholder("a.png", 32, 32, true).unwrap());
    w.handle.send(Command::Shutdown);
}

#[test]
fn a_server_that_is_down_is_a_card_and_placeholders_carry_on() {
    let down = Painter::new(|_, _| Err(MakeError::Down("The image server didn't answer".into())));
    let (mut w, _) = world("art-down", vec![], down.clone(), |r| asset_ticket(r, &["a.png"], Status::Todo));
    let t = w.wait("T-001", Status::NeedsHuman);
    let card = t.meta.escalation.clone().unwrap();
    assert!(card.summary.contains("didn't answer"), "{}", card.summary);
    assert_eq!(made(&down, "make"), 2, "tried again once");
    let choice = card.options.iter().position(|o| o.label == USE_PLACEHOLDERS);
    w.human("T-001", HumanAction::ResolveEscalation { choice, note: String::new() });
    w.wait("T-001", Status::MergeReview);
    w.human("T-001", HumanAction::ApproveMerge);
    w.wait("T-001", Status::Done);
    assert_eq!(std::fs::read(w.repo.join("a.png")).unwrap(), picture::placeholder("a.png", 32, 32, true).unwrap());
    w.handle.send(Command::Shutdown);
}

#[test]
fn a_pass_cut_off_by_a_crash_is_finished_after_the_restart() {
    let p = Painter::good();
    let (mut w, _) =
        world("art-crash", vec![verdict(1, "accept", ""), verdict(1, "accept", ""), belongs()], p.clone(), |r| {
            // What a crash leaves: the ticket claimed, and one image done.
            asset_ticket(r, &["a.png", "b.png"], Status::InProgress);
            let dir = r.join(DIBBER_DIR).join("assets/T-001");
            std::fs::create_dir_all(&dir).unwrap();
            for n in 0..2 {
                std::fs::write(
                    dir.join(format!("0-r1-{n}.png")),
                    picture::placeholder("a.png", 32, 32, false).unwrap(),
                )
                .unwrap();
            }
        });
    let t = w.wait("T-001", Status::MergeReview);
    assert!(set(&t).settled());
    assert_eq!(made(&p, "make"), 2, "only the image that was missing");
    assert!(made(&p, "unload") >= 1);
    w.handle.send(Command::Shutdown);
}

#[test]
fn without_vision_the_images_wait_for_you_whatever_the_dial_says() {
    let p = Painter::good();
    let (mut w, _) = seeing("art-blind", S::new(vec![]), p.clone(), |r| asset_ticket(r, &["a.png"], Status::Todo));
    let t = w.wait("T-001", Status::MergeReview);
    assert!(set(&t).unseen);
    let why = "a.png is too dark".to_string();
    w.human("T-001", HumanAction::RequestChanges { comment: why });
    let t = w.wait_until("T-001", "second look", |t| {
        t.meta.status == Status::MergeReview && set(t).items[0].looks.len() == 2
    });
    assert_eq!(set(&t).items[0].best.as_deref(), Some("0-r2-0"), "drawn again, not found again");
    w.handle.send(Command::Shutdown);
}

#[test]
fn a_batch_waits_for_code_unless_code_waits_for_it() {
    // One image nobody waits for, and one task that can go on: code first.
    let script = vec![
        S::call("write_file", json!({ "path": "a.txt", "content": "code\n" })),
        S::call("submit_for_review", json!({ "work_log": "done" })),
        S::call("approve", json!({ "notes": "ok", "summary": "ok" })),
        verdict(1, "accept", ""),
    ];
    let (mut w, _) = world("art-order", script, Painter::good(), |r| {
        asset_ticket(r, &["a.png"], Status::Todo);
        Board::load(r).unwrap().create(Kind::Task, "Code", Status::Todo).unwrap();
    });
    w.wait("T-001", Status::MergeReview);
    let log = w.log.lock().unwrap().clone();
    let at = |what: &str| log.iter().position(|l| l == what).unwrap_or_else(|| panic!("{what}: {log:?}"));
    assert!(at("T-002 merge_review") < at("T-001 in_progress"), "{log:?}");
    w.handle.send(Command::Shutdown);
}

#[test]
fn images_asked_for_late_follow_the_ticket_and_flaws_go_back() {
    let gem = json!({ "path": "gem.png", "width": 32, "height": 32, "transparent": true, "prompt": "A gem" });
    let script = vec![
        verdict(1, "accept", ""), // T-001, the crow
        S::call("write_file", json!({ "path": "a.txt", "content": "code\n" })),
        S::call("request_asset", gem),
        S::call("submit_for_review", json!({ "work_log": "done" })),
        S::call(
            "send_back_asset",
            json!({ "path": "crow.png", "problem": "Lost on the dark sky", "change": "Make it lighter" }),
        ),
        S::call("approve", json!({ "notes": "ok", "summary": "ok" })),
        verdict(1, "accept", ""), // the gem
        belongs(),                // beside the crow, which stands until its correction is merged
        verdict(3, "accept", ""), // the crow: the first one was better after all
    ];
    let p = Painter::good();
    let (mut w, model) = world("art-late", script, p.clone(), |r| {
        asset_ticket(r, &["crow.png"], Status::Todo);
        let mut b = Board::load(r).unwrap();
        let mut t = b.create(Kind::Task, "Code", Status::Todo).unwrap();
        t.meta.depends_on = vec!["T-001".into()];
        b.save(t).unwrap();
    });
    for id in ["T-001", "T-002"] {
        w.wait(id, Status::MergeReview);
        w.human(id, HumanAction::ApproveMerge);
        w.wait(id, Status::Done);
    }
    assert!(w.repo.join("gem.png").exists(), "the placeholder came with the code");
    // No request ties these together, so each hand-in is a ticket of its own.
    // Both are looked at before you approve one: a gem that merged first would
    // rightly be compared with the crow, a look this script has no answer for.
    for id in ["T-003", "T-004"] {
        let t = w.wait(id, Status::MergeReview);
        assert_eq!(t.meta.depends_on, ["T-002"]);
    }
    for id in ["T-003", "T-004"] {
        w.human(id, HumanAction::ApproveMerge);
        w.wait(id, Status::Done);
    }
    assert_eq!(set(&w.board["T-004"]).style, "Flat", "the look it was made in");
    let crow = &set(&w.board["T-004"]).items[0];
    assert_eq!((crow.best.as_deref(), crow.round), (Some("0-sent"), 2), "counts toward the same limit");
    let folder = w.repo.join(DIBBER_DIR).join("assets/T-004");
    let shown = |l: &crate::assets::ledger::Look| folder.join(format!("{}.png", l.image.as_ref().unwrap())).exists();
    assert!(crow.looks.len() == 3 && crow.looks.iter().all(shown), "with the pictures: {:?}", crow.looks);
    assert_eq!(made(&p, "edit: Make it lighter"), 2);
    let seen = format!("{:?}", model.seen.lock().unwrap().last().unwrap());
    assert!(seen.contains("Lost on the dark sky"), "{seen:.900}");
    assert!(!w.repo.join(DIBBER_DIR).join("assets/T-002/asked.json").exists());
    let told =
        model.seen.lock().unwrap().iter().filter(|m| format!("{m:?}").contains("`gem.png`: T-003 makes")).count();
    assert!(told > 0, "the reviewer knows the gem is still to come");

    let tickets: Vec<Ticket> = w.board.values().cloned().collect();
    let report = crate::retro::report(&w.repo, &tickets, None, Utc::now());
    assert!(report.contains("## Images") && report.contains("made 3 images"), "{report}");
    assert!(report.contains("`crow.png` was looked at 3 times: Lost on the dark sky"), "{report}");
    w.handle.send(Command::Shutdown);
}

#[test]
fn a_correction_that_was_turned_down_is_not_asked_for_again() {
    let back = || {
        S::call(
            "send_back_asset",
            json!({ "path": "crow.png", "problem": "It looks dried out", "change": "Make it green" }),
        )
    };
    let script = vec![
        S::call("submit_for_review", json!({ "work_log": "nothing to change" })),
        back(),
        S::call("approve", json!({ "notes": "ok", "summary": "ok" })),
        // T-003, after the correction was dismissed
        S::call("submit_for_review", json!({ "work_log": "nothing to change" })),
        back(),
        S::call("approve", json!({ "notes": "ok", "summary": "ok" })),
    ];
    let (mut w, model) = world("art-turned-down", script, Painter::good(), |r| {
        asset_ticket(r, &["crow.png", "sky.png"], Status::Done);
        let mut b = Board::load(r).unwrap();
        let mut art = b.get("T-001").unwrap().clone();
        art.meta.parent = Some("R-001".into());
        for a in &mut art.meta.assets.as_mut().unwrap().items {
            (a.state, a.best) = (State::Accepted, Some("0-r1-0".into()));
        }
        b.save(art).unwrap();
        for after in ["T-001", "T-002"] {
            let mut t = b.create(Kind::Task, "Code", Status::Todo).unwrap();
            t.meta.parent = Some("R-001".into());
            t.meta.depends_on = vec![after.into()];
            b.save(t).unwrap();
        }
        let folder = r.join(DIBBER_DIR).join("assets/T-001");
        std::fs::create_dir_all(&folder).unwrap();
        for ext in ["png", "raw"] {
            std::fs::write(folder.join(format!("0-r1-0.{ext}")), picture::placeholder("a.png", 8, 8, true).unwrap())
                .unwrap();
        }
    });
    w.wait("T-002", Status::MergeReview);
    let correction = w.wait("T-004", Status::Todo);
    assert_eq!(set(&correction).items[0].path, "crow.png");
    w.human("T-004", HumanAction::Dismiss { reason: "I like it".into() });
    w.wait("T-004", Status::Dismissed);
    w.human("T-002", HumanAction::ApproveMerge);
    w.wait("T-003", Status::MergeReview);
    assert!(!w.board.contains_key("T-005"), "no second ticket for the same complaint");
    let seen = format!("{:?}", model.seen.lock().unwrap());
    assert!(seen.contains("turned down T-004"), "the reviewer is told why");
    assert!(!seen.contains("Images still to come"), "a finished image is never called a placeholder");
    w.handle.send(Command::Shutdown);
}

#[test]
fn the_reviewer_gets_a_first_look_at_the_screenshots() {
    let late =
        json!({ "defects": [{ "where": "The card", "sees": "Last watered 7 days late", "should": "7 days ago" }] });
    let script = vec![S::call("list_defects", late), S::call("approve", json!({ "notes": "ok", "summary": "ok" }))];
    let (mut w, model) = world("first-look", script, Painter::good(), |r| {
        let mut b = Board::load(r).unwrap();
        let mut t = b.create(Kind::Task, "The plant card", Status::Review).unwrap();
        let shot =
            crate::shots::Shot { name: "card".into(), after: Some(".dibber/card.png".into()), ..Default::default() };
        std::fs::write(r.join(".dibber/card.png"), picture::placeholder("a.png", 8, 8, true).unwrap()).unwrap();
        t.set_section(sections::SCREENSHOTS, crate::shots::section_markdown(0, &[shot]));
        b.save(t).unwrap();
    });
    w.wait("T-001", Status::MergeReview);
    let seen = model.seen.lock().unwrap();
    let (look, review) = (format!("{:?}", seen[0]), format!("{:?}", seen[1]));
    assert!(look.contains("The plant card") && look.contains("card (after)"), "{look:.600}");
    assert!(review.contains("First look at the screenshots") && review.contains("Last watered 7 days late"));
    drop(seen);
    w.handle.send(Command::Shutdown);
}

#[test]
fn new_images_pass_the_checks_before_they_merge() {
    for (name, check, end) in
        [("art-green", "test -f crow.png", Status::Done), ("art-red", "test ! -f crow.png", Status::NeedsHuman)]
    {
        let (mut w, _) = world(name, vec![verdict(1, "accept", "")], Painter::good(), |r| {
            let file = r.join(".dibber/project.toml");
            let mut toml: toml_edit::DocumentMut = std::fs::read_to_string(&file).unwrap().parse().unwrap();
            toml["checks"] = toml_edit::value(toml_edit::Array::from_iter([check]));
            std::fs::write(&file, toml.to_string()).unwrap();
            asset_ticket(r, &["crow.png"], Status::Todo);
        });
        w.wait("T-001", Status::MergeReview);
        w.human("T-001", HumanAction::ApproveMerge);
        let t = w.wait("T-001", end);
        assert_eq!(w.repo.join("crow.png").exists(), end == Status::Done, "{name}");
        if end == Status::NeedsHuman {
            let card = t.meta.escalation.unwrap().summary;
            assert!(card.contains("checks fail on the branch with these images") && card.contains(check), "{card}");
        }
        w.handle.send(Command::Shutdown);
    }
}
