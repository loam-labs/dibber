//! What happens when the model server is down or missing.

use super::*;

#[test]
fn model_trouble_returns_the_ticket_and_holds_new_runs() {
    use crate::llm::ModelErrorKind;
    let esc = json!({"summary": "s", "decision": "d", "options": [{"label": "a"}]});
    let w = World::with_model(
        "model-down",
        S::with_steps(vec![S::fail(ModelErrorKind::Auth, "401"), Ok(S::call("escalate", esc))]),
        crate::autonomy::Autonomy::default(),
    );
    let mut b = Board::load(&w.repo).unwrap();
    let t = b.create(Kind::Task, "work", Status::Todo).unwrap();
    b.save(t).unwrap();
    w.handle.send(Command::Reload);

    // Collect events until `done` says so; every event seen is returned.
    let until = |seen: &mut Vec<Event>, secs: u64, done: &dyn Fn(&Event) -> bool| {
        let end = std::time::Instant::now() + Duration::from_secs(secs);
        while let Ok(e) = w.events.recv_timeout(end.saturating_duration_since(std::time::Instant::now())) {
            let stop = done(&e);
            seen.push(e);
            if stop {
                return true;
            }
        }
        false
    };
    let status = |e: &Event, s: Status| matches!(e, Event::TicketChanged(t) if t.meta.status == s);

    let mut seen = vec![];
    assert!(until(&mut seen, 30, &|e| matches!(e, Event::ModelServer(Some(_)))), "no banner: {seen:?}");
    let Some(Event::ModelServer(Some(down))) = seen.last() else { unreachable!() };
    assert_eq!(down.kind, ModelErrorKind::Auth);
    // Back where it was claimed from, and nothing else starts while the model is down.
    assert!(until(&mut seen, 30, &|e| status(e, Status::Todo)));
    seen.clear();
    until(&mut seen, 1, &|_| false);
    assert!(!seen.iter().any(|e| status(e, Status::NeedsHuman) || status(e, Status::InProgress)), "{seen:?}");
    assert!(!seen.iter().any(|e| matches!(e, Event::RunStarted { .. })));

    // Rechecked (nothing to probe in a test, so it counts as back): work resumes.
    w.handle.send(Command::CheckModel);
    assert!(until(&mut seen, 30, &|e| matches!(e, Event::ModelServer(None))));
    assert!(until(&mut seen, 30, &|e| status(e, Status::NeedsHuman)));
    w.handle.send(Command::Shutdown);
}

#[test]
fn chat_sent_while_the_model_is_down_is_queued_and_answered_when_it_is_back() {
    use crate::llm::ModelErrorKind;
    let w = World::with_model(
        "model-down-chat",
        S::with_steps(vec![
            S::fail(ModelErrorKind::Auth, "401"),
            Ok(S::call("answer", json!({"message": "Nothing runs yet.", "sources": []}))),
        ]),
        crate::autonomy::Autonomy::default(),
    );
    let mut b = Board::load(&w.repo).unwrap();
    let t = b.create(Kind::Task, "work", Status::Todo).unwrap();
    b.save(t).unwrap();
    w.handle.send(Command::Reload);
    let until = |secs: u64, done: &dyn Fn(&Event) -> bool| {
        let end = std::time::Instant::now() + Duration::from_secs(secs);
        while let Ok(e) = w.events.recv_timeout(end.saturating_duration_since(std::time::Instant::now())) {
            if done(&e) {
                return true;
            }
        }
        false
    };
    assert!(until(30, &|e| matches!(e, Event::ModelServer(Some(_)))));
    // Keep the coder off the ticket once the server is back.
    w.handle.send(Command::SetPaused(true));

    w.handle.send(Command::Ask { question: "What runs?".into(), history: vec![] });
    assert!(until(30, &|e| matches!(e, Event::Asking(w) if w == QUEUED)), "not shown as queued");
    w.handle.send(Command::CheckModel);
    let answer = std::cell::RefCell::new(None);
    assert!(until(30, &|e| {
        if let Event::Answer(r) = e {
            *answer.borrow_mut() = Some(r.clone());
        }
        answer.borrow().is_some()
    }));
    let r = answer.into_inner().unwrap();
    assert_eq!((r.error, r.message), (None, "Nothing runs yet.".into()));
    w.handle.send(Command::Shutdown);
}

#[test]
fn no_model_configured_holds_runs_with_a_banner() {
    let repo = temp_repo("no-model");
    init_project(&repo).unwrap();
    git::commit_path(&repo, DIBBER_DIR, "init dibber").unwrap();
    let mut b = Board::load(&repo).unwrap();
    let t = b.create(Kind::Task, "work", Status::Todo).unwrap();
    b.save(t).unwrap();
    let cfg = OrchestratorConfig {
        repo: repo.clone(),
        project: ProjectConfig::load(&repo).unwrap(),
        worktrees_dir: std::env::temp_dir().join(format!("dibber-wt-no-model-{}", std::process::id())),
        // What `from_disk` does with a fresh config.
        providers: Arc::new(|pick| {
            let ModelPick::Tier(tier) = pick else { unreachable!("only the tier is checked here") };
            Err(GlobalConfig::default().resolve_tier(tier, None).unwrap_err())
        }),
        code_host: Arc::new(GhCli),
        reloadable: false,
        secret_vars: Default::default(),
        onboard: false,
        assets: None,
    };
    let (handle, events, _) = spawn(cfg).unwrap();
    handle.send(Command::Reload);
    let mut seen = vec![];
    let end = std::time::Instant::now() + Duration::from_secs(3);
    while let Ok(e) = events.recv_timeout(end.saturating_duration_since(std::time::Instant::now())) {
        seen.push(e);
    }
    let banner = seen.iter().find_map(|e| match e {
        Event::ModelServer(Some(d)) => Some(d),
        _ => None,
    });
    let down = banner.unwrap_or_else(|| panic!("no banner: {seen:?}"));
    assert_eq!(down.kind, ModelErrorKind::NotConfigured);
    assert_eq!(down.message, "Pick a model to get started.");
    assert!(!seen.iter().any(|e| matches!(e, Event::RunStarted { .. })), "{seen:?}");
    handle.send(Command::Shutdown);
}

#[test]
fn model_down_messages_say_what_to_do() {
    use crate::llm::ModelErrorKind::*;
    let server = ModelServer {
        name: "local-coder".into(),
        model: "qwen".into(),
        base_url: "http://localhost:8080/v1".into(),
        api_key: None,
        api_key_env: "MY_KEY".into(),
    };
    let m = |k, installed: Option<&[String]>| {
        model_down_message(
            k,
            Some(&server),
            "connection refused
more",
            installed,
        )
    };
    assert_eq!(
        m(Unreachable, None),
        "Can't reach the model server at http://localhost:8080/v1 (connection refused). Agents are waiting; Dibber rechecks every minute."
    );
    assert!(m(Auth, None).contains("env var MY_KEY"));
    let installed = ["a".to_string(), "b".to_string()];
    assert!(m(UnknownModel, Some(&installed)).contains("no model 'qwen'. Installed: a, b"));
}

#[test]
fn model_probe_is_healthy_when_the_server_answers_as_needed() {
    use crate::llm::ModelErrorKind::*;
    let ok = |ids: &[&str]| Ok(ids.iter().map(|s| s.to_string()).collect::<Vec<_>>());
    assert!(model_probe_result(Unreachable, "m", ok(&[])).is_ok());
    assert!(model_probe_result(Unreachable, "m", Err(anyhow::anyhow!("refused"))).is_err());
    assert!(model_probe_result(Auth, "m", ok(&["x"])).is_ok());
    assert!(model_probe_result(UnknownModel, "m", ok(&["x"])).is_err());
    assert!(model_probe_result(UnknownModel, "m", ok(&["x", "m"])).is_ok());
}
