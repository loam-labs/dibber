//! Request-to-merge flow, autonomy, priorities and the scheduler.

use super::*;

#[test]
fn request_to_merged_code_end_to_end() {
    let spec = json!({
        "user_story": "As a visitor, I want a greeting, so that I feel welcome",
        "scenarios": "GIVEN the repo WHEN I read hello.txt THEN it says hello",
        "tickets": [{
            "title": "Add hello file", "user_story": "As a visitor...", "goal": "hello.txt exists",
            "bdd": "GIVEN the repo WHEN I read hello.txt THEN it says hello", "size": "XS"
        }]
    });
    let mut w = World::new(
        "e2e",
        vec![
            // refiner
            S::call(
                "ask_user",
                json!({"questions": ["Which greeting?"], "research": [{"fact": "Hello is polite", "source": "a.example"}]}),
            ),
            S::call("propose_spec", spec),
            // coder
            S::call("write_file", json!({"path": "hello.txt", "content": "hello\n"})),
            S::call("submit_for_review", json!({"work_log": "added hello.txt"})),
            // reviewer
            S::call("approve", json!({"notes": "matches scenario", "summary": "Visitors are greeted."})),
            // walkthrough, on the merged base
            S::call(
                "submit_walkthrough",
                json!({
                    "scenarios": [{"scenario": "1", "passed": true, "evidence": "cat hello.txt prints hello"}],
                    "summary": "Visitors are greeted."
                }),
            ),
        ],
    );

    w.handle.send(Command::NewRequest { title: "Greet visitors".into(), text: "Say hello".into() });
    w.wait("R-001", Status::AwaitingUser);
    w.human("R-001", HumanAction::Answer { text: "hello".into() });
    w.wait("R-001", Status::SpecReview);
    w.human("R-001", HumanAction::ApproveSpec { note: String::new() });

    let t = w.wait("T-001", Status::MergeReview);
    assert!(t.section(sections::WORK_LOG).unwrap().contains("added hello.txt"));
    // Looked up before the questions, and still there for the coder two runs later.
    assert!(t.section(sections::RESEARCH).unwrap().contains("- Hello is polite (a.example, checked "));
    assert_eq!(t.meta.parent.as_deref(), Some("R-001"));

    w.human("T-001", HumanAction::ApproveMerge);
    let t = w.wait("T-001", Status::Done);
    assert!(t.section(sections::SUMMARY).unwrap().contains("Visitors are greeted"));

    // Its only child is done: the tester walks the scenarios, then you decide.
    let r = w.wait_until("R-001", "walkthrough card", |t| {
        t.meta.status == Status::Acceptance && t.meta.walkthrough.is_some()
    });
    assert!(r.meta.walkthrough.as_ref().unwrap().all_passed(), "{:?}", r.meta.walkthrough);
    assert!(r.section(sections::WALKTHROUGH).unwrap().contains("cat hello.txt prints hello"));
    w.human("R-001", HumanAction::Accept);
    w.wait("R-001", Status::Done);

    // Its forecast was recorded when the tickets were created.
    let recs = forecast::load_records(&w.repo);
    assert_eq!(recs.len(), 1, "{recs:?}");
    assert_eq!(recs[0].ticket, "R-001");
    assert!(recs[0].low_confidence, "no history yet");

    // Code landed on main, branch and worktree are gone.
    assert_eq!(std::fs::read_to_string(w.repo.join("hello.txt")).unwrap(), "hello\n");
    assert!(!git::branch_exists(&w.repo, "dibber/T-001"));

    // Every transition was committed and recorded, but the routine ones
    // ride along with milestones: a task to done is two board commits.
    let log = git::git(&w.repo, &["log", "--format=%B"]).unwrap();
    assert!(log.contains("T-001 merge_review -> merging"), "{log}");
    assert!(log.contains("T-001 todo -> in_progress"), "{log}");
    let subjects = git::git(&w.repo, &["log", "--format=%s"]).unwrap();
    assert!(subjects.contains("Merge T-001: Add hello file"), "{subjects}");
    let board_commits = subjects.lines().filter(|l| l.starts_with("dibber: T-001")).count();
    assert!(board_commits <= 2, "{subjects}");
    let m = metrics::load(&w.repo).unwrap();
    assert!(m.iter().any(|x| x.ticket == "T-001" && x.actor == "agent:reviewer" && x.to == Status::MergeReview));
    // ...and runs left transcripts.
    assert!(w.repo.join(".dibber/runs/T-001").read_dir().unwrap().count() >= 2);

    w.handle.send(Command::Shutdown);
}

#[test]
fn autonomy_approves_safe_gates_and_says_why_others_wait() {
    let spec = json!({
        "user_story": "As a visitor, I want a greeting",
        "scenarios": "GIVEN the repo WHEN I read hello.txt THEN it says hello",
        "tickets": [{
            "title": "Add hello file", "user_story": "As a visitor...", "goal": "hello.txt exists",
            "bdd": "GIVEN the repo WHEN I read hello.txt THEN it says hello", "size": "XS"
        }]
    });
    let mut w = World::with_autonomy(
        "autonomy",
        vec![
            S::call("propose_spec", spec),
            S::call("write_file", json!({"path": "hello.txt", "content": "hello\n"})),
            S::call("submit_for_review", json!({"work_log": "added hello.txt"})),
            S::call("approve", json!({"notes": "ok", "summary": "Visitors are greeted."})),
            S::call(
                "submit_walkthrough",
                json!({
                    "scenarios": [{"scenario": "1", "passed": true, "evidence": "cat hello.txt prints hello"}],
                    "summary": "It works."
                }),
            ),
        ],
        crate::autonomy::Autonomy::for_new_project(),
    );
    w.handle.send(Command::NewRequest { title: "Greet visitors".into(), text: "Say hello".into() });

    // An XS spec isn't risky: its tickets are created without a click.
    let r = w.wait("R-001", Status::FannedOut);
    assert!(r.section(sections::CONVERSATION).unwrap().contains("Approved by Dibber for you"));

    // The project has no checks, so nothing proves the change works: it waits.
    let t = w.wait("T-001", Status::MergeReview);
    let log = t.section(sections::REVIEW_LOG).unwrap();
    assert!(log.contains("**Waiting for you because**") && log.contains("the project has no checks"), "{log}");
    let m = metrics::load(&w.repo).unwrap();
    assert!(!m.iter().any(|x| x.ticket == "R-001" && x.to == Status::SpecReview), "never waited on you");

    w.human("T-001", HumanAction::ApproveMerge);
    // Every scenario passed in the walkthrough: accepted for you.
    let r = w.wait("R-001", Status::Done);
    assert!(
        r.section(sections::WALKTHROUGH).unwrap().contains("Accepted automatically"),
        "{:?}",
        r.section(sections::WALKTHROUGH)
    );
    w.handle.send(Command::Shutdown);
}

#[test]
fn what_the_walkthrough_finds_is_fixed_before_you_look() {
    let spec = json!({
        "user_story": "As a visitor, I want a greeting",
        "scenarios": "GIVEN the repo WHEN I read hello.txt THEN it says hello",
        "tickets": [{
            "title": "Add hello file", "user_story": "As a visitor...", "goal": "hello.txt exists",
            "bdd": "GIVEN the repo WHEN I read hello.txt THEN it says hello", "size": "XS"
        }]
    });
    let walkthrough = || {
        S::call(
            "submit_walkthrough",
            json!({
                "scenarios": [{"scenario": "1", "passed": true, "evidence": "it says hello"}],
                "summary": "It works, but looks odd.",
                "defects": [{"where": "hello.txt", "sees": "small letters", "should": "a capital H"}]
            }),
        )
    };
    let code = |content: &str| {
        vec![
            S::call("write_file", json!({"path": "hello.txt", "content": content})),
            S::call("submit_for_review", json!({"work_log": "done"})),
            S::call("approve", json!({"notes": "ok", "summary": "Visitors are greeted."})),
        ]
    };
    let script = [
        vec![S::call("propose_spec", spec)],
        code("hello"),
        vec![walkthrough()],
        code("Hello"),
        vec![walkthrough()],
        code("HELLO"),
        vec![walkthrough()],
    ]
    .concat();
    let mut w = World::with_autonomy("walkthrough-fixes", script, crate::autonomy::Autonomy::for_new_project());
    w.handle.send(Command::NewRequest { title: "Greet visitors".into(), text: "Say hello".into() });
    w.wait("T-001", Status::MergeReview);
    w.human("T-001", HumanAction::ApproveMerge);

    // Back to work without asking, though every scenario passed.
    let t = w.wait("T-002", Status::MergeReview);
    assert_eq!(t.meta.parent.as_deref(), Some("R-001"));
    assert!(t.section(sections::ACCEPTANCE).unwrap().contains("THEN a capital H"));
    w.human("T-002", HumanAction::ApproveMerge);

    w.wait("T-003", Status::MergeReview);
    w.human("T-003", HumanAction::ApproveMerge);

    // After the second round it still finds something: now you say what is good enough.
    let r = w.wait_until("R-001", "walkthrough card", |t| {
        t.meta.status == Status::Acceptance && t.meta.walkthrough.is_some()
    });
    let card = r.section(sections::WALKTHROUGH).unwrap();
    assert!(
        card.contains("Waiting for you because** the walkthrough still found something that looks wrong"),
        "{card}"
    );
    w.handle.send(Command::Shutdown);
}

#[test]
fn a_reply_to_a_failed_walkthrough_files_a_follow_up_request() {
    let spec = json!({
        "user_story": "As a visitor, I want a greeting",
        "scenarios": "GIVEN the repo WHEN I read hello.txt THEN it says hello",
        "tickets": [{
            "title": "Add hello file", "user_story": "As a visitor...", "goal": "hello.txt exists",
            "bdd": "GIVEN the repo WHEN I read hello.txt THEN it says hello", "size": "XS"
        }]
    });
    let mut w = World::with_autonomy(
        "walkthrough-reply",
        vec![
            S::call("propose_spec", spec),
            S::call(
                "write_file",
                json!({"path": "hello.txt", "content": "hi
"}),
            ),
            S::call("submit_for_review", json!({"work_log": "added hello.txt"})),
            S::call("approve", json!({"notes": "ok", "summary": "Visitors are greeted."})),
            S::call(
                "submit_walkthrough",
                json!({
                    "scenarios": [{"scenario": "1", "passed": false, "evidence": "it says hi"}],
                    "summary": "The greeting is wrong."
                }),
            ),
        ],
        crate::autonomy::Autonomy::for_new_project(),
    );
    w.handle.send(Command::NewRequest { title: "Greet visitors".into(), text: "Say hello".into() });
    w.wait("T-001", Status::MergeReview);
    w.human("T-001", HumanAction::ApproveMerge);

    // A failed scenario waits for you, whatever the gate.
    let r = w.wait_until("R-001", "walkthrough card", |t| {
        t.meta.status == Status::Acceptance && t.meta.walkthrough.is_some()
    });
    assert_eq!(r.meta.walkthrough.as_ref().unwrap().passed, 0);
    assert!(r.section(sections::WALKTHROUGH).unwrap().contains("**Waiting for you because**"));

    w.human("R-001", HumanAction::Reply { text: "It should say hello, not hi".into() });
    let r = w.wait("R-001", Status::Done);
    assert!(
        r.section(sections::WALKTHROUGH).unwrap().contains("Follow-up filed as R-002"),
        "{:?}",
        r.section(sections::WALKTHROUGH)
    );
    let f = w.wait_until("R-002", "filed", |_| true);
    assert!(f.meta.title.starts_with("Follow-up: Greet visitors"));
    let asked = f.section(sections::CONVERSATION).unwrap();
    assert!(asked.contains("It should say hello, not hi") && asked.contains("R-001"), "{asked}");
    w.handle.send(Command::Shutdown);
}

#[test]
fn model_failure_escalates_to_human() {
    // An empty script makes every model call fail.
    let mut w = World::new("fail", vec![]);
    w.handle.send(Command::NewRequest { title: "x".into(), text: "y".into() });
    let t = w.wait("R-001", Status::NeedsHuman);
    let e = t.meta.escalation.unwrap();
    assert!(e.summary.contains("failed"));
    assert_eq!(t.meta.resume_status, Some(Status::Intake));
    w.handle.send(Command::Shutdown);
}

#[test]
fn every_refiner_run_can_interview_and_knows_today() {
    let ask = || {
        S::call("ask_user", json!({"questions": [{"question": "Who is it for?", "options": ["Visitors", "Admins"]}]}))
    };
    let mut w = World::new("interview", vec![ask()]);
    w.handle.send(Command::NewRequest { title: "Greet".into(), text: "Say hello".into() });
    w.wait("R-001", Status::AwaitingUser);
    let dir = w.repo.join(".dibber/runs/R-001");
    let f = dir.read_dir().unwrap().next().unwrap().unwrap().path();
    let transcript = std::fs::read_to_string(f).unwrap();
    assert!(transcript.contains("Interviewing the product manager"), "no opt-in toggle: always available");
    let today = chrono::Local::now().format("%Y-%m-%d").to_string();
    assert!(transcript.contains(&format!("Today's date: {today}")), "so versions aren't picked from memory");
    w.handle.send(Command::Shutdown);
}

/// Two Todo tasks: T-001 low value and big, T-002 high value and small.
pub(super) fn prioritized_board(repo: &Path, status: Status) {
    let mut b = Board::load(repo).unwrap();
    for (value, size) in [(1, Size::L), (5, Size::XS)] {
        let mut t = b.create(Kind::Task, "work", status).unwrap();
        t.meta.size = Some(size);
        t.meta.priority = Some(Priority { value, ..priority::DEFAULT });
        b.save(t).unwrap();
    }
}

#[test]
fn scheduler_starts_the_higher_priority_ticket_first() {
    let esc = json!({"summary": "s", "decision": "d", "options": [{"label": "a"}]});
    let mut w = World::new("prio", vec![S::call("escalate", esc.clone()), S::call("escalate", esc)]);
    prioritized_board(&w.repo, Status::Todo);
    w.handle.send(Command::Reload);
    w.wait("T-001", Status::NeedsHuman);
    let log = w.log.lock().unwrap().clone();
    let started: Vec<_> = log.iter().filter(|l| l.ends_with("in_progress")).collect();
    assert_eq!(started.first().map(|s| s.as_str()), Some("T-002 in_progress"), "{log:?}");
    w.handle.send(Command::Shutdown);
}

#[test]
fn set_ranks_pins_and_persists() {
    let mut w = World::new("ranks", vec![]);
    prioritized_board(&w.repo, Status::Backlog);
    w.handle.send(Command::Reload);
    w.handle.send(Command::SetRanks(vec![("T-001".into(), Some(1)), ("T-404".into(), Some(2))]));
    w.wait_until("T-001", "pinned", |t| t.meta.priority.as_ref().is_some_and(|p| p.rank_override == Some(1)));
    let on_disk = Board::load(&w.repo).unwrap();
    assert_eq!(on_disk.get("T-001").unwrap().meta.priority.as_ref().unwrap().rank_override, Some(1));
    // A reorder is routine: it waits for the next milestone, or shutdown.
    assert!(!git::git(&w.repo, &["log", "--format=%s", "-1"]).unwrap().contains("reorder"));
    w.handle.send(Command::Shutdown);
    let committed = (0..50).any(|_| {
        std::thread::sleep(Duration::from_millis(100));
        git::git(&w.repo, &["log", "--format=%s", "-1"]).unwrap().contains("reorder T-001")
    });
    assert!(committed, "one 'reorder' commit, unknown ids skipped");
}

#[test]
fn tasks_inherit_the_request_priority_unless_scored() {
    let parent = Priority { value: 4, risk: 2, confidence: 0.9, rank_override: Some(3), class: None };
    let mut d: TicketDraft =
        serde_json::from_value(json!({"title":"t","user_story":"u","goal":"g","bdd":"b","size":"S"})).unwrap();
    assert_eq!(task_priority(&d, Some(&parent)), Some(Priority { rank_override: None, ..parent.clone() }));
    assert_eq!(task_priority(&d, None), None);
    d.value = Some(2);
    d.class = Some(PriorityClass::Security);
    let p = task_priority(&d, Some(&parent)).unwrap();
    assert_eq!((p.value, p.risk, p.class), (2, 2, Some(PriorityClass::Security)));
}

/// You send a spec back with a correction: the next draft doesn't still list
/// what the first one assumed next to a spec that says the opposite.
#[test]
fn a_new_draft_of_a_spec_lists_only_its_own_assumptions() {
    let spec = |assumed: &str| {
        json!({
            "user_story": "As a visitor...", "scenarios": "GIVEN x WHEN y THEN z", "assumptions": [assumed],
            "tickets": [{"title": "Add a page", "user_story": "As a visitor...", "goal": "a page",
                         "bdd": "GIVEN x WHEN y THEN z", "size": "XS"}]
        })
    };
    let mut w = World::new(
        "new-draft",
        vec![
            S::call("propose_spec", spec("Dates count from today")),
            S::call("propose_spec", spec("The page has no sign-in")),
        ],
    );
    w.handle.send(Command::NewRequest { title: "Page".into(), text: "A page".into() });
    let r = w.wait("R-001", Status::SpecReview);
    assert!(r.section(sections::ASSUMPTIONS).unwrap().contains("Dates count from today"));
    w.human("R-001", HumanAction::RejectSpec { comment: "Dates count from the last visit".into() });
    let r = w.wait_until("R-001", "the second draft", |t| {
        t.meta.status == Status::SpecReview
            && t.section(sections::ASSUMPTIONS).is_some_and(|a| a.contains("The page has no sign-in"))
    });
    assert!(!r.section(sections::ASSUMPTIONS).unwrap().contains("Dates count from today"));
}
