//! Terminal tools: calling one ends the agent run with an `Outcome`.
//!
//! The tool name *is* the `Outcome` variant tag (`ask_user`, `approve`, ...),
//! so the model's arguments deserialize straight into `workflow::Outcome`.
//! If the arguments don't fit, the error goes back to the model to fix.

use anyhow::{Context, Result};
use serde_json::{Value, json};

use super::{Tool, ToolCtx, ToolResult};
use crate::ticket::Size;
use crate::workflow::{Feedback, Outcome, Severity};

/// A tool that ends the agent's run with a particular outcome.
pub struct Finish {
    name: &'static str,
    description: &'static str,
    parameters: Value,
}

impl Tool for Finish {
    fn name(&self) -> &str {
        self.name
    }
    fn description(&self) -> &str {
        self.description
    }
    fn parameters(&self) -> Value {
        self.parameters.clone()
    }
    fn is_terminal(&self) -> bool {
        true
    }
    fn run(&self, mut args: Value, ctx: &ToolCtx) -> Result<ToolResult> {
        let obj = args.as_object_mut().context("arguments must be a JSON object")?;
        // A later run sees only the ticket: what this one read has to end up there.
        let takes_research = self.parameters["properties"].get("research").is_some();
        let pages = ctx.web.sources();
        if takes_research && !obj.contains_key("research") && !pages.is_empty() {
            anyhow::bail!(
                "you read web pages this run but gave no `research`: {}. Call {} again with the facts worth \
                 keeping, each with its source, or an empty list if nothing was",
                pages.join(", "),
                self.name
            );
        }
        obj.insert("type".into(), json!(self.name));
        let mut outcome: Outcome = serde_json::from_value(args)
            .with_context(|| format!("invalid arguments for {}; check the schema and call it again", self.name))?;
        check(&mut outcome, ctx)?;
        Ok(ToolResult::Finish(outcome))
    }
}

/// A goal id the model cited, upper-cased, or an error naming the valid ones.
/// With no goals in product.md there is nothing to cite, so an id is dropped
/// rather than refused: models fill the field anyway, and a refusal costs a
/// whole turn and a resent proposal.
fn check_goal(cited: &mut Option<String>, ctx: &ToolCtx, what: &str) -> Result<()> {
    *cited = cited.as_deref().map(crate::product::normalize_id).filter(|g| !g.is_empty());
    if ctx.goals.is_empty() {
        *cited = None;
        return Ok(());
    }
    let Some(id) = cited else { return Ok(()) };
    if !ctx.goals.contains(id) {
        anyhow::bail!(
            "{what}: `goal_id` {id} is not a goal in .dibber/product.md. The goals are: {}",
            ctx.goals.join(", ")
        );
    }
    Ok(())
}

/// Rules the schema can't express. A failure goes back to the model to fix.
fn check(outcome: &mut Outcome, ctx: &ToolCtx) -> Result<()> {
    if let Outcome::ProposeTickets { proposals, .. } = outcome {
        for p in proposals.iter_mut() {
            let what = format!("proposal '{}'", p.title);
            check_goal(&mut p.goal_id, ctx, &what)?;
            // A bug or security fix is worth fixing without serving a goal.
            if ctx.goal_required && !ctx.goals.is_empty() && p.goal_id.is_none() && p.class.is_none() {
                anyhow::bail!(
                    "{what} serves no goal. Set `goal_id` to one of {} (see Product in your instructions), or drop \
                     the idea. Only a bug or security fix (`class`) may have none",
                    ctx.goals.join(", ")
                );
            }
        }
    }
    if let Outcome::ProposeSpec(p) = outcome {
        for t in p.tickets.iter_mut() {
            check_goal(&mut t.goal_id, ctx, &format!("ticket '{}'", t.title))?;
        }
        for t in &p.tickets {
            let reason = t.why_not_split.as_deref().unwrap_or("").trim();
            if t.size == Size::L && reason.is_empty() {
                anyhow::bail!(
                    "ticket '{}' is size L: split it into S/M slices that each leave the product working, \
                     or give `why_not_split`",
                    t.title
                );
            }
            let n = scenario_count(&t.bdd);
            if n > MAX_TICKET_SCENARIOS {
                anyhow::bail!(
                    "ticket '{}' has {n} scenarios; a ticket carries at most {MAX_TICKET_SCENARIOS}. Split it into \
                     thinner slices that each leave the product working: one path or rule per ticket, the \
                     simplest case first, and variations, persistence and polish as later tickets that \
                     depend on it",
                    t.title
                );
            }
        }
    }
    if let Outcome::RequestChanges { feedback, .. } = outcome {
        check_findings(feedback)?;
    }
    if let Outcome::SubmitWalkthrough { scenarios, defects, .. } = outcome {
        crate::walkthrough::check(&ctx.walkthrough_scenarios, scenarios)?;
        if defects.len() > crate::walkthrough::MAX_DEFECTS {
            anyhow::bail!(
                "at most {} defects: keep the ones a user notices first, and join what has one cause",
                crate::walkthrough::MAX_DEFECTS
            );
        }
    }
    let follow_ups = match outcome {
        Outcome::SubmitForReview { follow_ups, .. }
        | Outcome::Approve { follow_ups, .. }
        | Outcome::RequestChanges { follow_ups, .. } => follow_ups.len(),
        _ => 0,
    };
    if follow_ups > MAX_FOLLOW_UPS {
        anyhow::bail!("at most {MAX_FOLLOW_UPS} follow_ups: keep the ones most worth the product manager's time");
    }
    Ok(())
}

/// Findings per severity in one review: precision over recall.
const MAX_FINDINGS: usize = 5;
const MAX_FOLLOW_UPS: usize = 5;

/// A blocking finding must be concrete and shown, not suspected.
fn check_findings(feedback: &[Feedback]) -> Result<()> {
    let blocking: Vec<&Feedback> = feedback.iter().filter(|f| f.severity == Severity::Blocking).collect();
    if blocking.is_empty() {
        anyhow::bail!(
            "request_changes needs at least one blocking item. If nothing blocks, call `approve` \
             and put your suggestions in its notes"
        );
    }
    if blocking.len() > MAX_FINDINGS || feedback.len() - blocking.len() > MAX_FINDINGS {
        anyhow::bail!(
            "at most {MAX_FINDINGS} blocking items and {MAX_FINDINGS} suggestions: keep the ones that matter most"
        );
    }
    for (i, f) in blocking.iter().enumerate() {
        let missing: Vec<&str> = [
            ("file", f.file.as_deref().unwrap_or("")),
            ("failure", f.failure.as_str()),
            ("evidence", f.evidence.as_str()),
        ]
        .into_iter()
        .filter(|(_, v)| v.trim().is_empty())
        .map(|(k, _)| k)
        .collect();
        if !missing.is_empty() {
            anyhow::bail!(
                "blocking item {} has no {}. A blocking item needs the file, the concrete failure and \
                 the evidence you saw (a command and its result, a check_page report, or the diff line). \
                 Verify it, or make it a suggestion",
                i + 1,
                missing.join(" or ")
            );
        }
    }
    Ok(())
}

/// Schema for out-of-scope notes that become leads for the dreamer.
fn follow_ups_schema(who: &str) -> Value {
    json!({"type":"array","description":format!("Optional, at most {MAX_FOLLOW_UPS}. Out of this ticket's scope: \
        bugs that were already there before this change, or improvements {who}. They go to the dreamer, \
        which proposes the worthwhile ones for the backlog. Don't list what this ticket should fix."),
        "items":{"type":"object","properties":{
            "kind":{"type":"string","enum":["bug","improvement"]},
            "title":{"type":"string","description":"Short, e.g. 'Best score resets when localStorage is full'"},
            "file":{"type":"string"},
            "line":{"type":"integer"},
            "note":{"type":"string","description":"What you saw and why it matters to the user"},
            "risk":{"type":"boolean","description":"Reviewers only: true if this concern about the change itself is not blocking but the product manager should look before it merges"}
        },"required":["kind","title"]}})
}

fn str_list(desc: &str) -> Value {
    json!({"type":"array","items":{"type":"string"},"description":desc})
}

/// Assumptions go to the project's ledger (`assumptions.rs`) for the product manager to confirm or reject.
fn assumed_schema(desc: &str) -> Value {
    json!({"type":"array","description":format!("{desc}. Only calls the product manager might want the other way (what users see or can do, scope, data kept, cost, naming); not how you built it, and not what was already decided. Usually none."),
        "items":{"type":"object","properties":{
            "text":{"type":"string","description":"The call you made, one sentence"},
            "one_way":{"type":"boolean","description":"true if it is costly to undo later (data shape, public API, deleting things)"}
        },"required":["text"]}})
}

/// Facts go to the ticket's Research section (`research.rs`) for later rounds, coders and reviewers.
fn research_schema() -> Value {
    json!({"type":"array","description":"Facts you looked up this run that a later round, the coder or the reviewer needs: versions, how a tool or API works, limits. They are kept in the ticket's Research section with today's date, so nobody looks them up again. Only new ones, not what Research already says. Empty when there are none",
        "items":{"type":"object","properties":{
            "fact":{"type":"string","description":"One sentence with the exact value, e.g. '<name> 4.2.1 is the current stable release and needs <runtime> 20 or newer'"},
            "source":{"type":"string","description":"The URL you read, or a file and line. No date: Dibber adds it"}
        },"required":["fact","source"]}})
}

/// The finish tool that asks you questions.
pub fn ask_user() -> Finish {
    Finish {
        name: "ask_user",
        description: "Ask the product manager questions you cannot answer from the code or ticket. \
                      Ends this run; you will be re-run with their answers in the ticket. \
                      Batch all open questions into one call. They answer each question by clicking an option, \
                      so give options wherever the likely answers are known.",
        parameters: json!({"type":"object","properties":{
            "questions":{"type":"array","description":"One entry per question, most important first","items":{"type":"object","properties":{
                "question":{"type":"string","description":"Specific, answerable in a click or a sentence"},
                "why":{"type":"string","description":"One sentence: what the answer changes"},
                "options":{"type":"array","items":{"type":"string"},"description":"2-4 short, distinct answers, your recommendation FIRST. Omit only for truly open questions"}
            },"required":["question"]}},
            "research": research_schema()
        },"required":["questions"]}),
    }
}

/// The finish tool that proposes a spec.
pub fn propose_spec() -> Finish {
    let draft = json!({"type":"object","properties":{
        "title":{"type":"string"},
        "user_story":{"type":"string","description":"As a <user>, I want <x>, so that <y>"},
        "goal":{"type":"string","description":"What 'done' looks like for the end user"},
        "bdd":{"type":"string","description":"The scenarios this ticket must satisfy. Markdown, one scenario per block: a 'Scenario: <name>' line, then GIVEN, WHEN, THEN (and AND) each on its own line"},
        "pointers":{"type":"string","description":"Relevant files, decisions, constraints: everything a fresh coder with no other context needs"},
        "depends_on":{"type":"array","items":{"type":"integer"},"description":"0-based indices of earlier tickets in this list that must be done first"},
        "size":{"type":"string","enum":["XS","S","M","L"],"description":"Compare with similar finished tickets; when torn between two sizes, pick the larger. L must be split if at all possible"},
        "why_not_split":{"type":"string","description":"Required for size L: why it can't be split into smaller slices"},
        "tier":{"type":"string","description":"Optional: 'strong' for unusually hard tickets"},
        "value":{"type":"integer","minimum":1,"maximum":5,"description":"User impact, 1-5"},
        "risk":{"type":"integer","minimum":0,"maximum":5,"description":"Risk/urgency if it waits, 0-5"},
        "confidence":{"type":"number","minimum":0,"maximum":1,"description":"How sure you are about value and size"},
        "class":{"type":"string","enum":["bug","security"],"description":"Only for fixing a bug or a security issue"},
        "goal_id":{"type":"string","description":"Optional: the product goal this serves (e.g. 'G2' from Product in your instructions), when it is obvious. Unknown ids are refused"}
    },"required":["title","user_story","goal","bdd","size"]});
    Finish {
        name: "propose_spec",
        description: "Submit the finished spec and its split into independent tickets for the product manager's approval. When nothing is left to build (it already shipped, or the ask is already true), submit an empty tickets list and say why in the scenarios: approving it closes the request as done. Ends this run.",
        parameters: json!({"type":"object","properties":{
            "user_story":{"type":"string"},
            "scenarios":{"type":"string","description":"All scenarios for the request. Markdown, one scenario per block: a 'Scenario: <name>' line, then GIVEN, WHEN, THEN (and AND) each on its own line"},
            "assumptions": assumed_schema("Calls you made instead of asking the product manager"),
            "research": research_schema(),
            "tickets":{"type":"array","items":draft}
        },"required":["user_story","scenarios","tickets"]}),
    }
}

/// The finish tool that submits a change for review.
pub fn submit_for_review() -> Finish {
    Finish {
        name: "submit_for_review",
        description: "Hand your finished work to the reviewer. Dibber re-runs the project's checks first: if one that passed before your change fails now, the submit is refused and you get the failure to fix. Ends this run.",
        parameters: json!({"type":"object","properties":{
            "work_log":{"type":"string","description":"What you changed and why. Then one line per scenario: scenario -> test or check that covers it -> result you saw this run. Then pre-existing check failures, if any, and anything you could not verify"},
            "assumptions": assumed_schema("Product decisions you made that the spec didn't settle"),
            "responses":{"type":"array","description":"Required on a fix round: one answer per blocking item (B1, B2..., or M1 for a branch that no longer merged) in the latest Review log round",
                "items":{"type":"object","properties":{
                    "item":{"type":"string","description":"e.g. 'B1'"},
                    "status":{"type":"string","enum":["fixed","disputed"]},
                    "evidence":{"type":"string","description":"fixed: what changed and the test or check result you saw this run. disputed: why it is not a problem, with evidence"}
                },"required":["item","status","evidence"]}},
            "follow_ups": follow_ups_schema("you noticed while working"),
            "screenshots":{"type":"array","description":"If the change is visible to users: the 1-3 pages that show it best. Dibber screenshots each one before (base branch) and after (your branch) for the reviewer and the product manager, each in a fresh browser with no cookies, so give the steps that sign in or fill a cart if the page needs them. A page that fails on your branch sends the submit back once. Omit for non-visual work. On a fix round, omit to re-take the pages named last time.",
                "items":{"type":"object","properties":{
                    "name":{"type":"string","description":"Short id, e.g. 'settings-page'"},
                    "target":{"type":"string","description":"Same as check_page's target, e.g. '/settings'"},
                    "steps":super::browser::steps_schema("Optional check_page steps to reach the state to show."),
                    "caption":{"type":"string","description":"What the product manager should look at"}
                },"required":["name","target"]}}
        },"required":["work_log"]}),
    }
}

/// The finish tool that approves a change.
pub fn approve() -> Finish {
    Finish {
        name: "approve",
        description: "Approve the work for merge: only when every scenario is met and verified (by a test or your own check) and nothing blocking remains. Ends this run.",
        parameters: json!({"type":"object","properties":{
            "notes":{"type":"string","description":"Review notes, including non-blocking suggestions about this change"},
            "summary":{"type":"string","description":"2-4 sentences for the ticket's Summary: what the end user can now do"},
            "follow_ups": follow_ups_schema("beyond this ticket")
        },"required":["notes","summary"]}),
    }
}

/// The finish tool that asks for changes.
pub fn request_changes() -> Finish {
    Finish {
        name: "request_changes",
        description: "Send the work back to the coder. Use only when at least one problem introduced by this change blocks the user outcome or a scenario, and you verified it. Ends this run.",
        parameters: json!({"type":"object","properties":{
            "feedback":{"type":"array","description":format!("At most {MAX_FINDINGS} blocking items and {MAX_FINDINGS} suggestions, most important first"),
                "items":{"type":"object","properties":{
                "severity":{"type":"string","enum":["blocking","suggestion"],"description":"blocking: introduced by this change, the author would fix it once shown, and you verified it. Everything else is a suggestion"},
                "file":{"type":"string"},
                "line":{"type":"integer","description":"New-file line number, from the numbered Diff"},
                "scenario":{"type":"string","description":"The acceptance scenario it breaks, or 'checks'"},
                "failure":{"type":"string","description":"Required for blocking: what goes wrong, concretely. Steps or input -> what the user sees"},
                "evidence":{"type":"string","description":"Required for blocking: what you ran or saw that shows it (command and result, check_page report, or the diff line)"},
                "note":{"type":"string","description":"The suggested fix"}
            },"required":["severity","note"]}},
            "follow_ups": follow_ups_schema("beyond this ticket")
        },"required":["feedback"]}),
    }
}

/// The finish tool that submits a walkthrough.
pub fn submit_walkthrough() -> Finish {
    Finish {
        name: "submit_walkthrough",
        description: "Report how each scenario of the request worked when you walked it on the merged base. \
                      Answer EVERY scenario in 'Scenarios to answer', once each; the call is refused until you do. \
                      Ends this run.",
        parameters: json!({"type":"object","properties":{
            "scenarios":{"type":"array","description":"One entry per scenario of the request","items":{"type":"object","properties":{
                "scenario":{"type":"string","description":"The scenario's name as listed, or its number"},
                "passed":{"type":"boolean","description":"true only if you saw it work this run"},
                "evidence":{"type":"string","description":"One or two sentences: what you ran or did and what you saw (a command and its result, a check_page report). For a failure: what the user sees instead"},
                "screenshot":{"type":"string","description":"Optional: the name of a check_page screenshot you took that shows it"}
            },"required":["scenario","passed","evidence"]}},
            "summary":{"type":"string","description":"2-4 sentences for the product manager: did the request work, and what to look at first if not"},
            "defects": crate::walkthrough::defects_schema("Everything a user would call broken or unfinished that you saw this run. Not things you couldn't check. Empty when there is nothing")
        },"required":["scenarios","summary","defects"]}),
    }
}

/// The finish tool that proposes backlog tickets.
pub fn propose_tickets() -> Finish {
    let proposal = json!({"type":"object","properties":{
        "title":{"type":"string"},
        "user_story":{"type":"string","description":"As a <user>, I want <x>, so that <y>"},
        "rationale":{"type":"string","description":"Why this matters to the end user, in 1-3 sentences"},
        "evidence": str_list("Where you saw it, e.g. 'src/app.rs:42: unwrap on user input'"),
        "bdd":{"type":"string","description":"Optional draft scenarios: 'Scenario: <name>' then GIVEN/WHEN/THEN lines"},
        "size":{"type":"string","enum":["XS","S","M","L"]},
        "value":{"type":"integer","minimum":1,"maximum":5,"description":"User impact, 1-5"},
        "risk":{"type":"integer","minimum":0,"maximum":5,"description":"Risk/urgency, 0-5 (bugs and security score high)"},
        "confidence":{"type":"number","minimum":0,"maximum":1,"description":"How sure you are about value and effort"},
        "leads": str_list("The leads this takes up, e.g. 'T-002/F1' (several, if they are one piece of work)"),
        "class":{"type":"string","enum":["bug","security"],"description":"Only for fixing a bug or a security issue"},
        "goal_id":{"type":"string","description":"The product goal this serves, e.g. 'G2' (see Product in your instructions). Required when the product file lists goals, except for a bug or security fix"}
    },"required":["title","user_story","rationale","size","value","risk","confidence"]});
    Finish {
        name: "propose_tickets",
        description: "Finish this ceremony: put your proposals (possibly none) in the backlog for the product manager. Ends this run.",
        parameters: json!({"type":"object","properties":{
            "proposals":{"type":"array","items":proposal},
            "notes":{"type":"string","description":"What you looked at, and why you proposed these (or nothing)"},
            "skipped_leads":{"type":"array","description":"Leads you checked and judged not worth a ticket (already fixed, not real, too minor). Leads you neither propose nor skip stay for a later run",
                "items":{"type":"object","properties":{
                    "lead":{"type":"string","description":"e.g. 'T-002/F1'"},
                    "reason":{"type":"string"}
                },"required":["lead","reason"]}}
        },"required":["proposals","notes"]}),
    }
}

/// The finish tool that escalates to you.
pub fn escalate() -> Finish {
    Finish {
        name: "escalate",
        description: "Ask the product manager for a decision. ONLY for something that cannot be determined from the code, the ticket or the end-user goal, or a critical/irreversible choice. Otherwise make a reasonable assumption and record it. Ends this run.",
        parameters: json!({"type":"object","properties":{
            "summary":{"type":"string","description":"2-4 sentences: what happened, from the end user's perspective. Lead with what is blocked"},
            "decision":{"type":"string","description":"The single question to answer, answerable at a glance"},
            "options":{"type":"array","items":{"type":"object","properties":{
                "label":{"type":"string"},"tradeoff":{"type":"string"}
            },"required":["label"]},"description":"1-4 options, your recommendation FIRST"},
            "assumptions": str_list("What you would assume if told 'use your judgement'")
        },"required":["summary","decision","options"]}),
    }
}

/// The finish tool that replies in an escalation chat.
pub fn reply() -> Finish {
    Finish {
        name: "reply",
        description: "Answer the product manager in the escalation chat, or ask them one follow-up question. \
                      The decision stays with them. Ends this run; you run again when they write back.",
        parameters: json!({"type":"object","properties":{
            "message":{"type":"string","description":"Plain and short: the answer with what you found (file:line, facts), or one specific question"}
        },"required":["message"]}),
    }
}

/// The finish tool that answers a project chat question.
pub fn answer() -> Finish {
    Finish {
        name: "answer",
        description: "Answer the product manager's question about the project. Ends this run; you run again \
                      when they ask something else.",
        parameters: json!({"type":"object","properties":{
            "message":{"type":"string","description":"The answer, plain and short. Say what you're unsure of, and say so when you couldn't find out"},
            "sources":{"type":"array","items":{"type":"string"},"description":"What the answer rests on, as you read it: `src/cart.js:12`, `.dibber/tickets/T-003-....md`, `.dibber/decisions.jsonl`, a run log path"},
            "request":{"type":"object","description":"Only when the answer means work should change: a request the product manager can file with one click. You never change anything yourself",
                "properties":{
                    "title":{"type":"string","description":"Short, from the user's point of view"},
                    "text":{"type":"string","description":"What should change and why, as the product manager would write it"}
                },"required":["title","text"]}
        },"required":["message"]}),
    }
}

/// The finish tool that resolves an escalation.
pub fn resolve() -> Finish {
    Finish {
        name: "resolve",
        description: "Close the escalation: only when the product manager's messages settle the decision. \
                      The ticket goes back to work with the decision recorded. Ends this run.",
        parameters: json!({"type":"object","properties":{
            "choice":{"type":"integer","description":"The option number (from 'Options') the decision amounts to. Omit if none fits; the ticket then resumes where it was"},
            "decision":{"type":"string","description":"What was decided and anything the next run must do differently, for whoever picks the ticket up next"}
        },"required":["decision"]}),
    }
}

/// Scenarios one ticket may carry. More means it bundles several paths or
/// rules: too much for one reviewable change or one coder run.
pub const MAX_TICKET_SCENARIOS: usize = 3;

/// `Scenario:` blocks in a ticket's acceptance text.
pub fn scenario_count(bdd: &str) -> usize {
    bdd.lines()
        .map(|l| l.trim_start().trim_start_matches(['#', '*', '-', ' ']).to_ascii_lowercase())
        .filter(|l| l.starts_with("scenario:") || l.starts_with("scenario outline"))
        .count()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::workflow::Severity;

    fn finish(tool: Finish, args: Value) -> Outcome {
        let ctx = ToolCtx::new(".", vec![]);
        match tool.run(args, &ctx).unwrap() {
            ToolResult::Finish(o) => o,
            ToolResult::Output(s) | ToolResult::Image { text: s, .. } => panic!("expected finish, got {s}"),
        }
    }

    #[test]
    fn what_a_refiner_read_must_reach_the_ticket() {
        let ctx = ToolCtx::new(".", vec![]);
        let ask = json!({"questions":["who?"]});
        assert!(ask_user().run(ask.clone(), &ctx).is_ok(), "nothing read, nothing to keep");

        ctx.web.read("https://a.example/");
        let e = ask_user().run(ask, &ctx).err().unwrap().to_string();
        assert!(e.contains("https://a.example/") && e.contains("`research`"), "{e}");
        assert!(ask_user().run(json!({"questions":["who?"],"research":[]}), &ctx).is_ok(), "nothing useful there");
        let facts = json!([{"fact":"A is at 2.0","source":"https://a.example/"}]);
        match ask_user().run(json!({"questions":["who?"],"research":facts}), &ctx).unwrap() {
            ToolResult::Finish(Outcome::AskUser { research, .. }) => assert_eq!(research[0].fact, "A is at 2.0"),
            _ => panic!("expected questions"),
        }
        assert!(approve().run(json!({"notes":"n","summary":"s"}), &ctx).is_ok(), "only the refiner's tools ask");
    }

    #[test]
    fn arguments_become_outcomes() {
        assert_eq!(
            finish(ask_user(), json!({"questions":["who?"]})),
            Outcome::AskUser { questions: vec![crate::escalation::Question::new("who?")], research: vec![] }
        );
        match finish(ask_user(), json!({"questions":[{"question":"which?","options":["A","B"]}]})) {
            Outcome::AskUser { questions, .. } => assert_eq!(questions[0].options, ["A", "B"]),
            o => panic!("{o:?}"),
        }
        let found = json!({"severity":"blocking","file":"a.js","line":4,"failure":"empty cart throws",
            "evidence":"check_page: TypeError","note":"guard the empty case"});
        match finish(request_changes(), json!({"feedback":[found],"follow_ups":[{"kind":"bug","title":"old bug"}]})) {
            Outcome::RequestChanges { feedback, follow_ups } => {
                assert_eq!((feedback[0].severity, feedback[0].line), (Severity::Blocking, Some(4)));
                assert_eq!(follow_ups[0].title, "old bug");
            }
            o => panic!("{o:?}"),
        }
        match finish(escalate(), json!({"summary":"s","decision":"d","options":[{"label":"A"}]})) {
            Outcome::Escalate(e) => assert_eq!(e.options[0].label, "A"),
            o => panic!("{o:?}"),
        }
        match finish(
            propose_spec(),
            json!({"user_story":"u","scenarios":"GIVEN","tickets":[{"title":"t","user_story":"u","goal":"g","bdd":"b","size":"S"}]}),
        ) {
            Outcome::ProposeSpec(p) => assert_eq!(p.tickets.len(), 1),
            o => panic!("{o:?}"),
        }
    }

    #[test]
    fn blocking_findings_must_be_concrete_verified_and_few() {
        let ctx = ToolCtx::new(".", vec![]);
        let err = |args: Value| format!("{:#}", request_changes().run(args, &ctx).err().expect("should be refused"));
        // A suspicion without evidence can't block.
        let e = err(json!({"feedback":[{"severity":"blocking","file":"a.js","failure":"may crash","note":"fix"}]}));
        assert!(e.contains("no evidence") && e.contains("make it a suggestion"), "{e}");
        // Suggestions alone are an approve.
        let e = err(json!({"feedback":[{"severity":"suggestion","note":"rename"}]}));
        assert!(e.contains("call `approve`"), "{e}");
        let one = json!({"severity":"blocking","file":"a.js","failure":"f","evidence":"e","note":"n"});
        let e = err(json!({"feedback":vec![one.clone(); 6]}));
        assert!(e.contains("at most 5"), "{e}");
        let lead = json!({"kind":"bug","title":"t"});
        let e = err(json!({"feedback":[one],"follow_ups":vec![lead; 6]}));
        assert!(e.contains("at most 5 follow_ups"), "{e}");
    }

    #[test]
    fn the_dreamer_must_cite_a_real_goal_except_for_bugs() {
        let idea = |extra: Value| {
            let mut p =
                json!({"title":"Idea","user_story":"u","rationale":"r","size":"S","value":3,"risk":1,"confidence":0.5});
            p.as_object_mut().unwrap().extend(extra.as_object().unwrap().clone());
            json!({"proposals":[p],"notes":""})
        };
        let mut ctx = ToolCtx::new(".", vec![]);
        // No product.md: nothing is required, and a cited id is dropped, not refused.
        assert!(propose_tickets().run(idea(json!({})), &ctx).is_ok());
        match finish_with(propose_tickets(), idea(json!({"goal_id":"G1"})), &ctx) {
            Outcome::ProposeTickets { proposals, .. } => assert_eq!(proposals[0].goal_id, None),
            o => panic!("{o:?}"),
        }

        ctx.goals = vec!["G1".into(), "G2".into()];
        ctx.goal_required = true;
        let e = format!("{:#}", propose_tickets().run(idea(json!({})), &ctx).err().unwrap());
        assert!(e.contains("serves no goal") && e.contains("G1, G2"), "{e}");
        let e = format!("{:#}", propose_tickets().run(idea(json!({"goal_id":"G7"})), &ctx).err().unwrap());
        assert!(e.contains("not a goal") && e.contains("G1, G2"), "{e}");
        // Bugs may have none; a real id is accepted (any case) and normalized.
        assert!(propose_tickets().run(idea(json!({"class":"bug"})), &ctx).is_ok());
        match finish_with(propose_tickets(), idea(json!({"goal_id":" g2 "})), &ctx) {
            Outcome::ProposeTickets { proposals, .. } => assert_eq!(proposals[0].goal_id.as_deref(), Some("G2")),
            o => panic!("{o:?}"),
        }
        // Other ceremonies aren't required to, but an unknown id is still refused.
        ctx.goal_required = false;
        assert!(propose_tickets().run(idea(json!({})), &ctx).is_ok());
        assert!(propose_tickets().run(idea(json!({"goal_id":"G9"})), &ctx).is_err());
        // The refiner may leave it out, never invent one.
        let spec = |extra: Value| {
            let mut t = json!({"title":"t","user_story":"u","goal":"g","bdd":"b","size":"S"});
            t.as_object_mut().unwrap().extend(extra.as_object().unwrap().clone());
            json!({"user_story":"u","scenarios":"s","tickets":[t]})
        };
        assert!(propose_spec().run(spec(json!({})), &ctx).is_ok());
        assert!(propose_spec().run(spec(json!({"goal_id":"G1"})), &ctx).is_ok());
        assert!(propose_spec().run(spec(json!({"goal_id":"G5"})), &ctx).is_err());
    }

    fn finish_with(tool: Finish, args: Value, ctx: &ToolCtx) -> Outcome {
        match tool.run(args, ctx).unwrap() {
            ToolResult::Finish(o) => o,
            _ => panic!("expected finish"),
        }
    }

    #[test]
    fn bad_arguments_are_errors_not_outcomes() {
        let ctx = ToolCtx::new(".", vec![]);
        assert!(approve().run(json!({"notes":"ok"}), &ctx).is_err());
    }

    #[test]
    fn a_ticket_with_too_many_scenarios_is_sent_back_to_be_split() {
        let ctx = ToolCtx::new(".", vec![]);
        let bdd = |n: usize| {
            (1..=n).map(|i| format!("Scenario: s{i}\n  GIVEN a\n  WHEN b\n  THEN c")).collect::<Vec<_>>().join("\n\n")
        };
        let spec = |n: usize| json!({"user_story":"u","scenarios":"s","tickets":[{"title":"whole game","user_story":"u","goal":"g","bdd":bdd(n),"size":"M"}]});
        assert!(matches!(finish(propose_spec(), spec(3)), Outcome::ProposeSpec(_)));
        let err = propose_spec().run(spec(6), &ctx).err().unwrap();
        assert!(format!("{err:#}").contains("6 scenarios"), "{err:#}");
        assert_eq!(scenario_count("**Scenario: a**\nGIVEN\n### Scenario Outline: b\nscenarios are fun"), 2);
    }

    #[test]
    fn large_tickets_need_a_reason_not_to_split() {
        let ctx = ToolCtx::new(".", vec![]);
        let spec = |extra: Value| {
            let mut t = json!({"title":"big","user_story":"u","goal":"g","bdd":"b","size":"L"});
            t.as_object_mut().unwrap().extend(extra.as_object().unwrap().clone());
            json!({"user_story":"u","scenarios":"s","tickets":[t]})
        };
        let err = propose_spec().run(spec(json!({})), &ctx).err().unwrap();
        assert!(format!("{err:#}").contains("split it"), "{err:#}");
        assert!(matches!(
            finish(propose_spec(), spec(json!({"why_not_split":"one atomic migration"}))),
            Outcome::ProposeSpec(_)
        ));
    }
}
