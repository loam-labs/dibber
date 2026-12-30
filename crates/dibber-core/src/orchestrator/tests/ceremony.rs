//! Ceremonies: retro, docs gardener, skillsmith, dreamer, custom ones.

use super::*;

#[test]
fn retro_gets_the_numbers_and_saves_its_notes() {
    let ideas = json!({"proposals": [proposal("Note the empty-input pitfall in context.md")],
        "notes": "**What went well** Nothing bounced twice."});
    let mut w = World::new("retro", vec![S::call("propose_tickets", ideas)]);
    let c = w.wait_ceremony("retro", |c| c.last.is_none());
    assert!(!c.def.enabled && c.builtin, "built in, off until you turn it on");
    assert!(retro::last_retro(&w.repo).is_none());
    w.handle.send(Command::RunCeremony { name: "retro".into() });
    let c = w.wait_ceremony("retro", |c| c.last.is_some());
    assert!(c.last.unwrap().result.starts_with("Proposed T-001."));
    assert_eq!(w.board["T-001"].meta.status, Status::Backlog);

    // The run was given the numbers, and the retro was kept with them.
    let transcripts = w.repo.join(".dibber/runs/ceremonies");
    let run = transcripts.read_dir().unwrap().next().unwrap().unwrap().path();
    assert!(std::fs::read_to_string(run).unwrap().contains("# Retro data"));
    let retros: Vec<PathBuf> = w.repo.join(".dibber/retros").read_dir().unwrap().map(|f| f.unwrap().path()).collect();
    assert_eq!(retros.len(), 1, "{retros:?}");
    let text = std::fs::read_to_string(&retros[0]).unwrap();
    assert!(text.contains("Nothing bounced twice") && text.contains("- T-001: Note the empty-input"), "{text}");
    assert!(text.contains("first retro") && text.contains("### Harness components"), "{text}");
    assert!(retro::last_retro(&w.repo).is_some(), "the next retro starts from here");
    w.handle.send(Command::Shutdown);
}

#[test]
fn your_decisions_reach_the_docs_gardener_and_its_ideas_are_chores() {
    let esc = json!({"summary": "Two formats", "decision": "Keep the old file format?",
        "options": [{"label": "Keep it"}, {"label": "Migrate"}]});
    let mut adr = proposal("ADR: migrate to the new file format");
    adr["bdd"] = json!("GIVEN docs/adr WHEN I read 0001 THEN it says why we migrated");
    let mut w = World::new(
        "gardener",
        vec![S::call("escalate", esc), S::call("propose_tickets", json!({"proposals": [adr], "notes": "one ADR"}))],
    );
    let mut b = Board::load(&w.repo).unwrap();
    b.save(Ticket::new("T-001", "Save drafts", Kind::Task, Status::Todo)).unwrap();
    w.handle.send(Command::Reload);
    w.wait("T-001", Status::NeedsHuman);
    w.handle.send(Command::SetPaused(true)); // keep the coder off T-001 once it's back in To do
    w.human("T-001", HumanAction::ResolveEscalation { choice: Some(1), note: "users asked".into() });
    w.wait_until("T-001", "resolved", |t| t.meta.status != Status::NeedsHuman);
    let decided = decisions::load(&w.repo, None);
    assert_eq!(decided.len(), 1);
    assert_eq!(decided[0].answer, "Migrate. users asked");

    let c = w.wait_ceremony("docs_gardener", |c| c.last.is_none());
    assert!(!c.def.enabled && c.builtin, "built in, off until you turn it on");
    w.handle.send(Command::RunCeremony { name: "docs_gardener".into() });
    let c = w.wait_ceremony("docs_gardener", |c| c.last.is_some());
    assert!(c.last.unwrap().result.starts_with("Proposed T-002."));
    let run = w.repo.join(".dibber/runs/ceremonies").read_dir().unwrap().next().unwrap().unwrap().path();
    let text = std::fs::read_to_string(run).unwrap();
    assert!(text.contains("# Docs data") && text.contains("Decided: Migrate. users asked"), "{text}");
    assert!(text.contains("start `docs/adr/` (MADR format) at 0001"), "{text}");

    assert_eq!((w.board["T-002"].meta.kind, w.board["T-002"].meta.status), (Kind::Chore, Status::Backlog));
    w.human("T-002", HumanAction::Promote);
    let t = w.wait("T-002", Status::Todo);
    assert_eq!(t.meta.kind, Kind::Chore, "built and reviewed, then merged without merge review");
    w.handle.send(Command::Shutdown);
}

#[test]
fn skillsmith_proposals_wait_for_you_then_change_the_projects_skills() {
    let add = json!({"action":"add","name":"seed-db","summary":"Before running tests that touch the db, load this",
        "roles":["coder"],"body":"1. Run `npm run seed` first.","watch":"relation \"users\" does not exist",
        "why":"3 coder runs failed their first test run on an empty db","overlap":"context.md doesn't mention seeding",
        "evidence":["T-001/20261201-100000-coder","T-002/20261201-110000-coder","T-003/20261201-120000-coder"]});
    let retire =
        json!({"action":"retire","name":"check-page","why":"no UI in this project: offered 40 times, never loaded"});
    let reply = json!({"skills": [add, retire], "notes": "One flag, one repeated failure."});
    let mut w = World::new("skillsmith", vec![S::call("propose_skills", reply)]);
    for (i, h) in [(1, 10), (2, 11), (3, 12)] {
        let dir = w.repo.join(format!(".dibber/runs/T-00{i}"));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join(format!("20261201-{h}0000-coder.jsonl")), "").unwrap();
    }
    let c = w.wait_ceremony("skillsmith", |c| c.last.is_none());
    assert!(!c.def.enabled && c.builtin, "built in, off until you turn it on");
    w.handle.send(Command::RunCeremony { name: "skillsmith".into() });
    let c = w.wait_ceremony("skillsmith", |c| c.last.is_some());
    assert!(c.last.unwrap().result.starts_with("Proposed T-001, T-002."), "two proposals");
    let transcripts = w.repo.join(".dibber/runs/ceremonies");
    let run = transcripts.read_dir().unwrap().next().unwrap().unwrap().path();
    assert!(std::fs::read_to_string(run).unwrap().contains("# Skill data"));

    // Nothing changes until you approve.
    let before = roles::build(Role::Coder, &w.repo, &ProjectConfig::load(&w.repo).unwrap()).unwrap();
    assert!(before.system_prompt.contains("- `check-page`:"));
    assert!(!w.repo.join(".agents/skills/seed-db").exists());
    assert!(w.repo.join(".dibber/skills/proposed/T-001.md").is_file(), "the draft you can edit");
    w.human("T-001", HumanAction::Promote);
    let t = w.wait("T-001", Status::Done);
    assert!(t.section(sections::SUMMARY).unwrap().contains("Added `.agents/skills/seed-db/SKILL.md`"));
    // Committed on the proposal's branch and merged into the base like code.
    let tracked = git::git(&w.repo, &["ls-files", ".agents/skills"]).unwrap();
    assert_eq!(tracked.trim(), ".agents/skills/seed-db/SKILL.md");
    let log = git::git(&w.repo, &["log", "--format=%s"]).unwrap();
    assert!(log.contains("T-001: Add skill seed-db"), "{log}");
    assert!(!w.repo.join(".dibber/skills/proposed/T-001.md").exists(), "the draft is used up");
    let s = crate::skills::all(&w.repo).remove("seed-db").unwrap();
    assert_eq!((s.status.as_str(), s.origin.as_str()), ("trial", "skillsmith"));
    w.human("T-002", HumanAction::Promote);
    let t = w.wait("T-002", Status::Done);
    assert!(t.section(sections::SUMMARY).unwrap().contains("Switched off `check-page`"));

    let project = ProjectConfig::load(&w.repo).unwrap();
    let coder = roles::build(Role::Coder, &w.repo, &project).unwrap();
    assert!(coder.system_prompt.contains("- `seed-db`: Before running tests"), "the next coder is offered it");
    assert!(!coder.system_prompt.contains("- `check-page`:"), "and not the retired one");
    w.handle.send(Command::Shutdown);
}

pub(super) fn proposal(title: &str) -> serde_json::Value {
    json!({"title": title, "user_story": "As a user...", "rationale": "Saves time",
           "evidence": ["src/main.rs:1: no error handling"], "size": "S",
           "value": 4, "risk": 2, "confidence": 0.7})
}

#[test]
fn run_now_puts_capped_proposals_in_the_backlog() {
    let ideas =
        json!({"proposals": [proposal("A"), proposal("B"), proposal("C"), proposal("D")], "notes": "looked around"});
    let mut w = World::new("dream", vec![S::call("propose_tickets", ideas)]);
    w.wait_ceremony("dreamer", |c| !c.def.enabled && c.last.is_none()); // off by default
    w.handle.send(Command::RunCeremony { name: "dreamer".into() }); // a test run works while off

    let c = w.wait_ceremony("dreamer", |c| c.last.is_some());
    let result = &c.last.unwrap().result;
    assert!(result.starts_with("Proposed T-001, T-002, T-003."), "max 3 per run: {result}");
    let t = &w.board["T-001"];
    assert_eq!((t.meta.kind, t.meta.status), (Kind::Proposal, Status::Backlog));
    assert_eq!(t.meta.priority.as_ref().unwrap().value, 4);
    assert!(t.section(sections::CONTEXT).unwrap().contains("src/main.rs:1"));
    assert!(t.section(sections::CONTEXT).unwrap().contains("dreamer ceremony"));
    assert!(!w.board.contains_key("T-004"));
    assert!(w.repo.join(".dibber/runs/ceremonies").read_dir().unwrap().count() == 1, "transcript kept");
    w.handle.send(Command::Shutdown);
}

#[test]
fn dreamer_takes_up_leads_and_marks_them_on_their_ticket() {
    let repo = temp_repo("leads");
    init_project(&repo).unwrap();
    let mut done = Board::load(&repo).unwrap().create(Kind::Task, "Gates", Status::Done).unwrap();
    let follow = |title: &str| workflow::FollowUp {
        kind: crate::ticket::LeadKind::Bug,
        title: title.into(),
        file: Some("game.js".into()),
        line: Some(9),
        note: "seen in review".into(),
        risk: false,
    };
    workflow::add_leads(&mut done, vec![follow("Best score resets"), follow("Not real"), follow("Later")], "reviewer");
    Board::load(&repo).unwrap().save(done).unwrap();
    git::commit_path(&repo, DIBBER_DIR, "init").unwrap();

    let mut idea = proposal("Keep best score");
    idea["leads"] = json!(["T-001/F1"]);
    let reply = json!({"proposals": [idea], "notes": "",
                       "skipped_leads": [{"lead": "T-001/F2", "reason": "already fixed"}]});
    let model = Arc::new(S::new(vec![S::call("propose_tickets", reply)]));
    let seen = model.clone();
    let cfg = OrchestratorConfig {
        repo: repo.clone(),
        project: ProjectConfig::load(&repo).unwrap(),
        worktrees_dir: std::env::temp_dir().join(format!("dibber-wt-leads-{}", std::process::id())),
        providers: Arc::new(move |_| Ok(Box::new(Shared(model.clone())) as Box<dyn Provider>)),
        code_host: Arc::new(GhCli),
        reloadable: false,
        secret_vars: Default::default(),
        onboard: false,
        assets: None,
    };
    let (handle, events, _) = spawn(cfg).unwrap();
    let mut w = World {
        repo,
        handle,
        events,
        board: HashMap::new(),
        log: Arc::default(),
        ceremonies: vec![],
        runnable: false,
        merges_wait: None,
    };
    w.handle.send(Command::RunCeremony { name: "dreamer".into() });
    w.wait_ceremony("dreamer", |c| c.last.is_some());

    // The dreamer was shown the open leads.
    let first = seen.seen.lock().unwrap()[0].clone();
    assert!(first.iter().any(
        |m| matches!(m, Msg::User(u) if u.contains("T-001/F1 Best score resets") && u.contains("Bug in `game.js:9`"))
    ));
    let src = w.wait_until("T-001", "leads resolved", |t| t.meta.follow_ups[0].status != LeadStatus::Open);
    let st: Vec<(LeadStatus, &str)> = src.meta.follow_ups.iter().map(|l| (l.status, l.resolution.as_str())).collect();
    assert_eq!(
        st,
        vec![(LeadStatus::Proposed, "T-002"), (LeadStatus::Skipped, "already fixed"), (LeadStatus::Open, "")]
    );
    assert!(src.section(sections::FOLLOW_UPS).unwrap().contains("Proposed as T-002."));
    assert!(w.board["T-002"].section(sections::CONTEXT).unwrap().contains("Follow-up T-001/F1"));
    w.handle.send(Command::Shutdown);
}

#[test]
fn idle_board_runs_enabled_ceremonies_by_itself() {
    let repo = temp_repo("idle");
    init_project(&repo).unwrap();
    let mut defs = ceremonies::load(&repo).unwrap();
    defs.get_mut("dreamer").unwrap().enabled = true;
    ceremonies::save(&repo, &defs).unwrap();
    git::commit_path(&repo, DIBBER_DIR, "init").unwrap();

    let model = Arc::new(S::new(vec![S::call("propose_tickets", json!({"proposals": [proposal("A")], "notes": ""}))]));
    let cfg = OrchestratorConfig {
        repo: repo.clone(),
        project: ProjectConfig::load(&repo).unwrap(),
        worktrees_dir: std::env::temp_dir().join(format!("dibber-wt-idle-{}", std::process::id())),
        providers: Arc::new(move |_| Ok(Box::new(Shared(model.clone())) as Box<dyn Provider>)),
        code_host: Arc::new(GhCli),
        reloadable: false,
        secret_vars: Default::default(),
        onboard: false,
        assets: None,
    };
    let (handle, events, _) = spawn(cfg).unwrap();
    let mut w = World {
        repo,
        handle,
        events,
        board: HashMap::new(),
        log: Arc::default(),
        ceremonies: vec![],
        runnable: false,
        merges_wait: None,
    };
    let t = w.wait("T-001", Status::Backlog);
    assert_eq!(t.meta.kind, Kind::Proposal);
    w.wait_ceremony("dreamer", |c| c.last.is_some());
    assert!(ceremonies::load_state(&w.repo).contains_key("dreamer"), "last run remembered");
    w.handle.send(Command::Shutdown);
}

#[test]
fn custom_ceremonies_are_created_run_and_removed() {
    let mut w = World::new(
        "custom",
        vec![S::call("propose_tickets", json!({"proposals": [proposal("Fix flaky login test")], "notes": ""}))],
    );
    let mut c = Ceremony::default();
    c.set_schedule(ceremonies::Trigger::Weekly, "fri 16:00").unwrap();
    w.handle.send(Command::SaveCeremony {
        name: "flaky-tests".into(),
        ceremony: c,
        instructions: "Find tests that fail intermittently.".into(),
    });
    let info = w.wait_ceremony("flaky-tests", |_| true);
    assert!(!info.builtin);
    assert_eq!(info.instructions.trim(), "Find tests that fail intermittently.");
    assert!(w.repo.join(".dibber/roles/flaky-tests.md").exists());
    assert!(std::fs::read_to_string(ceremonies::defs_path(&w.repo)).unwrap().contains("[flaky-tests]"));
    // Saving the built-in dreamer unchanged doesn't freeze its prompt into the project.
    let dreamer = w.ceremonies.iter().find(|c| c.name == "dreamer").unwrap().clone();
    w.handle.send(Command::SaveCeremony {
        name: "dreamer".into(),
        ceremony: dreamer.def,
        instructions: dreamer.instructions,
    });

    w.handle.send(Command::RunCeremony { name: "flaky-tests".into() });
    let t = w.wait("T-001", Status::Backlog);
    assert!(t.section(sections::CONTEXT).unwrap().contains("flaky-tests ceremony"));

    w.handle.send(Command::DeleteCeremony { name: "flaky-tests".into() });
    w.pump("flaky-tests removed", |w| !w.ceremonies.iter().any(|c| c.name == "flaky-tests"));
    assert!(!w.repo.join(".dibber/roles/flaky-tests.md").exists());
    assert!(!w.repo.join(".dibber/roles/dreamer.md").exists());
    w.handle.send(Command::Shutdown);
}
