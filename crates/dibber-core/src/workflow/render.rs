//! Markdown presentation for ticket sections.
//!
//! State transitions live in `workflow.rs`. This module only formats text.

use anyhow::Result;

use super::{Feedback, ReviewComment, Severity, SpecProposal};
use crate::ticket::{LeadStatus, Ticket, sections};

/// The Follow-ups section, rendered from the leads in the frontmatter.
pub fn render_follow_ups(t: &mut Ticket) {
    if t.meta.follow_ups.is_empty() {
        return;
    }
    let lines: Vec<String> = t
        .meta
        .follow_ups
        .iter()
        .map(|l| {
            let state = match l.status {
                LeadStatus::Open => "Not on the backlog yet.".to_string(),
                LeadStatus::Proposed => format!("Proposed as {}.", l.resolution),
                LeadStatus::Skipped => format!("Skipped: {}", l.resolution),
            };
            format!("- **{}** {} {state}", l.id, l.line())
        })
        .collect();
    t.set_section(sections::FOLLOW_UPS, lines.join("\n"));
}

/// Your review as a Review log block. With `blocking`, every comment (and
/// the note, if any) is an open item `P1`... for the coder; returns their ids.
pub fn render_human_review(
    heading: &str,
    comments: &[ReviewComment],
    note: &str,
    blocking: bool,
) -> (String, Vec<String>) {
    let mut block = format!("**{heading}**\n");
    let mut open = vec![];
    let mut item = |at: String, body: &str, block: &mut String| {
        let tag = if blocking {
            open.push(format!("P{}", open.len() + 1));
            format!("**{}** [BLOCKING] ", open.last().unwrap())
        } else {
            String::new()
        };
        block.push_str(&format!("- {tag}{at}{}\n", body.trim()));
    };
    if !note.trim().is_empty() {
        if blocking {
            item(String::new(), note, &mut block);
        } else {
            block.push_str(&format!("\n{}\n\n", note.trim()));
        }
    }
    for c in comments.iter().filter(|c| !c.body.trim().is_empty()) {
        item(format!("{} ", c.place()), &c.body, &mut block);
    }
    (block, open)
}

/// A review round for the Review log. Blocking items are numbered `B1`...
/// so the coder can answer each; their ids are returned.
pub(super) fn render_feedback(round: u32, feedback: &[Feedback]) -> (String, Vec<String>) {
    let mut block = format!("**Round {round}: changes requested**\n");
    let mut open = vec![];
    for f in feedback {
        let tag = match f.severity {
            Severity::Blocking => {
                open.push(format!("B{}", open.len() + 1));
                format!("**{}** [BLOCKING]", open.last().unwrap())
            }
            Severity::Suggestion => "[suggestion]".to_string(),
        };
        let at = match (&f.file, f.line) {
            (Some(p), Some(l)) => format!(" `{p}:{l}`"),
            (Some(p), None) => format!(" `{p}`"),
            _ => String::new(),
        };
        let mut item = format!("- {tag}{at}");
        if !f.scenario.trim().is_empty() {
            item.push_str(&format!(" (scenario: {})", f.scenario.trim()));
        }
        if f.failure.trim().is_empty() {
            item.push_str(&format!(" {}\n", f.note.trim()));
        } else {
            item.push_str(&format!(" {}\n", f.failure.trim()));
            if !f.evidence.trim().is_empty() {
                item.push_str(&format!("  - Evidence: {}\n", f.evidence.trim()));
            }
            item.push_str(&format!("  - Fix: {}\n", f.note.trim()));
        }
        block.push_str(&item);
    }
    (block, open)
}

pub(super) fn render_proposal(p: &SpecProposal) -> Result<String> {
    let mut md = String::new();
    if p.tickets.is_empty() {
        md.push_str("No tickets: nothing is left to build. Approving closes this request as done.\n");
    }
    for (i, d) in p.tickets.iter().enumerate() {
        let deps = if d.depends_on.is_empty() {
            String::new()
        } else {
            format!(" (after #{})", d.depends_on.iter().map(|n| n.to_string()).collect::<Vec<_>>().join(", #"))
        };
        md.push_str(&format!("{i}. **{}** [{:?}]{deps}: {}\n", d.title, d.size, d.goal));
        if let Some(why) = d.why_not_split.as_deref().filter(|w| !w.trim().is_empty()) {
            md.push_str(&format!("   Not split because: {why}\n"));
        }
    }
    // Machine-readable copy so approval can create exactly these tickets.
    md.push_str("\n```json\n");
    md.push_str(&serde_json::to_string_pretty(&p.tickets)?);
    md.push_str("\n```");
    Ok(md)
}

/// The follow-up request a reply files: your words, the original and the
/// scenarios that failed, so the refiner starts from what you saw.
pub fn follow_up_text(original: &Ticket, reply: &str) -> String {
    let mut text = format!(
        "{}\n\nThis follows up {} \"{}\": its tickets are done, but you said it didn't work out. \
         Its spec, conversation and walkthrough are in `.dibber/tickets/{}-*.md`.",
        reply.trim(),
        original.id(),
        original.meta.title,
        original.id()
    );
    if let Some(d) = original.meta.walkthrough.as_ref().filter(|d| !d.failed.is_empty()) {
        text.push_str("\n\nScenarios that failed in the walkthrough:\n");
        for f in &d.failed {
            text.push_str(&format!("- {f}\n"));
        }
    }
    text
}
