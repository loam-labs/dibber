//! The project chat and escalation chats.

use super::*;

#[test]
fn the_project_chat_answers_from_what_it_reads_and_writes_nothing() {
    let mut w = World::new(
        "ask",
        vec![
            S::call("read_file", json!({"path": ".dibber/project.toml"})),
            S::call(
                "answer",
                json!({"message": "T-001 is in To do; nothing runs yet.",
                    "sources": [".dibber/tickets/T-001-export.md"],
                    "request": {"title": "Export as JSON too", "text": "People asked for JSON."}}),
            ),
        ],
    );
    Board::load(&w.repo).unwrap().create(Kind::Task, "Export", Status::Backlog).unwrap();
    git::commit_path(&w.repo, DIBBER_DIR, "a ticket").unwrap();
    w.handle.send(Command::Reload);
    w.wait("T-001", Status::Backlog);
    let commits = || git::git(&w.repo, &["rev-list", "--count", "HEAD"]).unwrap();
    let before = commits();

    w.handle.send(Command::Ask { question: "What's going on with export?".into(), history: vec![] });
    let deadline = std::time::Instant::now() + Duration::from_secs(30);
    let mut reading = vec![];
    let reply = loop {
        match w.events.recv_timeout(deadline.saturating_duration_since(std::time::Instant::now())) {
            Ok(Event::Asking(what)) => reading.push(what),
            Ok(Event::Answer(r)) => break r,
            Ok(Event::Error(e)) => panic!("orchestrator error: {e}"),
            Ok(_) => {}
            Err(_) => panic!("no answer"),
        }
    };
    assert_eq!(reply.error, None);
    assert_eq!(reply.message, "T-001 is in To do; nothing runs yet.");
    assert_eq!(reply.sources, [".dibber/tickets/T-001-export.md"]);
    assert_eq!(reply.request.map(|r| r.title), Some("Export as JSON too".into()));
    assert!(reading.contains(&"reading .dibber/project.toml".to_string()), "{reading:?}");
    assert_eq!(commits(), before, "asking writes nothing");
    assert!(w.repo.join(".dibber/runs/_chat").read_dir().unwrap().next().is_some(), "the run is logged");
}

#[test]
fn escalation_chat_replies_then_resolves() {
    let escalation = json!({"summary": "The spec says CSV and JSON", "decision": "Which export format?",
        "options": [{"label": "CSV"}, {"label": "Park it", "resume": "backlog"}]});
    let mut w = World::new(
        "chat",
        vec![
            S::call("escalate", escalation),
            // chat 1: look, then answer
            S::call("list_dir", json!({"path": "."})),
            S::call("reply", json!({"message": "Only CSV is used by the importer."})),
            // chat 2: settled
            S::call("resolve", json!({"choice": 1, "decision": "Park it until the importer is rewritten."})),
        ],
    );
    Board::load(&w.repo).unwrap().create(Kind::Task, "Export", Status::Todo).unwrap();
    w.handle.send(Command::Reload);
    let t = w.wait("T-001", Status::NeedsHuman);
    assert_eq!(workflow::chat_role(&t), Role::Coder);

    w.human("T-001", HumanAction::Chat { text: "Which one do people use?".into() });
    let t = w.wait_until("T-001", "a reply", |t| {
        t.section(sections::ESCALATIONS).is_some_and(|s| s.contains("**Coder:** Only CSV"))
    });
    assert_eq!(t.meta.status, Status::NeedsHuman, "a reply leaves the decision to you");
    assert!(t.meta.escalation.is_some());

    w.human("T-001", HumanAction::Chat { text: "Then park it.".into() });
    let t = w.wait("T-001", Status::Backlog);
    let log = t.section(sections::ESCALATIONS).unwrap();
    assert!(log.contains("**You:** Which one do people use?") && log.contains("**You:** Then park it."), "{log}");
    assert!(log.contains("**Resolved by the coder in chat:** Park it\n\nPark it until the importer"), "{log}");
    assert!(t.meta.escalation.is_none());
    let runs: Vec<String> = w
        .repo
        .join(".dibber/runs/T-001")
        .read_dir()
        .unwrap()
        .map(|f| f.unwrap().file_name().to_string_lossy().to_string())
        .collect();
    assert_eq!(runs.iter().filter(|n| n.contains("-chat-coder")).count(), 2, "{runs:?}");
    w.handle.send(Command::Shutdown);
}
