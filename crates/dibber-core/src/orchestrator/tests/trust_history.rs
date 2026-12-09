//! Trust from history and the assumptions ledger.

use super::*;

#[test]
fn enough_approvals_file_a_trust_card_and_approving_it_loosens_the_gate() {
    let mut w = World::restarted(
        "trust",
        S::new(vec![give_up()]),
        |p| p.autonomy = crate::autonomy::Autonomy { trust_after: 2, audit_one_in: 0, ..Default::default() },
        |repo| {
            branch_in_merge_review(repo, "T-001", "a.txt");
            ProjectConfig::set_in_table(repo, "autonomy", "merge_review", "always").unwrap();
            let earlier = Transition {
                ticket: "T-000".into(),
                kind: Kind::Task,
                size: None,
                from: Some(Status::MergeReview),
                to: Status::Merging,
                at: Utc::now() - chrono::Duration::hours(1),
                actor: "human".into(),
                model: None,
                tokens_in: 0,
                tokens_out: 0,
                tokens_cached: 0,
            };
            metrics::append(repo, &earlier).unwrap();
        },
    );
    w.wait("T-001", Status::MergeReview);
    // The second approval in a row reaches the threshold: a card, not a silent change.
    w.human("T-001", HumanAction::ApproveMerge);
    w.pump("a trust card", |w| w.board.values().any(|t| t.meta.trust.is_some()));
    let card = w.board.values().find(|t| t.meta.trust.is_some()).unwrap().clone();
    let p = card.meta.trust.clone().unwrap();
    assert_eq!((p.gate, p.to), (crate::trust::GateKind::Merge, Gate::Risky));
    assert_eq!(ProjectConfig::load(&w.repo).unwrap().autonomy.merge_review, Gate::Always, "not changed yet");

    w.human(card.id(), HumanAction::Promote);
    w.wait(card.id(), Status::Done);
    assert_eq!(ProjectConfig::load(&w.repo).unwrap().autonomy.merge_review, Gate::Risky);
    assert!(trust::load(&w.repo).iter().any(|e| e.outcome == trust::Outcome::Raised));
    w.handle.send(Command::Shutdown);
}

#[test]
fn a_rejected_spot_check_tightens_the_gate() {
    let mut w = World::restarted(
        "trust-tighten",
        S::new(vec![give_up()]),
        |p| {
            p.autonomy = crate::autonomy::Autonomy {
                merge_review: Gate::Never,
                audit_one_in: 1, // every item is a spot check
                ..Default::default()
            }
        },
        |repo| {
            // As if the gate had picked it for a spot check when it reached review.
            branch_in_merge_review(repo, "T-001", "a.txt");
            ProjectConfig::set_in_table(repo, "autonomy", "merge_review", "never").unwrap();
            let mut board = Board::load(repo).unwrap();
            let mut t = board.get("T-001").cloned().unwrap();
            t.append_section(sections::REVIEW_LOG, workflow::SAMPLED_NOTE);
            board.save(t).unwrap();
        },
    );
    w.wait("T-001", Status::MergeReview);
    w.human("T-001", HumanAction::RequestChanges { comment: "no".into() });
    w.wait("T-001", Status::ChangesRequested);
    w.pump("a tighter gate", |w| ProjectConfig::load(&w.repo).unwrap().autonomy.merge_review == Gate::Risky);
    w.handle.send(Command::Shutdown);
}

#[test]
fn rejecting_an_assumption_files_a_follow_up_and_confirming_does_not() {
    let mut w = World::restarted(
        "assumptions",
        S::new(vec![give_up()]),
        |_| {},
        |repo| {
            branch_in_merge_review(repo, "T-001", "a.txt");
            let a = |t: &str, one_way| assumptions::Assumed { text: t.into(), one_way };
            assumptions::record(repo, "T-001", "coder", &[a("ttl is 30 days", true), a("drop the column", true)])
                .unwrap();
        },
    );
    w.wait("T-001", Status::MergeReview);
    w.handle.send(Command::ReviewAssumption { id: "T-001/A1".into(), confirm: true });
    w.handle.send(Command::ReviewAssumption { id: "T-001/A2".into(), confirm: false });
    w.pump("both reviewed", |w| {
        w.board.get("T-001").and_then(|t| t.section(sections::ASSUMPTIONS)).is_some_and(|s| s.contains("Rejected"))
    });
    let ledger = assumptions::load(&w.repo);
    assert_eq!(ledger[0].status, assumptions::Status::Confirmed);
    assert_eq!(ledger[1].status, assumptions::Status::Rejected);
    assert!(ledger[1].follow_up.starts_with("R-"), "{ledger:?}");
    let t = w.board.get("T-001").unwrap();
    let section = t.section(sections::ASSUMPTIONS).unwrap();
    assert!(section.contains("Confirmed") && section.contains("Rejected, follow-up"), "{section}");
    w.handle.send(Command::Shutdown);
}
