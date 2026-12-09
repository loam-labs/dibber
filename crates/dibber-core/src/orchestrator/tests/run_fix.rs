//! Run on the base branch that can't start the app files a fix ticket.

use super::*;

#[test]
fn a_run_that_cant_start_files_one_fix_ticket() {
    let mut w = World::tweaked("runfix", S::new(vec![]), |p| {
        p.preview.start = "exit 3".into();
        p.preview.ready_timeout_secs = 5;
    });
    w.handle.send(Command::RunApp { ticket: None });
    let t = w.wait_until("T-001", "the Run fix", |t| t.meta.title.starts_with("Make Run start"));
    let context = t.section(sections::CONTEXT).unwrap_or_default().to_string();
    assert!(context.contains("start = `exit 3`"), "{context}");
    assert!(context.contains("exited"), "names what went wrong: {context}");
    w.handle.send(Command::Shutdown);
}
