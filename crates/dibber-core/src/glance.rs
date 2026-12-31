//! A ticket at a glance: who has it and one plain sentence about where it
//! stands. The ticket panel's header and the board's cards show this, so the
//! PM can tell what is going on without reading the ticket.

use crate::ticket::{Kind, Status, Ticket};
use crate::workflow::{Role, claim_for};

/// Who has the ticket right now.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Who {
    /// An agent works on it, or will pick it up next.
    Agent(Role),
    /// It waits for the PM.
    You,
    /// Dibber itself (merging, waiting on its tickets).
    Dibber,
    /// Nobody: backlog, done, dismissed.
    Nobody,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Glance {
    pub who: Who,
    /// True while an agent is running on it this moment.
    pub working: bool,
    /// One sentence, e.g. "The coder is building it".
    pub headline: String,
}

/// "Coder", "Docs gardener".
pub fn role_name(role: Role) -> String {
    let s = role.as_str().replace('_', " ");
    let mut c = s.chars();
    c.next().map_or(String::new(), |f| f.to_uppercase().chain(c).collect())
}

/// What a running agent is doing to the ticket.
fn doing(role: Role) -> &'static str {
    match role {
        Role::Refiner => "is writing the spec",
        Role::Coder => "is building it",
        Role::Reviewer => "is reviewing the change",
        Role::Tester => "is trying the finished request",
        Role::Artist => "is making the images",
        _ => "is working on it",
    }
}

/// `running`: the role of the agent running on the ticket now, if any.
/// `kids`: (done, total) tickets of an epic.
pub fn glance(t: &Ticket, running: Option<Role>, kids: (usize, usize)) -> Glance {
    use Status::*;
    if let Some(role) = running {
        return Glance {
            who: Who::Agent(role),
            working: true,
            headline: format!("The {} {}", role.as_str(), doing(role)),
        };
    }
    let agent =
        |role: Role, headline: &str| Glance { who: Who::Agent(role), working: false, headline: headline.into() };
    let you = |headline: String| Glance { who: Who::You, working: false, headline };
    let other = |who: Who, headline: String| Glance { who, working: false, headline };
    match t.meta.status {
        Intake | Refining => agent(Role::Refiner, "Next for the refiner"),
        AwaitingUser => {
            let n = t.meta.questions.len();
            you(match n {
                0 => "Waiting on you: the refiner has questions".into(),
                1 => "Waiting on you: 1 question".into(),
                n => format!("Waiting on you: {n} questions"),
            })
        }
        SpecReview => you("Waiting on you: approve the spec".into()),
        FannedOut => {
            let (done, total) = kids;
            other(Who::Dibber, format!("In progress: {done} of {total} tickets done"))
        }
        Acceptance if t.meta.walkthrough.is_some() => you("Waiting on you: did the request work?".into()),
        Acceptance => agent(Role::Tester, "Next: a walkthrough of the finished request"),
        Todo | InProgress | ChangesRequested if t.meta.kind == Kind::Asset => {
            agent(Role::Artist, "Next: images are made in one batch")
        }
        Review | InReview if t.meta.kind == Kind::Asset => agent(Role::Reviewer, "Next: a look at the images"),
        Todo | InProgress => agent(Role::Coder, "Next for the coder"),
        ChangesRequested => agent(Role::Coder, "Back to the coder for changes"),
        Review | InReview => agent(Role::Reviewer, "Next for the reviewer"),
        MergeReview => you("Waiting on you: approve the merge".into()),
        Merging if t.meta.pr.is_some() => other(Who::Dibber, "Waiting for its pull request to merge".into()),
        Merging => other(Who::Dibber, "Merging".into()),
        NeedsHuman => you("Stuck: an agent needs your decision".into()),
        Backlog if t.meta.setup.is_some() || t.meta.trust.is_some() => you("Waiting on you: review this".into()),
        Backlog if t.meta.kind == Kind::Proposal => other(Who::Nobody, "An idea in the backlog".into()),
        Backlog => other(Who::Nobody, "In the backlog".into()),
        Done => other(Who::Nobody, format!("Done {}", t.meta.updated.with_timezone(&chrono::Local).format("%b %-d"))),
        Dismissed => other(Who::Nobody, "Dismissed".into()),
    }
}

/// The role that picks a queued ticket up, if any (for an avatar).
pub fn next_role(t: &Ticket) -> Option<Role> {
    claim_for(t).map(|(r, _)| r)
}

/// One turn of a ticket's Conversation or Escalations section: who spoke
/// (`You`, `Dibber asks`, `Coder`...) and what they said, as markdown. Text
/// before the first `**Name:**` has no speaker.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Turn {
    pub speaker: Option<String>,
    pub text: String,
}

/// Split a section written as `**Name:** text` blocks into turns.
pub fn turns(body: &str) -> Vec<Turn> {
    let mut out: Vec<Turn> = vec![];
    for line in body.lines() {
        let speaker = line
            .strip_prefix("**")
            .and_then(|rest| rest.split_once(":**"))
            .filter(|(name, _)| !name.is_empty() && name.len() <= 40 && !name.contains('*'));
        match speaker {
            Some((name, rest)) => {
                out.push(Turn { speaker: Some(name.trim().to_string()), text: rest.trim().to_string() })
            }
            None => match out.last_mut() {
                Some(t) => {
                    if !t.text.is_empty() || !line.trim().is_empty() {
                        t.text.push('\n');
                        t.text.push_str(line);
                    }
                }
                None if line.trim().is_empty() => {}
                None => out.push(Turn { speaker: None, text: line.to_string() }),
            },
        }
    }
    for t in &mut out {
        t.text = t.text.trim().to_string();
    }
    out.retain(|t| t.speaker.is_some() || !t.text.is_empty());
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::escalation::Question;

    fn ticket(status: Status) -> Ticket {
        Ticket::new("T-001", "Upvotes", Kind::Task, status)
    }

    #[test]
    fn a_running_agent_says_what_it_does() {
        let g = glance(&ticket(Status::InProgress), Some(Role::Coder), (0, 0));
        assert_eq!(
            g,
            Glance { who: Who::Agent(Role::Coder), working: true, headline: "The coder is building it".into() }
        );
    }

    #[test]
    fn questions_are_counted_for_you() {
        let mut t = ticket(Status::AwaitingUser);
        let q = Question { question: "Which stack?".into(), why: String::new(), options: vec![] };
        t.meta.questions = vec![q.clone(), q];
        let g = glance(&t, None, (0, 0));
        assert_eq!((g.who, g.headline.as_str()), (Who::You, "Waiting on you: 2 questions"));
    }

    #[test]
    fn an_epic_reports_its_tickets() {
        let g = glance(&ticket(Status::FannedOut), None, (3, 8));
        assert_eq!((g.who, g.headline.as_str()), (Who::Dibber, "In progress: 3 of 8 tickets done"));
    }

    #[test]
    fn conversation_splits_into_turns() {
        let body = "**Dibber asks:**\n1. Which stack?\n   Options: Vite / Next\n\n**You:** Vite, please\n\n**Refiner:** Noted.";
        let t = turns(body);
        assert_eq!(t.len(), 3);
        let first =
            Turn { speaker: Some("Dibber asks".into()), text: "1. Which stack?\n   Options: Vite / Next".into() };
        assert_eq!(t[0], first);
        assert_eq!(t[1], Turn { speaker: Some("You".into()), text: "Vite, please".into() });
        assert_eq!(t[2].speaker.as_deref(), Some("Refiner"));
        // Bold text that isn't a speaker stays in the turn.
        assert_eq!(turns("**Note** this")[0], Turn { speaker: None, text: "**Note** this".into() });
    }

    #[test]
    fn queued_work_names_who_is_next() {
        assert_eq!(glance(&ticket(Status::Todo), None, (0, 0)).who, Who::Agent(Role::Coder));
        assert_eq!(glance(&ticket(Status::Review), None, (0, 0)).headline, "Next for the reviewer");
        assert_eq!(role_name(Role::DocsGardener), "Docs gardener");
    }
}
