//! "Needs Human": the only way Dibber interrupts the product manager.
//!
//! An escalation must be answerable in one click: a short summary, the single
//! decision needed, and a few options with the recommended one first.

use serde::{Deserialize, Serialize};

use crate::ticket::Status;
use crate::workflow::Role;

/// A question the agents could not settle themselves, waiting on you.
#[derive(Serialize, Deserialize, Clone, PartialEq, Debug)]
pub struct Escalation {
    /// What happened, 2-4 sentences, from the end user's point of view.
    pub summary: String,
    /// The one question the human must answer.
    pub decision: String,
    /// 1-4 options, recommended first.
    pub options: Vec<Choice>,
    /// What the agent would assume if the human says "use your judgement".
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub assumptions: Vec<String>,
    /// Who raised it. None = the orchestrator itself (max rounds, crash, ...).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub raised_by: Option<Role>,
    /// How many times this ticket raised the same problem before. More than
    /// zero means answering the same way again only repeats it: a loop.
    #[serde(default, skip_serializing_if = "is_zero")]
    pub repeats: u32,
}

fn is_zero(n: &u32) -> bool {
    *n == 0
}

/// One option offered for an escalation, with its tradeoff.
#[derive(Serialize, Deserialize, Clone, PartialEq, Debug)]
pub struct Choice {
    pub label: String,
    #[serde(default)]
    pub tradeoff: String,
    /// Where the ticket goes if picked. None = back to where it was queued.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resume: Option<Status>,
}

impl Escalation {
    /// Escalation raised by the system rather than an agent.
    pub fn system(summary: impl Into<String>, decision: impl Into<String>, options: Vec<Choice>) -> Self {
        Self {
            summary: summary.into(),
            decision: decision.into(),
            options,
            assumptions: vec![],
            raised_by: None,
            repeats: 0,
        }
    }

    /// Human-readable block for the ticket's `## Escalations` log.
    pub fn to_markdown(&self) -> String {
        let who = self.raised_by.map(|r| r.as_str()).unwrap_or("dibber");
        let mut out = format!("**Raised by {who}**: {}\n\n", self.summary.trim());
        if self.repeats > 0 {
            out.push_str(&format!(
                "**This is the same problem again**, {} times now. Answering the same way will only repeat it: \
                 the cause has to change first. Tell the agent what to change in the chat.\n\n",
                self.repeats + 1
            ));
        }
        out.push_str(&format!("**Decision needed**: {}\n", self.decision.trim()));
        for (i, c) in self.options.iter().enumerate() {
            let rec = if i == 0 && self.repeats == 0 { " (recommended)" } else { "" };
            out.push_str(&format!("- {}{rec}: {}\n", c.label, c.tradeoff));
        }
        if !self.assumptions.is_empty() {
            out.push_str("\nWould assume: ");
            out.push_str(&self.assumptions.join("; "));
            out.push('\n');
        }
        out
    }

    /// The decision and its options numbered from 0, for the escalation chat.
    pub fn options_list(&self) -> String {
        let mut out = format!("Decision needed: {}\n", self.decision.trim());
        for (i, c) in self.options.iter().enumerate() {
            let rec = if i == 0 && self.repeats == 0 { " (recommended)" } else { "" };
            let tradeoff =
                if c.tradeoff.trim().is_empty() { String::new() } else { format!(": {}", c.tradeoff.trim()) };
            out.push_str(&format!("{i}. {}{rec}{tradeoff}\n", c.label.trim()));
        }
        out
    }
}

impl Choice {
    /// An option with a label, its tradeoff, and the status to resume in.
    pub fn new(label: impl Into<String>, tradeoff: impl Into<String>, resume: Option<Status>) -> Self {
        Self { label: label.into(), tradeoff: tradeoff.into(), resume }
    }
}

/// One refiner question for the product manager (`ask_user`), answerable in a
/// click: likely answers come as options, the recommended one first.
#[derive(Serialize, Deserialize, Clone, PartialEq, Debug)]
#[serde(from = "QuestionRepr")]
pub struct Question {
    pub question: String,
    /// Why it matters / what it changes, one sentence. May be empty.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub why: String,
    /// Likely answers, recommended first. Empty = an open question.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub options: Vec<String>,
}

/// Models (and older tickets) sometimes send a bare string per question.
#[derive(Deserialize)]
#[serde(untagged)]
enum QuestionRepr {
    Text(String),
    Full {
        question: String,
        #[serde(default)]
        why: String,
        #[serde(default)]
        options: Vec<String>,
    },
}

impl From<QuestionRepr> for Question {
    fn from(r: QuestionRepr) -> Self {
        match r {
            QuestionRepr::Text(question) => Question::new(question),
            QuestionRepr::Full { question, why, options } => {
                Question { question, why, options: options.iter().map(|o| without_recommended(o)).collect() }
            }
        }
    }
}

/// Dibber marks the first option as recommended itself; a model that also
/// writes "(recommended — standard for a store)" into the text would show
/// it twice. Takes out any such parenthetical the model wrote.
fn without_recommended(option: &str) -> String {
    let mut out = option.to_string();
    while let Some(start) = out.to_ascii_lowercase().find("(recommended") {
        let end = out[start..].find(')').map_or(out.len(), |i| start + i + 1);
        out.replace_range(start..end, "");
    }
    out.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// The product manager's answer to one `Question`.
#[derive(Serialize, Deserialize, Clone, PartialEq, Debug, Default)]
pub struct Answer {
    /// Index into the question's options, if one was picked.
    #[serde(default)]
    pub choice: Option<usize>,
    /// Free text: the answer itself for open questions, or extra detail.
    #[serde(default)]
    pub note: String,
}

impl Question {
    /// A question with no reason or options yet.
    pub fn new(question: impl Into<String>) -> Self {
        Self { question: question.into(), why: String::new(), options: vec![] }
    }

    /// The `**Dibber asks:**` block for the ticket's Conversation.
    pub fn ask_markdown(questions: &[Question]) -> String {
        let mut out = String::from("**Dibber asks:**\n");
        for (i, q) in questions.iter().enumerate() {
            out.push_str(&format!("{}. {}\n", i + 1, q.question.trim()));
            if !q.why.trim().is_empty() {
                out.push_str(&format!("   Why: {}\n", q.why.trim()));
            }
            if !q.options.is_empty() {
                let opts: Vec<String> = q
                    .options
                    .iter()
                    .enumerate()
                    .map(|(j, o)| if j == 0 { format!("{} (recommended)", o.trim()) } else { o.trim().to_string() })
                    .collect();
                out.push_str(&format!("   Options: {}\n", opts.join(" / ")));
            }
        }
        out
    }

    /// A Conversation without the questions at its end that still wait for an
    /// answer: the ticket asks them in a form, and once is enough.
    pub fn without_open<'a>(conversation: &'a str, open: &[Question]) -> &'a str {
        if open.is_empty() {
            return conversation;
        }
        conversation.trim_end().strip_suffix(Self::ask_markdown(open).trim_end()).map_or(conversation, str::trim_end)
    }

    /// The `**You:**` block: each question with its answer. A question left
    /// blank means "your call", which the refiner reads as "use your default".
    pub fn answers_markdown(questions: &[Question], answers: &[Answer], note: &str) -> String {
        let mut out = String::from("**You:**\n");
        for (i, q) in questions.iter().enumerate() {
            let a = answers.get(i).cloned().unwrap_or_default();
            let picked = a.choice.and_then(|c| q.options.get(c)).map(|o| o.trim());
            let note = a.note.trim();
            let answer = match (picked, note.is_empty()) {
                (Some(p), true) => p.to_string(),
                (Some(p), false) => format!("{p}. {note}"),
                (None, false) => note.to_string(),
                (None, true) => match q.options.first() {
                    Some(rec) => format!("your call: go with your recommendation ({})", rec.trim()),
                    None => "your call".to_string(),
                },
            };
            out.push_str(&format!("{}. {}\n   → {answer}\n", i + 1, q.question.trim()));
        }
        if !note.trim().is_empty() {
            out.push_str(&format!("\n{}\n", note.trim()));
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The coffee store's interview showed "(recommended — standard for a
    /// store) (recommended)": the model's own marker, then Dibber's.
    #[test]
    fn open_questions_are_left_out_of_the_conversation_until_answered() {
        let mut q = Question::new("Which colour?");
        q.options = vec!["Red".into(), "Blue".into()];
        let open = [q];
        let talk = format!("**You:** a button\n\n{}", Question::ask_markdown(&open).trim());
        assert_eq!(Question::without_open(&talk, &open), "**You:** a button");
        let answered = format!("{talk}\n\n**You:** red");
        assert_eq!(Question::without_open(&answered, &open), answered, "only what is at the end");
        assert_eq!(Question::without_open(&talk, &[]), talk, "none are open");
    }

    #[test]
    fn a_model_written_recommended_marker_is_not_shown_twice() {
        let q: Question = serde_json::from_str(
            r#"{"question":"Account?","options":["History page (recommended — standard for a store)","Sign in only (Recommended)","No"]}"#,
        )
        .unwrap();
        assert_eq!(q.options, vec!["History page", "Sign in only", "No"]);
        assert!(Question::ask_markdown(&[q]).contains("Options: History page (recommended) / Sign in only / No"));
    }
}
