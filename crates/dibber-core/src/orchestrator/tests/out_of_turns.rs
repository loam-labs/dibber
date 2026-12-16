//! A coder that runs out of turns carries on by itself before it asks you.

use super::*;

#[test]
fn out_of_turns_with_work_continues_twice_then_asks() {
    let out = |n: u32| {
        [
            S::call("write_file", json!({"path": format!("part{n}.txt"), "content": "work\n"})),
            S::call(
                "escalate",
                json!({"summary": format!("Ran out of turns after part {n}."), "decision": "Give me another round?",
                       "options": [{"label": "One more round"}]}),
            ),
        ]
    };
    let script: Vec<_> = (1..=3).flat_map(out).collect();
    let mut w = World::restarted("continue", S::new(script), |p| p.max_agent_turns = 2, |_| {});
    Board::load(&w.repo).unwrap().create(Kind::Task, "Big game", Status::Todo).unwrap();
    w.handle.send(Command::Reload);

    let t = w.wait("T-001", Status::NeedsHuman);
    assert_eq!(t.meta.continuations, workflow::MAX_CONTINUATIONS, "two fresh runs before asking");
    let log = t.section(sections::WORK_LOG).unwrap();
    assert!(log.contains("Ran out of turns after part 1.") && log.contains("Ran out of turns after part 2."), "{log}");
    assert!(t.meta.escalation.unwrap().summary.contains("part 3"));
    w.handle.send(Command::Shutdown);
}
