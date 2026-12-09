//! Which ticket goes first: one comparator shared by the scheduler, the
//! forecast and the board, so what you see is what runs.
//!
//! ```text
//! score = value × confidence × (1 + risk_weight × risk) / effort_points
//! ```
//!
//! A ticket linked to a product goal (`meta.goal`, see `product.rs`) gets its
//! score multiplied by `1 + goal_alignment`: a few percent, more for earlier
//! goals, so it ranks above an otherwise equal unlinked ticket.
//!
//! `effort_points` comes from the size (`Size::points`, M when unsized). Bugs
//! and security issues are scored with at least the configured risk floor. A
//! manual position (`rank_override`, set by dragging a card) wins over the
//! score: ranked tickets come first, lowest rank first.

use std::cmp::Ordering;

use crate::config::PriorityConfig;
use crate::ticket::{Priority, PriorityClass, Size, Ticket};

/// What an unscored ticket counts as: middling value, unsure, a little risk.
pub const DEFAULT: Priority = Priority { value: 3, risk: 1, confidence: 0.5, rank_override: None, class: None };

/// A ticket's priority score and how it was worked out.
#[derive(Clone, Debug, PartialEq)]
pub struct Score {
    pub score: f32,
    /// How it was computed, e.g. `v4 × c0.8 × (1+0.25×3) / 2pt = 2.80`.
    pub reason: String,
}

/// Score a ticket from its value, confidence, risk and size.
pub fn score(t: &Ticket, cfg: &PriorityConfig) -> Score {
    let (p, guessed) = match &t.meta.priority {
        Some(p) => (p.clone(), false),
        None => (DEFAULT, true),
    };
    let floor = match p.class {
        Some(PriorityClass::Bug) => cfg.bug_risk_floor,
        Some(PriorityClass::Security) => cfg.security_risk_floor,
        None => 0,
    };
    let risk = p.risk.max(floor).min(5);
    let value = p.value.clamp(1, 5);
    let confidence = p.confidence.clamp(0.05, 1.0);
    let points = t.meta.size.unwrap_or(Size::M).points();
    let align = t.meta.goal.as_deref().map_or(0.0, goal_alignment);
    let score = value as f32 * confidence * (1.0 + cfg.risk_weight * risk as f32) * (1.0 + align) / points;
    let mut reason = format!("v{value} × c{confidence:.1} × (1+{}×{risk})", cfg.risk_weight);
    if let Some(goal) = &t.meta.goal {
        reason.push_str(&format!(" × (1+{align:.2} for goal {goal})"));
    }
    reason.push_str(&format!(" / {points}pt = {score:.2}"));
    if risk > p.risk {
        let class = if p.class == Some(PriorityClass::Security) { "security" } else { "bug" };
        reason.push_str(&format!(" ({class}: risk raised to {risk})"));
    }
    if guessed {
        reason.push_str(" (not scored yet: defaults)");
    }
    Score { score, reason }
}

/// How much a link to product goal `G<n>` adds to the score: 0.10 for being
/// linked at all, plus 0.02 for each place earlier than G5 (G1 +0.18 ... G5+
/// +0.10). It assumes the product manager lists goals in priority order and
/// numbers them that way. Small on purpose: it breaks near-ties toward the
/// product, it doesn't outvote value or risk.
pub fn goal_alignment(goal: &str) -> f32 {
    let n: u32 = goal.trim().trim_start_matches(['G', 'g']).parse().unwrap_or(u32::MAX);
    let earlier = 5u32.saturating_sub(n.max(1)).min(4);
    0.10 + 0.02 * earlier as f32
}

fn rank(t: &Ticket) -> Option<u32> {
    t.meta.priority.as_ref().and_then(|p| p.rank_override)
}

/// Higher priority first: manual rank (lowest first), then score, then id.
pub fn order(a: &Ticket, b: &Ticket, cfg: &PriorityConfig) -> Ordering {
    let by_rank = match (rank(a), rank(b)) {
        (Some(x), Some(y)) => x.cmp(&y),
        (Some(_), None) => Ordering::Less,
        (None, Some(_)) => Ordering::Greater,
        (None, None) => Ordering::Equal,
    };
    by_rank.then_with(|| score(b, cfg).score.total_cmp(&score(a, cfg).score)).then_with(|| a.id().cmp(b.id()))
}

/// Manual ranks after moving `moved` to just before `before` (or to the end
/// of `column` when `before` is None). `column` is the column's tickets in
/// display order. Everything up to and including the moved card is pinned
/// 1, 2, 3...; cards after it lose any old pin and fall back to their score.
pub fn rerank(column: &[&Ticket], moved: &str, before: Option<&str>) -> Vec<(String, Option<u32>)> {
    let mut ids: Vec<&str> = column.iter().map(|t| t.id()).filter(|id| *id != moved).collect();
    let at = before.and_then(|b| ids.iter().position(|id| *id == b)).unwrap_or(ids.len());
    ids.insert(at, moved);
    let had = |id: &str| column.iter().find(|t| t.id() == id).and_then(|t| rank(t));
    ids.iter()
        .enumerate()
        .filter_map(|(i, id)| {
            let want = (i <= at).then_some(i as u32 + 1);
            (want != had(id)).then(|| (id.to_string(), want))
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ticket::{Kind, Status};

    fn t(id: &str, size: Size, p: Option<Priority>) -> Ticket {
        let mut t = Ticket::new(id, id, Kind::Task, Status::Todo);
        t.meta.size = Some(size);
        t.meta.priority = p;
        t
    }

    fn p(value: u8, risk: u8, confidence: f32) -> Priority {
        Priority { value, risk, confidence, ..DEFAULT }
    }

    #[test]
    fn score_math_and_floors() {
        let cfg = PriorityConfig::default();
        let s = score(&t("T-1", Size::S, Some(p(4, 3, 0.8))), &cfg);
        assert!((s.score - 4.0 * 0.8 * 1.75 / 2.0).abs() < 1e-4, "{s:?}");
        assert!(s.reason.ends_with("= 2.80"), "{}", s.reason);

        let mut bug = p(2, 0, 1.0);
        bug.class = Some(PriorityClass::Bug);
        let s = score(&t("T-2", Size::XS, Some(bug)), &cfg);
        assert!((s.score - 2.0 * 1.75).abs() < 1e-4);
        assert!(s.reason.contains("bug: risk raised to 3"));

        let s = score(&t("T-3", Size::M, None), &cfg);
        assert!(s.reason.contains("defaults"));
    }

    #[test]
    fn goal_links_rank_above_equal_tickets_and_earlier_goals_higher() {
        let cfg = PriorityConfig::default();
        let with = |id: &str, goal: Option<&str>| {
            let mut x = t(id, Size::M, Some(p(3, 1, 0.5)));
            x.meta.goal = goal.map(String::from);
            x
        };
        let (none, g3, g1, junk) =
            (with("T-0", None), with("T-1", Some("G3")), with("T-2", Some("G1")), with("T-3", Some("goal")));
        assert!(goal_alignment("G1") > goal_alignment("G2") && goal_alignment("G4") > goal_alignment("G5"));
        assert_eq!(goal_alignment("G5"), goal_alignment("G12"), "late goals share the floor");
        let mut v = [&none, &g3, &junk, &g1];
        v.sort_by(|a, b| order(a, b, &cfg));
        let ids: Vec<_> = v.iter().map(|t| t.id()).collect();
        assert_eq!(ids, ["T-2", "T-1", "T-3", "T-0"]);
        assert!(score(&g1, &cfg).reason.contains("for goal G1"), "{}", score(&g1, &cfg).reason);
        assert!(!score(&none, &cfg).reason.contains("goal"));
        // A manual rank still wins over the goal boost.
        let mut pinned = with("T-9", None);
        pinned.meta.priority.as_mut().unwrap().rank_override = Some(1);
        let mut v = [&g1, &pinned];
        v.sort_by(|a, b| order(a, b, &cfg));
        assert_eq!(v[0].id(), "T-9");
    }

    #[test]
    fn manual_rank_then_score_then_id() {
        let cfg = PriorityConfig::default();
        let low = t("T-1", Size::L, Some(p(1, 0, 0.5)));
        let high = t("T-2", Size::XS, Some(p(5, 2, 1.0)));
        let mut pinned = t("T-3", Size::L, Some(p(1, 0, 0.1)));
        pinned.meta.priority.as_mut().unwrap().rank_override = Some(1);
        let same = t("T-0", Size::L, Some(p(1, 0, 0.5)));
        let mut v = [&low, &high, &pinned, &same];
        v.sort_by(|a, b| order(a, b, &cfg));
        let ids: Vec<_> = v.iter().map(|t| t.id()).collect();
        assert_eq!(ids, ["T-3", "T-2", "T-0", "T-1"]);
    }

    #[test]
    fn rerank_pins_up_to_the_moved_card() {
        let a = t("A", Size::M, None);
        let b = t("B", Size::M, None);
        let c = t("C", Size::M, None);
        let col = [&a, &b, &c];
        // C dropped onto A goes before it: only C needs pinning.
        assert_eq!(rerank(&col, "C", Some("A")), vec![("C".to_string(), Some(1))]);
        // A dragged to the end: B, C, A all pinned.
        assert_eq!(rerank(&col, "A", None), vec![("B".into(), Some(1)), ("C".into(), Some(2)), ("A".into(), Some(3))]);
        // Already pinned cards after the moved one are unpinned.
        let mut b2 = b.clone();
        b2.meta.priority = Some(Priority { rank_override: Some(2), ..DEFAULT });
        assert_eq!(rerank(&[&a, &b2, &c], "C", Some("A")), vec![("C".into(), Some(1)), ("B".into(), None)]);
    }
}
