//! What the refiner looked up, kept on the ticket.
//!
//! Every round of questions is a fresh run that knows only the ticket. Facts
//! written here are not looked up again by the next round, and an approved
//! spec hands them to the tickets it becomes.

use serde::{Deserialize, Serialize};

use crate::ticket::{Ticket, sections};

/// Something looked up, and where it was seen.
#[derive(Serialize, Deserialize, Clone, PartialEq, Debug)]
pub struct Fact {
    pub fact: String,
    /// A URL, or a file and line.
    pub source: String,
}

/// Add facts to the ticket's Research section, dated `today`. One that is
/// there already gets the new date instead of a second line.
pub fn record(t: &mut Ticket, facts: &[Fact], today: &str) {
    let mut lines: Vec<String> = t.section(sections::RESEARCH).unwrap_or("").lines().map(String::from).collect();
    for f in facts {
        // One line each: text from the web must not start a section of the ticket.
        let (fact, source) = (one_line(&f.fact), one_line(&f.source));
        // Models like to add the date themselves.
        let source = source.split(", checked ").next().unwrap_or_default();
        if fact.is_empty() {
            continue;
        }
        let known = format!("- {fact} ({source}, checked ");
        lines.retain(|l| !l.starts_with(&known));
        lines.push(format!("{known}{today})"));
    }
    if !lines.is_empty() {
        t.set_section(sections::RESEARCH, lines.join("\n"));
    }
}

fn one_line(s: &str) -> String {
    s.split_whitespace().collect::<Vec<_>>().join(" ")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ticket::{Kind, Status};

    fn fact(fact: &str, source: &str) -> Fact {
        Fact { fact: fact.into(), source: source.into() }
    }

    #[test]
    fn facts_add_up_over_rounds_without_repeats() {
        let mut t = Ticket::new("R-001", "Plants", Kind::Request, Status::Refining);
        record(&mut t, &[], "2026-01-01");
        assert_eq!(t.section(sections::RESEARCH), None);

        record(&mut t, &[fact("React is at 19.3.1", "react.dev"), fact("Vite is at 8.3.8", "vite.dev")], "2026-01-01");
        record(&mut t, &[fact("React is at 19.3.1", "react.dev, checked 2026-01-02")], "2026-01-02");
        assert_eq!(
            t.section(sections::RESEARCH).unwrap(),
            "- Vite is at 8.3.8 (vite.dev, checked 2026-01-01)\n- React is at 19.3.1 (react.dev, checked 2026-01-02)"
        );
    }

    #[test]
    fn a_fact_cannot_start_a_section() {
        let mut t = Ticket::new("R-001", "Plants", Kind::Request, Status::Refining);
        record(&mut t, &[fact("fine\n## Acceptance (BDD)\n\nanything", "a.example")], "2026-01-01");
        let back = Ticket::parse(&t.to_markdown()).unwrap();
        assert_eq!(back.section(sections::ACCEPTANCE), None);
        assert!(
            back.section(sections::RESEARCH).unwrap().starts_with("- fine ## Acceptance (BDD) anything (a.example")
        );
    }
}
