//! THE RAILS. All of the agile process lives in this file:
//!
//! - which agent role picks up a ticket in which status (`claim`)
//! - which status moves are legal (`is_allowed`)
//! - what an agent's result does to a ticket (`apply_outcome`)
//! - what a human's click does to a ticket (`apply_human`)
//!
//! Everything here is pure: it mutates a `Ticket` in memory and returns an
//! `Effect` for the orchestrator to carry out (create tickets, merge, ...).
//! No I/O, no threads, so it is trivial to test and to change.

mod render;

use anyhow::{Result, bail};
use serde::{Deserialize, Serialize};

use crate::assets::ledger::{AssetSet, TRY_AGAIN, USE_BEST, USE_PLACEHOLDERS};
use crate::escalation::{Answer, Choice, Escalation, Question};
use crate::research::Fact;
use crate::shots::{Shot, ShotRequest};
use crate::tdd::Proof;
use crate::ticket::{Approval, Kind, Lead, LeadKind, LeadStatus, PriorityClass, Size, Status, Ticket, sections};

pub use render::{follow_up_text, render_follow_ups, render_human_review};
use render::{render_feedback, render_proposal};

/// The agent roles on the rails.
#[derive(Serialize, Deserialize, Clone, Copy, PartialEq, Eq, Debug, Hash)]
#[serde(rename_all = "snake_case")]
pub enum Role {
    Refiner,
    Coder,
    Reviewer,
    Dreamer,
    Retro,
    DocsGardener,
    /// A custom ceremony (see `ceremonies.rs`).
    Ceremony,
    /// The ceremony that proposes adding, keeping and retiring project skills.
    Skillsmith,
    /// The one-time run that proposes a new project's checks, preview,
    /// services and AGENTS.md (see `onboarding.rs`).
    Onboarder,
    /// Uses a finished request like its user would: walks its scenarios on the
    /// merged base and reports which ones work (see `walkthrough.rs`).
    Tester,
    /// The project chat: answers your questions about the project from
    /// what it reads, read-only (see `ask.rs`).
    Assistant,
    /// Not a chat model: the pass that makes images (see `assets/pass.rs`).
    Artist,
}

impl Role {
    /// The role's name as written in config and ticket logs.
    pub fn as_str(self) -> &'static str {
        match self {
            Role::Refiner => "refiner",
            Role::Coder => "coder",
            Role::Reviewer => "reviewer",
            Role::Dreamer => "dreamer",
            Role::Retro => "retro",
            Role::DocsGardener => "docs_gardener",
            Role::Ceremony => "ceremony",
            Role::Skillsmith => "skillsmith",
            Role::Onboarder => "onboarder",
            Role::Tester => "tester",
            Role::Assistant => "assistant",
            Role::Artist => "artist",
        }
    }
}

/// Knobs from `project.toml` that the rails need.
#[derive(Clone, Debug)]
pub struct Rules {
    pub max_review_rounds: u32,
    /// After this many returned reviews, the ticket moves to `strong_tier`.
    pub bump_after_review_rounds: u32,
    pub strong_tier: String,
    /// Conflict send-backs to the coder before the human is asked.
    pub max_merge_attempts: u32,
}

impl Default for Rules {
    fn default() -> Self {
        Self { max_review_rounds: 3, bump_after_review_rounds: 2, strong_tier: "strong".into(), max_merge_attempts: 2 }
    }
}

// ---------------------------------------------------------------------------
// What agents and humans can say
// ---------------------------------------------------------------------------

/// The result of one agent run. Produced by a "terminal tool" call.
#[derive(Serialize, Deserialize, Clone, PartialEq, Debug)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Outcome {
    /// Refiner: needs answers before it can write the spec.
    AskUser {
        questions: Vec<Question>,
        /// What it looked up this run, for the runs that follow.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        research: Vec<Fact>,
    },
    /// Refiner: spec + fan-out ready for the human's approval.
    ProposeSpec(Box<SpecProposal>),
    /// Coder: work committed in the worktree.
    SubmitForReview {
        work_log: String,
        #[serde(default)]
        assumptions: Vec<crate::assumptions::Assumed>,
        /// Pages that show the change, for before/after screenshots.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        screenshots: Vec<ShotRequest>,
        /// The captured pairs; filled in by Dibber after the run, not the model.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        shots: Vec<Shot>,
        /// On a fix round: an answer to each open blocking item.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        responses: Vec<Response>,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        follow_ups: Vec<FollowUp>,
        /// Red-green proof of the tests (`tdd.rs`); filled in by Dibber, not the model.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        proof: Option<Proof>,
    },
    /// Reviewer: good to merge.
    Approve {
        notes: String,
        summary: String,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        follow_ups: Vec<FollowUp>,
    },
    /// Reviewer: send back to the coder.
    RequestChanges {
        feedback: Vec<Feedback>,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        follow_ups: Vec<FollowUp>,
    },
    /// Ceremony: ideas for the backlog (none is a fine answer).
    ProposeTickets {
        #[serde(default)]
        proposals: Vec<ProposalDraft>,
        /// What it looked at and why it proposed (or didn't propose) things.
        #[serde(default)]
        notes: String,
        /// Leads it looked at and judged not worth a proposal.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        skipped_leads: Vec<SkippedLead>,
    },
    /// Skillsmith: changes to the project's skills, for the human to approve.
    ProposeSkills {
        #[serde(default)]
        skills: Vec<SkillDraft>,
        #[serde(default)]
        notes: String,
    },
    /// Onboarder: the project's setup, for the human to approve. Dibber
    /// checks the commands before it becomes a card (`onboarding.rs`).
    ProposeSetup(Box<crate::onboarding::SetupDraft>),
    /// Walkthrough: one answer per scenario of the request, from walking it on the
    /// merged base. Becomes the request's Walkthrough card (`walkthrough.rs`).
    SubmitWalkthrough {
        scenarios: Vec<ScenarioResult>,
        /// A few sentences for the product manager: did the request work?
        #[serde(default)]
        summary: String,
        /// What is broken or looks unfinished. The first time, Dibber fixes
        /// it before it asks you.
        #[serde(default)]
        defects: Vec<Defect>,
    },
    /// The images of an asset ticket, after a pass made them or the reviewer
    /// looked at them. From Dibber's own code, never a tool call.
    Images(Box<AssetSet>),
    /// Any role: cannot proceed without a human decision.
    Escalate(Escalation),
    /// Unblock chat: answer the product manager, or ask them a follow-up.
    /// The ticket stays in Needs human.
    Reply { message: String },
    /// Project chat: the answer, what it rests on, and the request to file
    /// when the answer means work should change (never a direct edit).
    Answer {
        message: String,
        #[serde(default)]
        sources: Vec<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        request: Option<SuggestedRequest>,
    },
    /// Unblock chat: the conversation settled the decision. `choice` is the
    /// escalation option it amounts to (None = carry on as decided).
    Resolve {
        #[serde(default)]
        choice: Option<usize>,
        decision: String,
    },
    /// The run crashed / model misbehaved.
    Failed { error: String },
    /// The human cancelled the run.
    Cancelled,
    /// The model server is unreachable (after waiting), refused the key, or
    /// lacks the model. Not the ticket's fault: it goes back where it was
    /// and the project waits (`ModelDown` in the orchestrator).
    ModelProblem { kind: crate::llm::ModelErrorKind, error: String },
}

/// A request the project chat suggests; you file it, or don't.
#[derive(Serialize, Deserialize, Clone, PartialEq, Eq, Debug)]
pub struct SuggestedRequest {
    pub title: String,
    pub text: String,
}

/// The tester's answer for one scenario of the request.
#[derive(Serialize, Deserialize, Clone, PartialEq, Debug)]
pub struct ScenarioResult {
    /// The scenario's name (or its number in the list the run was given).
    pub scenario: String,
    pub passed: bool,
    /// What was run or seen: a command and its result, a `check_page` report.
    pub evidence: String,
    /// The name of a `check_page` screenshot that shows it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub screenshot: Option<String>,
}

/// Something a user would call broken or unfinished in the finished whole.
#[derive(Serialize, Deserialize, Clone, PartialEq, Debug)]
pub struct Defect {
    /// The screen and the state it is in.
    #[serde(rename = "where")]
    pub place: String,
    pub sees: String,
    pub should: String,
}

/// A spec the refiner proposes: user story, scenarios and tasks.
#[derive(Serialize, Deserialize, Clone, PartialEq, Debug)]
pub struct SpecProposal {
    pub user_story: String,
    /// GIVEN/WHEN/THEN scenarios for the whole request.
    pub scenarios: String,
    pub tickets: Vec<TicketDraft>,
    /// Calls the refiner made instead of asking you (see `assumptions.rs`).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub assumptions: Vec<crate::assumptions::Assumed>,
    /// What the refiner looked up this run, for the tickets this becomes.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub research: Vec<Fact>,
    /// The images it needs, planned right after (`assets/plan.rs`); filled in
    /// by Dibber, not the refiner.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub images: Option<AssetSet>,
}

/// One task the refiner or dreamer proposes.
#[derive(Serialize, Deserialize, Clone, PartialEq, Debug)]
pub struct TicketDraft {
    pub title: String,
    pub user_story: String,
    pub goal: String,
    /// GIVEN/WHEN/THEN scenarios this ticket must satisfy.
    pub bdd: String,
    /// Files, decisions, links: everything a fresh coder needs.
    #[serde(default)]
    pub pointers: String,
    /// Indices of earlier drafts in the same proposal this one depends on.
    #[serde(default)]
    pub depends_on: Vec<usize>,
    pub size: Size,
    #[serde(default)]
    pub tier: Option<String>,
    /// Required for size L: why it can't be split into smaller slices.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub why_not_split: Option<String>,
    /// Optional priority (1-5, 0-5, 0-1); missing ones come from the request.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub value: Option<u8>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub risk: Option<u8>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub confidence: Option<f32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub class: Option<PriorityClass>,
    /// The product goal it serves (`G2`; see `product.rs`). Not `goal`: that
    /// is what "done" looks like.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub goal_id: Option<String>,
}

/// The skillsmith's proposed change to one skill, before it becomes a
/// backlog ticket (see `skillsmith.rs`).
#[derive(Serialize, Deserialize, Clone, PartialEq, Debug)]
pub struct SkillDraft {
    pub action: crate::ticket::SkillAction,
    pub name: String,
    /// add/update: the one line in the skill index; it should say when to load it.
    #[serde(default)]
    pub summary: String,
    /// add/update: roles it is for (empty = all).
    #[serde(default)]
    pub roles: Vec<String>,
    /// add/update: the guide itself.
    #[serde(default)]
    pub body: String,
    /// add/update: text in transcripts the skill should make rarer.
    #[serde(default)]
    pub watch: String,
    /// Why: for an add, what agents did without it; otherwise the scorecard's numbers.
    pub why: String,
    /// add: what AGENTS.md and the other skills already say about this, and
    /// why a one-line AGENTS.md entry won't do.
    #[serde(default)]
    pub overlap: String,
    /// Runs (`T-003/20261204-101500-coder`) and tickets that show the need.
    #[serde(default)]
    pub evidence: Vec<String>,
}

/// A ceremony's idea, before it becomes a backlog ticket.
#[derive(Serialize, Deserialize, Clone, PartialEq, Debug)]
pub struct ProposalDraft {
    pub title: String,
    pub user_story: String,
    /// Why it's worth doing, for the end user.
    pub rationale: String,
    /// Where it was seen, e.g. "src/app.rs:42: unwrap on user input".
    #[serde(default)]
    pub evidence: Vec<String>,
    /// Draft GIVEN/WHEN/THEN scenarios (optional).
    #[serde(default)]
    pub bdd: String,
    pub size: Size,
    /// User impact 1-5.
    pub value: u8,
    /// Risk/urgency 0-5 (bugs, security: high).
    pub risk: u8,
    /// 0.0-1.0: how sure about value and effort.
    pub confidence: f32,
    /// The leads (`T-002/F1`) this proposal takes up.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub leads: Vec<String>,
    /// Bug or security issue (gets a risk floor).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub class: Option<PriorityClass>,
    /// The product goal it serves (`G2`). Required of the dreamer when
    /// `.dibber/product.md` lists goals, unless it is a bug or security fix.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub goal_id: Option<String>,
}

/// A lead a ceremony chose not to act on, with why.
#[derive(Serialize, Deserialize, Clone, PartialEq, Debug)]
pub struct SkippedLead {
    pub lead: String,
    pub reason: String,
}

/// One review finding. Blocking ones need a concrete failure and the
/// evidence the reviewer saw (see `tools::finish::check`).
#[derive(Serialize, Deserialize, Clone, PartialEq, Debug)]
pub struct Feedback {
    pub severity: Severity,
    #[serde(default)]
    pub file: Option<String>,
    /// New-file line number, from the numbered diff.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub line: Option<u32>,
    /// The acceptance scenario it breaks, or "checks".
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub scenario: String,
    /// What goes wrong, concretely: steps or input -> what the user sees.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub failure: String,
    /// What the reviewer ran or saw that shows it.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub evidence: String,
    /// The suggested fix.
    pub note: String,
}

/// The coder's answer to one blocking review item.
#[derive(Serialize, Deserialize, Clone, PartialEq, Debug)]
pub struct Response {
    /// `B1`, `B2`...
    pub item: String,
    pub status: ResponseStatus,
    /// What changed and what shows it now works, or why it isn't a problem.
    pub evidence: String,
}

/// How the coder answered one review finding.
#[derive(Serialize, Deserialize, Clone, Copy, PartialEq, Eq, Debug)]
#[serde(rename_all = "snake_case")]
pub enum ResponseStatus {
    Fixed,
    Disputed,
}

/// Out of scope for this ticket: a pre-existing bug or an improvement,
/// handed to the dreamer as a lead for the backlog.
#[derive(Serialize, Deserialize, Clone, PartialEq, Debug)]
pub struct FollowUp {
    pub kind: LeadKind,
    pub title: String,
    #[serde(default)]
    pub file: Option<String>,
    #[serde(default)]
    pub line: Option<u32>,
    #[serde(default)]
    pub note: String,
    /// The reviewer's flag: worth your eyes before this merges, even though
    /// it isn't blocking. A merge gate set to `risky` then waits for you.
    #[serde(default)]
    pub risk: bool,
}

/// Record follow-ups as leads on the ticket, and refresh its Follow-ups section.
pub fn add_leads(t: &mut Ticket, follow_ups: Vec<FollowUp>, from: &str) {
    for f in follow_ups {
        let id = format!("F{}", t.meta.follow_ups.len() + 1);
        t.meta.follow_ups.push(Lead {
            id,
            kind: f.kind,
            title: f.title,
            file: f.file,
            line: f.line,
            note: f.note,
            risk: f.risk,
            from: from.to_string(),
            status: LeadStatus::Open,
            resolution: String::new(),
        });
    }
    render_follow_ups(t);
}

/// How serious a review finding is.
#[derive(Serialize, Deserialize, Clone, Copy, PartialEq, Eq, Debug)]
#[serde(rename_all = "snake_case")]
pub enum Severity {
    Blocking,
    Suggestion,
}

/// How you finish a review on the review screen.
#[derive(Serialize, Deserialize, Clone, Copy, PartialEq, Eq, Debug)]
#[serde(rename_all = "snake_case")]
pub enum ReviewVerdict {
    /// Approve & merge.
    Approve,
    /// Your comments become open items (`P1`...) the coder must answer.
    RequestChanges,
    /// Your notes go on the ticket; nothing waits on them.
    Comment,
}

/// Your comment on a line (or `line..=end_line`) of the ticket's diff, by
/// new-file line number, or on the whole file (`line` 0).
#[derive(Serialize, Deserialize, Clone, PartialEq, Eq, Debug)]
pub struct ReviewComment {
    pub file: String,
    #[serde(default)]
    pub line: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub end_line: Option<u32>,
    pub body: String,
}

impl ReviewComment {
    /// "`src/cart.rs:12-14`", "`src/cart.rs:12`" or "`src/cart.rs`".
    pub fn place(&self) -> String {
        match (self.line, self.end_line.filter(|e| *e > self.line)) {
            (0, _) => format!("`{}`", self.file),
            (l, Some(e)) => format!("`{}:{l}-{e}`", self.file),
            (l, None) => format!("`{}:{l}`", self.file),
        }
    }
}

/// A click (or typed answer) from the human product manager.
#[derive(Serialize, Deserialize, Clone, PartialEq, Debug)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum HumanAction {
    /// Free-text reply to the refiner's questions.
    Answer {
        text: String,
    },
    /// One answer per open question (same order), plus an optional note.
    AnswerQuestions {
        answers: Vec<Answer>,
        #[serde(default)]
        note: String,
    },
    /// Build it. A note goes to every ticket the spec becomes.
    ApproveSpec {
        #[serde(default)]
        note: String,
    },
    RejectSpec {
        comment: String,
    },
    ApproveMerge,
    RequestChanges {
        comment: String,
    },
    /// The review screen's "Finish your review": your line comments and a
    /// note, with one of three outcomes (like a GitHub PR review).
    FinishReview {
        verdict: ReviewVerdict,
        #[serde(default)]
        comments: Vec<ReviewComment>,
        #[serde(default)]
        note: String,
    },
    Promote,
    Dismiss {
        reason: String,
    },
    /// Undo a dismissal: a task back to the backlog, a request back to intake.
    Reopen,
    /// Pick an escalation option (by index) and optionally add context.
    ResolveEscalation {
        choice: Option<usize>,
        note: String,
    },
    /// Talk an escalation through with the agent before deciding: it replies,
    /// asks back, or resolves it (a short run of the same role).
    Chat {
        text: String,
    },
    /// The request worked (acceptance): it is done.
    Accept,
    /// The request didn't quite work (acceptance): it is done, and your
    /// words become a follow-up request in Intake.
    Reply {
        text: String,
    },
    /// Acceptance: walk the scenarios again (the walkthrough failed or was stale).
    RerunWalkthrough,
}

/// Side effects the orchestrator must perform after a transition.
#[derive(Clone, PartialEq, Debug)]
pub enum Effect {
    None,
    /// Spec approved: create these tickets as children of the request.
    CreateTickets(Vec<TicketDraft>),
    /// Run the project's merge strategy for this ticket.
    StartMerge,
    /// The human wrote in an escalation's chat: start the agent's reply.
    StartChat,
    /// The human replied to a walkthrough instead of accepting: file this text as a
    /// follow-up request. Done before the request is saved, so it can name it.
    FollowUp(String),
    /// A skill proposal was approved (now `merging`): the orchestrator
    /// commits the change to `.agents/skills/` on the proposal's branch and
    /// merges it, or, when only project.toml changes, applies it and
    /// finishes the ticket. Done before the ticket is saved.
    ApplySkill(crate::ticket::SkillChange),
    /// A setup proposal was approved (now `merging`): the orchestrator writes
    /// its settings to project.toml, files the AGENTS.md chore, and finishes
    /// the ticket. Done before the ticket is saved.
    ApplySetup,
    /// A trust card was approved (now `merging`): the orchestrator loosens
    /// the gate in project.toml and finishes the card. Done before the card is saved.
    ApplyTrust(crate::trust::Proposal),
}

// ---------------------------------------------------------------------------
// The table
// ---------------------------------------------------------------------------

/// Statuses an agent can pick up, which role does it, and the "working"
/// status the ticket shows while the agent runs.
pub fn claim(status: Status) -> Option<(Role, Status)> {
    use Status::*;
    match status {
        Intake => Some((Role::Refiner, Refining)),
        Todo | ChangesRequested => Some((Role::Coder, InProgress)),
        Review => Some((Role::Reviewer, InReview)),
        _ => None,
    }
}

/// Like `claim`, for a ticket: images are made by a pass, not by the coder.
pub fn claim_for(t: &Ticket) -> Option<(Role, Status)> {
    match claim(t.meta.status) {
        Some((Role::Coder, working)) if t.meta.kind == Kind::Asset => Some((Role::Artist, working)),
        other => other,
    }
}

/// True while an agent owns the ticket.
pub fn is_running(status: Status) -> bool {
    matches!(status, Status::Refining | Status::InProgress | Status::InReview)
}

/// Can you close this ticket without doing it? Any time, except while an
/// agent works on it, while it merges, or once it is finished.
pub fn dismissable(status: Status) -> bool {
    !is_running(status) && !matches!(status, Status::Done | Status::Dismissed | Status::Merging)
}

/// A request's tickets that are still open, to dismiss with it. Refused
/// when one can't be closed right now: `busy` says an agent has it.
pub fn open_children<'a>(
    id: &str,
    tickets: impl Iterator<Item = &'a Ticket>,
    busy: impl Fn(&str) -> bool,
) -> Result<Vec<String>> {
    let mut kids = vec![];
    for k in tickets.filter(|k| k.meta.parent.as_deref() == Some(id)) {
        if matches!(k.meta.status, Status::Done | Status::Dismissed) {
            continue;
        }
        if busy(k.id()) || !dismissable(k.meta.status) {
            bail!(
                "{} is being worked on or merging right now. Stop its run or let it finish, then dismiss {id}.",
                k.id()
            );
        }
        kids.push(k.id().to_string());
    }
    Ok(kids)
}

/// Every legal move. If it's not here, it doesn't happen.
pub fn is_allowed(from: Status, to: Status) -> bool {
    use Status::*;
    match from {
        // Merging: an approved skill proposal needs no agent work, only its
        // commit to `.agents/skills/` merged (or, for a built-in, nothing).
        Backlog => matches!(to, Todo | Intake | Dismissed | Merging),
        Intake => matches!(to, Refining | Backlog | Dismissed),
        Refining => matches!(to, AwaitingUser | SpecReview | NeedsHuman | Intake),
        AwaitingUser => matches!(to, Intake | Dismissed),
        SpecReview => matches!(to, FannedOut | Intake | Dismissed),
        FannedOut => matches!(to, Acceptance | Done | Dismissed),
        // Back to work: Dibber fixes what the walkthrough found.
        Acceptance => matches!(to, Done | Dismissed | FannedOut),
        Todo => matches!(to, InProgress | Backlog | Dismissed),
        InProgress => matches!(to, Review | NeedsHuman | Todo | ChangesRequested),
        Review => matches!(to, InReview | Dismissed),
        InReview => matches!(to, ChangesRequested | MergeReview | Merging | NeedsHuman | Review),
        ChangesRequested => matches!(to, InProgress | Dismissed),
        MergeReview => matches!(to, Merging | ChangesRequested | Dismissed),
        // Back to review: what merged meanwhile shares files with it.
        Merging => matches!(to, Done | ChangesRequested | NeedsHuman | Review),
        NeedsHuman => !is_running(to) && !matches!(to, NeedsHuman | Merging | FannedOut | Acceptance | Done),
        Done => false,
        Dismissed => matches!(to, Backlog | Intake),
    }
}

/// The one place a status changes.
pub fn move_to(t: &mut Ticket, to: Status) -> Result<()> {
    let from = t.meta.status;
    if !is_allowed(from, to) {
        bail!("{}: illegal move {from} -> {to}", t.id());
    }
    t.meta.status = to;
    // Sent back, asked about or started over: what comes out is new to you.
    let sent_back = from == Status::MergeReview && to == Status::ChangesRequested;
    if sent_back || matches!(to, Status::NeedsHuman | Status::Backlog | Status::Intake | Status::Todo) {
        t.meta.approval = None;
    }
    t.touch();
    Ok(())
}

/// Mark the ticket as being worked by an agent. Returns the role to run.
pub fn start_claim(t: &mut Ticket) -> Result<Role> {
    let from = t.meta.status;
    let Some((role, working)) = claim_for(t) else {
        bail!("{}: nothing to do in {from}", t.id());
    };
    move_to(t, working)?;
    t.meta.claimed_from = Some(from);
    Ok(role)
}

/// Give a claimed ticket back (cancel, crash, app restart).
pub fn release_claim(t: &mut Ticket) -> Result<()> {
    if let Some(from) = t.meta.claimed_from.take() {
        move_to(t, from)?;
    }
    Ok(())
}

/// Coder runs that may run out of turns and carry on by themselves. Past
/// this the ticket is too big for one coder, and you decide.
pub const MAX_CONTINUATIONS: u32 = 2;

/// A coder ran out of turns with work in its tree: queue the ticket again
/// with the run's handoff in the work log, instead of asking you for "one
/// more round". Refused past `MAX_CONTINUATIONS` or outside a coder's claim.
pub fn continue_after_budget(t: &mut Ticket, handoff: &str) -> Result<()> {
    if t.meta.status != Status::InProgress || t.meta.claimed_from.is_none() {
        bail!("{}: not a claimed coder run", t.id());
    }
    if t.meta.continuations >= MAX_CONTINUATIONS {
        bail!("{}: already continued {} times", t.id(), t.meta.continuations);
    }
    release_claim(t)?;
    t.meta.continuations += 1;
    t.append_section(
        sections::WORK_LOG,
        &format!(
            "**Continued after running out of turns ({} of {MAX_CONTINUATIONS})**\n\nThe last run's handoff: {}\n\n\
             Pick up from here: the work so far is still in the worktree.",
            t.meta.continuations,
            handoff.trim()
        ),
    );
    Ok(())
}

// ---------------------------------------------------------------------------
// Agents -> tickets
// ---------------------------------------------------------------------------

/// Keep what the refiner looked up. The date is the one agents are told is today.
fn record_research(t: &mut Ticket, facts: &[Fact]) {
    crate::research::record(t, facts, &chrono::Local::now().format("%Y-%m-%d").to_string());
}

/// Apply an agent's outcome to a ticket and say what the orchestrator must do next.
pub fn apply_outcome(t: &mut Ticket, outcome: Outcome, rules: &Rules) -> Result<Effect> {
    use Status::*;
    let claimed_from = t.meta.claimed_from.take();
    match (t.meta.status, outcome) {
        (_, Outcome::Cancelled | Outcome::ModelProblem { .. }) => {
            if let Some(from) = claimed_from {
                move_to(t, from)?;
            }
        }
        (_, Outcome::Failed { error }) => {
            let back = claimed_from.unwrap_or(t.meta.status);
            escalate(
                t,
                back,
                Escalation::system(
                    format!("The agent run failed: {error}"),
                    "Retry, or adjust the ticket first?",
                    vec![
                        Choice::new("Retry", "Run the same role again as-is", None),
                        Choice::new("Retry on strong tier", "Use the stronger model, which may be paid", None),
                    ],
                ),
            )?;
        }
        (_, Outcome::Escalate(e)) => {
            let back = claimed_from.unwrap_or(t.meta.status);
            escalate(t, back, e)?;
        }

        (Refining, Outcome::AskUser { questions, research }) => {
            record_research(t, &research);
            t.append_section(sections::CONVERSATION, &Question::ask_markdown(&questions));
            t.meta.questions = questions;
            move_to(t, AwaitingUser)?;
        }
        (Refining, Outcome::ProposeSpec(p)) => {
            record_research(t, &p.research);
            t.set_section(sections::USER_STORY, &p.user_story);
            t.set_section(sections::ACCEPTANCE, &p.scenarios);
            t.set_section(sections::PROPOSED_TICKETS, render_proposal(&p)?);
            // The request serves the first goal its tickets name.
            if t.meta.goal.is_none() {
                t.meta.goal = p.tickets.iter().find_map(|d| d.goal_id.clone());
            }
            if p.images.is_some() || t.meta.assets.is_some() {
                let none = "None: the tickets need no images.".to_string();
                t.set_section(sections::IMAGES, p.images.as_ref().map_or(none, AssetSet::render));
            }
            t.meta.assets = p.images;
            move_to(t, SpecReview)?;
        }

        (InProgress, Outcome::SubmitForReview { work_log, assumptions, shots, responses, follow_ups, proof, .. }) => {
            let mut block = format!("**Round {}**\n\n{}", t.meta.review_round, work_log.trim());
            t.meta.red_green = proof.as_ref().map(|p| p.verdict);
            if let Some(p) = &proof {
                block.push_str(&format!("\n\n{}", p.line()));
            }
            if !responses.is_empty() {
                block.push_str("\n\nReview items:\n");
                for r in &responses {
                    let status = match r.status {
                        ResponseStatus::Fixed => "fixed",
                        ResponseStatus::Disputed => "disputed",
                    };
                    block.push_str(&format!("- **{}** {status}: {}\n", r.item, r.evidence.trim()));
                }
            }
            t.meta.open_items.clear();
            add_leads(t, follow_ups, "coder");
            if !assumptions.is_empty() {
                block.push_str("\n\nAssumptions:\n");
                for a in assumptions {
                    block.push_str(&format!("- {}\n", a.text));
                }
            }
            t.append_section(sections::WORK_LOG, &block);
            if !shots.is_empty() {
                t.append_section(sections::SCREENSHOTS, &crate::shots::section_markdown(t.meta.review_round, &shots));
            }
            move_to(t, Review)?;
        }

        // Made by a pass: the reviewer looks at them next.
        (InProgress, Outcome::Images(set)) => {
            // Looks to choose from are yours to judge, not the reviewer's.
            let card = set.choosing().map(|s| s.card());
            keep_images(t, *set);
            match card {
                Some(card) => escalate(t, Todo, card)?,
                None => move_to(t, Review)?,
            }
        }
        (InReview, Outcome::Images(set)) => {
            keep_images(t, *set);
            let set = t.meta.assets.as_ref().expect("just kept");
            let stuck: Vec<String> = set.stuck().map(|a| format!("`{}`", a.path)).collect();
            if set.wants() {
                move_to(t, ChangesRequested)?; // the next pass
            } else if !stuck.is_empty() {
                let last = set.stuck().find_map(|a| a.looks.last()).map(|l| l.defect.clone()).unwrap_or_default();
                let card = Escalation::system(
                    format!(
                        "{} still isn't right after {} rounds. The last look said: {last}",
                        stuck.join(", "),
                        crate::assets::ledger::MAX_ROUNDS
                    ),
                    "What should happen to the images that aren't right?",
                    vec![
                        Choice::new(USE_BEST, "The project gets the best version of each so far", Some(Review)),
                        Choice::new(TRY_AGAIN, "Say what to change in the note, and it is drawn again", Some(Todo)),
                        Choice::new(USE_PLACEHOLDERS, "Carry on without them", Some(Review)),
                    ],
                );
                escalate(t, Review, card)?;
            } else {
                t.append_section(sections::REVIEW_LOG, "**The images were looked at, and all are decided.**");
                move_to(t, MergeReview)?;
            }
        }

        (InReview, Outcome::Approve { notes, summary, follow_ups }) => {
            add_leads(t, follow_ups, "reviewer");
            t.append_section(
                sections::REVIEW_LOG,
                &format!("**Round {}: approved**\n\n{}", t.meta.review_round, notes.trim()),
            );
            t.set_section(sections::SUMMARY, summary);
            // Docs-only chores skip the human merge gate.
            if t.meta.kind == Kind::Chore {
                move_to(t, Merging)?;
                return Ok(Effect::StartMerge);
            }
            move_to(t, MergeReview)?;
        }
        (InReview, Outcome::RequestChanges { feedback, follow_ups }) => {
            add_leads(t, follow_ups, "reviewer");
            let (block, open) = render_feedback(t.meta.review_round, &feedback);
            t.append_section(sections::REVIEW_LOG, &block);
            t.meta.open_items = open;
            t.meta.review_round += 1;

            if t.meta.review_round >= rules.max_review_rounds {
                escalate(
                    t,
                    ChangesRequested,
                    Escalation::system(
                        format!(
                            "Coder and reviewer have gone {} rounds without agreeing. See the review log.",
                            t.meta.review_round
                        ),
                        "How should this ticket proceed?",
                        vec![
                            Choice::new(
                                "Another round on strong tier",
                                "Let a stronger model address the feedback",
                                Some(ChangesRequested),
                            ),
                            Choice::new(
                                "Ship it as is",
                                "Accept the remaining feedback as follow-ups",
                                Some(MergeReview),
                            ),
                            Choice::new("Re-spec", "The ticket itself is unclear", Some(Backlog)),
                        ],
                    ),
                )?;
            } else {
                if t.meta.review_round >= rules.bump_after_review_rounds {
                    t.meta.tier = Some(rules.strong_tier.clone());
                }
                move_to(t, ChangesRequested)?;
            }
        }

        (status, outcome) => bail!("{}: outcome {outcome:?} makes no sense in {status}", t.id()),
    }
    Ok(Effect::None)
}

/// Save what a pass or a look changed, and show it on the ticket.
fn keep_images(t: &mut Ticket, set: AssetSet) {
    t.set_section(sections::IMAGES, set.render());
    t.meta.assets = Some(set);
}

/// Your review of an asset ticket: the images you named are made again.
fn send_images_back(t: &mut Ticket, comments: &[ReviewComment], note: &str) {
    if t.meta.kind == Kind::Asset
        && let Some(mut set) = t.meta.assets.take()
    {
        let on: Vec<(String, String)> = comments.iter().map(|c| (c.file.clone(), c.body.clone())).collect();
        set.send_back(&on, note);
        keep_images(t, set);
        t.meta.open_items.clear();
    }
}

/// Put a ticket in Needs Human. `resume` is where "carry on" sends it back.
/// The same problem raised again on this ticket is counted (`repeats`), so
/// nobody, human or agent, mistakes a loop for a new question.
pub fn escalate(t: &mut Ticket, resume: Status, mut e: Escalation) -> Result<()> {
    let who = e.raised_by.map(|r| r.as_str()).unwrap_or("dibber");
    let seen = format!("**Raised by {who}**: {}", e.summary.trim());
    e.repeats = t.section(sections::ESCALATIONS).map_or(0, |s| s.matches(&seen).count() as u32);
    t.append_section(sections::ESCALATIONS, &e.to_markdown());
    t.meta.escalation = Some(e);
    t.meta.resume_status = Some(resume);
    move_to(t, Status::NeedsHuman)
}

/// What a request closed with an empty spec says.
pub const NOTHING_TO_BUILD: &str = "Closed as done: the spec found nothing left to build.";

/// The tickets a spec in review would create.
pub fn parse_proposal(t: &Ticket) -> Result<Vec<TicketDraft>> {
    let body = t.section(sections::PROPOSED_TICKETS).unwrap_or("");
    let Some(start) = body.find("```json\n") else {
        bail!("{}: no proposed tickets to approve", t.id());
    };
    let json = &body[start + 8..];
    let end = json.rfind("```").unwrap_or(json.len());
    Ok(serde_json::from_str(&json[..end])?)
}

// ---------------------------------------------------------------------------
// Humans -> tickets
// ---------------------------------------------------------------------------

/// Apply a human action to a ticket and say what the orchestrator must do next.
pub fn apply_human(t: &mut Ticket, action: HumanAction, rules: &Rules) -> Result<Effect> {
    use Status::*;
    match (t.meta.status, action) {
        (AwaitingUser, HumanAction::Answer { text }) => {
            t.append_section(sections::CONVERSATION, &format!("**You:** {}", text.trim()));
            t.meta.questions.clear();
            move_to(t, Intake)?;
        }
        (AwaitingUser, HumanAction::AnswerQuestions { answers, note }) => {
            let questions = std::mem::take(&mut t.meta.questions);
            t.append_section(sections::CONVERSATION, &Question::answers_markdown(&questions, &answers, &note));
            move_to(t, Intake)?;
        }
        (SpecReview, HumanAction::ApproveSpec { note }) => {
            let mut drafts = parse_proposal(t)?;
            let note = note.trim();
            if !note.is_empty() {
                t.append_section(sections::CONVERSATION, &format!("**You (approving the spec):** {note}"));
                for d in &mut drafts {
                    let said = format!(
                        "The product manager approved the spec with this note. Follow what applies to this ticket:\n{note}"
                    );
                    d.pointers = format!("{}\n\n{said}", d.pointers.trim()).trim().to_string();
                }
            }
            move_to(t, FannedOut)?;
            // No tickets means nothing left to build. With no children, nothing
            // would ever finish and close the request: close it now.
            if drafts.is_empty() {
                t.append_section(sections::SUMMARY, NOTHING_TO_BUILD);
                move_to(t, Done)?;
                return Ok(Effect::None);
            }
            return Ok(Effect::CreateTickets(drafts));
        }
        (SpecReview, HumanAction::RejectSpec { comment }) => {
            t.append_section(sections::CONVERSATION, &format!("**You (spec feedback):** {}", comment.trim()));
            move_to(t, Intake)?;
        }
        (MergeReview, HumanAction::ApproveMerge) => {
            note_approval(t);
            move_to(t, Merging)?;
            return Ok(Effect::StartMerge);
        }
        (MergeReview, HumanAction::RequestChanges { comment }) => {
            t.append_section(
                sections::REVIEW_LOG,
                &format!("**Product manager: changes requested**\n\n{}", comment.trim()),
            );
            send_images_back(t, &[], &comment);
            move_to(t, ChangesRequested)?;
        }
        (MergeReview, HumanAction::FinishReview { verdict: ReviewVerdict::Approve, comments, note }) => {
            if !note.trim().is_empty() || !comments.is_empty() {
                let (block, _) = render_human_review("Product manager: approved", &comments, &note, false);
                t.append_section(sections::REVIEW_LOG, &block);
            }
            note_approval(t);
            move_to(t, Merging)?;
            return Ok(Effect::StartMerge);
        }
        (MergeReview, HumanAction::FinishReview { verdict: ReviewVerdict::RequestChanges, comments, note }) => {
            let heading = "Product manager: changes requested";
            let (block, open) = render_human_review(heading, &comments, &note, true);
            if open.is_empty() {
                bail!("add a comment or a note saying what to change");
            }
            t.append_section(sections::REVIEW_LOG, &block);
            t.meta.open_items = open;
            send_images_back(t, &comments, &note);
            move_to(t, ChangesRequested)?;
        }
        (_, HumanAction::FinishReview { verdict: ReviewVerdict::Comment, comments, note }) => {
            let (block, _) = render_human_review("Product manager: comments", &comments, &note, false);
            if note.trim().is_empty() && comments.iter().all(|c| c.body.trim().is_empty()) {
                bail!("write a comment first");
            }
            t.append_section(sections::REVIEW_LOG, &block);
            t.touch();
        }
        (Backlog, HumanAction::Promote) if t.meta.skill.is_some() => {
            let change = t.meta.skill.clone().expect("checked");
            t.append_section(sections::SUMMARY, &format!("Approved: {} `{}`.", change.action.label(), change.name));
            move_to(t, Merging)?;
            return Ok(Effect::ApplySkill(change));
        }
        // Always the human's click: the autonomy dial never approves a config change.
        (Backlog, HumanAction::Promote) if t.meta.setup.is_some() => {
            t.append_section(sections::SUMMARY, "Approved: apply this setup.");
            move_to(t, Merging)?;
            return Ok(Effect::ApplySetup);
        }
        // Also always your click: Dibber proposes loosening a gate, never does it.
        (Backlog, HumanAction::Promote) if t.meta.trust.is_some() => {
            let p = t.meta.trust.clone().expect("checked");
            move_to(t, Merging)?;
            return Ok(Effect::ApplyTrust(p));
        }
        (Backlog, HumanAction::Promote) => {
            // Proposals with acceptance criteria are ready to build; vague ones get refined.
            let ready = t.section(sections::ACCEPTANCE).is_some_and(|s| !s.is_empty());
            if ready {
                if t.meta.kind == Kind::Proposal {
                    t.meta.kind = Kind::Task;
                }
                move_to(t, Todo)?;
            } else {
                t.meta.kind = Kind::Request;
                move_to(t, Intake)?;
            }
        }
        (Dismissed, HumanAction::Reopen) => {
            t.append_section(sections::SUMMARY, "Reopened by you.");
            move_to(t, if t.meta.kind == Kind::Request { Intake } else { Backlog })?;
        }
        (s, HumanAction::Dismiss { reason }) if dismissable(s) => {
            t.append_section(sections::SUMMARY, &format!("Dismissed: {}", reason.trim()));
            t.meta.escalation = None;
            t.meta.questions.clear();
            move_to(t, Dismissed)?;
        }
        (NeedsHuman, HumanAction::ResolveEscalation { choice, note }) => {
            resolve_escalation(t, choice, "you", "Use your judgement", &note, rules)?;
        }
        (NeedsHuman, HumanAction::Chat { text }) => {
            if text.trim().is_empty() {
                bail!("write your question or answer first");
            }
            t.append_section(sections::ESCALATIONS, &format!("**You:** {}", text.trim()));
            t.touch();
            return Ok(Effect::StartChat);
        }
        (Acceptance, HumanAction::Accept) => {
            t.append_section(sections::WALKTHROUGH, "**Accepted by you.**");
            move_to(t, Done)?;
        }
        (Acceptance, HumanAction::Reply { text }) => {
            if text.trim().is_empty() {
                bail!("write what didn't work first (or accept the request)");
            }
            t.append_section(sections::WALKTHROUGH, &format!("**You replied:** {}", text.trim()));
            move_to(t, Done)?;
            return Ok(Effect::FollowUp(text.trim().to_string()));
        }
        // Clearing the numbers is the whole request: the scheduler starts a walkthrough
        // for an Acceptance request that has none.
        (Acceptance, HumanAction::RerunWalkthrough) => {
            t.meta.walkthrough = None;
            t.touch();
        }
        (status, action) => bail!("{}: {action:?} is not possible in {status}", t.id()),
    }
    Ok(Effect::None)
}

/// The autonomy dial let a walkthrough where everything passed through: accept the
/// request as your click would, and say so on the ticket.
pub fn auto_accept(t: &mut Ticket, rules: &Rules) -> Result<()> {
    let n = t.meta.walkthrough.as_ref().map_or(0, |d| d.total);
    apply_human(t, HumanAction::Accept, rules)?;
    t.append_section(
        sections::WALKTHROUGH,
        &format!("**Accepted automatically:** all {n} scenarios passed (autonomy)."),
    );
    Ok(())
}

/// The autonomy dial (`autonomy.rs`) passed a gate for you: approve the spec
/// or merge exactly as your click would, and say so on the ticket.
pub fn auto_approve(t: &mut Ticket, rules: &Rules) -> Result<Effect> {
    let (section, action) = match t.meta.status {
        Status::SpecReview => (sections::CONVERSATION, HumanAction::ApproveSpec { note: String::new() }),
        Status::MergeReview => (sections::REVIEW_LOG, HumanAction::ApproveMerge),
        s => bail!("{}: nothing to auto-approve in {s}", t.id()),
    };
    let effect = apply_human(t, action, rules)?;
    t.meta.approval = None; // it wasn't you, so the gate looks again next time
    t.append_section(section, "**Approved by Dibber for you** (autonomy: nothing about it is risky).");
    Ok(effect)
}

fn note_approval(t: &mut Ticket) {
    if let Some(a) = &mut t.meta.approval {
        a.given = true;
    }
}

/// An approved ticket goes back to the reviewer, who tries it together with
/// `landed`: work that merged since its last review and shares files with it.
pub fn review_together(t: &mut Ticket, landed: &str) -> Result<()> {
    move_to(t, Status::Review)?;
    t.meta.tried_together = true;
    t.append_section(
        sections::REVIEW_LOG,
        &format!("**Reviewed again before merging.** Newer work changed the same files:\n\n{landed}"),
    );
    Ok(())
}

/// What the product manager asked to change on a ticket, out of its review
/// log: the blocks from their heading up to the next block's.
pub fn pm_requests(t: &Ticket) -> Vec<String> {
    let mut out: Vec<String> = vec![];
    let mut theirs = false;
    for line in t.section(sections::REVIEW_LOG).unwrap_or("").lines() {
        if line.starts_with("**Product manager: changes requested") {
            theirs = true;
            out.push(String::new());
        } else if line.starts_with("**") || line.starts_with("###") {
            theirs = false;
        } else if theirs && let Some(text) = out.last_mut() {
            text.push_str(line);
            text.push('\n');
        }
    }
    out.iter().map(|s| s.trim().to_string()).filter(|s| !s.is_empty()).collect()
}

/// A ticket is at merge review with `now` to show you. If you approved it
/// before a conflict sent it back and nothing in `now` is new, it merges on
/// that approval. Otherwise it waits, and the answer is what is new.
/// Err(empty) = it waits like any other: you hadn't approved it.
pub fn approval_stands(t: &mut Ticket, now: Approval, rules: &Rules) -> std::result::Result<Effect, Vec<String>> {
    let seen = t.meta.approval.replace(now.clone()).filter(|a| a.given);
    let Some(seen) = seen else { return Err(vec![]) };
    let mut new: Vec<String> = now.risks.into_iter().filter(|r| !seen.risks.contains(r)).collect();
    let assumed = now.assumptions.iter().filter(|a| !seen.assumptions.contains(a)).count();
    if assumed > 0 {
        let s = if assumed == 1 { "a new assumption" } else { "new assumptions" };
        new.push(format!("the coder made {s}, listed under Assumptions"));
    }
    if !new.is_empty() {
        return Err(new);
    }
    let effect = apply_human(t, HumanAction::ApproveMerge, rules).map_err(|e| vec![format!("{e:#}")])?;
    t.append_section(
        sections::REVIEW_LOG,
        "**Your approval stands.** The reviewer approved this again together with newer work. \
         Nothing you would decide on has changed.",
    );
    Ok(effect)
}

/// What a sampled item says on its ticket (the orchestrator finds it again).
pub const SAMPLED_NOTE: &str = "**Sampled for your audit**";

/// A gate that approves for you picked this item as a spot check: say so.
pub fn note_sampled(t: &mut Ticket, one_in: u32) {
    let section = if t.meta.status == Status::SpecReview { sections::CONVERSATION } else { sections::REVIEW_LOG };
    t.append_section(
        section,
        &format!(
            "{SAMPLED_NOTE}: this gate approves for you, but 1 in {one_in} items comes to you as a spot check. \
             Your verdict counts toward its trust."
        ),
    );
}

/// A gate the autonomy dial could have passed is waiting for you: say why.
pub fn note_waiting(t: &mut Ticket, risks: &[String]) {
    let section = if t.meta.status == Status::SpecReview { sections::CONVERSATION } else { sections::REVIEW_LOG };
    t.append_section(section, &format!("**Waiting for you because** {}.", risks.join("; ")));
}

/// Close the escalation with `choice` (an option index, None = no option)
/// and send the ticket where that option, or the escalation, says.
fn resolve_escalation(
    t: &mut Ticket,
    choice: Option<usize>,
    by: &str,
    no_choice: &str,
    note: &str,
    rules: &Rules,
) -> Result<()> {
    let options = t.meta.escalation.as_ref().map_or(0, |e| e.options.len());
    if let Some(i) = choice.filter(|i| *i >= options) {
        bail!("there is no option {i}; the options are numbered 0 to {}", options.saturating_sub(1));
    }
    let esc = t.meta.escalation.take();
    let picked = choice.and_then(|i| esc.as_ref().and_then(|e| e.options.get(i)).cloned());
    let label = picked.as_ref().map_or(no_choice.to_string(), |c| c.label.clone());
    let mut looks_wanted = false;
    let mut block = format!("**Resolved by {by}:** {label}");
    if !note.trim().is_empty() {
        block.push_str(&format!("\n\n{}", note.trim()));
    }
    t.append_section(sections::ESCALATIONS, &block);
    if label.to_lowercase().contains("strong tier") {
        t.meta.tier = Some(rules.strong_tier.clone());
    }
    if t.meta.kind == Kind::Asset
        && let Some(mut set) = t.meta.assets.take()
    {
        if set.answer_looks(picked.as_ref().map(|c| c.label.as_str()), note) {
            looks_wanted = set.choosing().is_some();
        } else {
            let answer = if picked.is_none() && set.stuck().next().is_some() { USE_BEST } else { label.as_str() };
            set.answered(answer, note);
        }
        keep_images(t, set);
    }
    let resume = t.meta.resume_status.take();
    let to = picked.and_then(|c| c.resume).or(resume).unwrap_or(Status::Backlog);
    // Your words about the looks go to the chat model first, which writes new ones.
    move_to(t, if looks_wanted { Status::Review } else { to })
}

/// Dibber closes an escalation of its own about a failed merge, because it now
/// handles the cause itself, and the merge goes ahead: it was approved before
/// it failed, so the approval stands.
pub fn retry_merge(t: &mut Ticket, note: &str, rules: &Rules) -> Result<Effect> {
    if t.meta.status != Status::NeedsHuman || t.meta.resume_status != Some(Status::MergeReview) {
        bail!("{}: no failed merge to retry", t.id());
    }
    resolve_escalation(t, None, "Dibber", "Merging again", note, rules)?;
    apply_human(t, HumanAction::ApproveMerge, rules)
}

/// Who answers in an escalation's chat: the agent that raised it, else the
/// role that would pick the ticket up again.
pub fn chat_role(t: &Ticket) -> Role {
    match t.meta.escalation.as_ref().and_then(|e| e.raised_by) {
        Some(r @ (Role::Refiner | Role::Coder | Role::Reviewer)) => r,
        _ => match t.meta.resume_status.and_then(claim) {
            Some((r, _)) => r,
            None if t.meta.kind == Kind::Request => Role::Refiner,
            None => Role::Coder,
        },
    }
}

/// The agent's side of an escalation chat. The ticket stays in Needs human
/// unless the agent resolves it.
pub fn apply_chat(t: &mut Ticket, role: Role, outcome: Outcome, rules: &Rules) -> Result<()> {
    if t.meta.status != Status::NeedsHuman {
        bail!("{}: the chat only happens in Needs human, not {}", t.id(), t.meta.status);
    }
    let who = role_title(role);
    match outcome {
        Outcome::Reply { message } => {
            t.append_section(sections::ESCALATIONS, &format!("**{who}:** {}", message.trim()));
            t.touch();
        }
        // A problem Dibber itself raised, back again: an agent's answer alone
        // can't change its cause, so sending it on would only go round again.
        // Your words in the chat can, so with them the answer goes through.
        Outcome::Resolve { decision, .. }
            if t.meta.escalation.as_ref().is_some_and(|e| e.raised_by.is_none() && e.repeats > 0)
                && !you_spoke_since_raised(t) =>
        {
            t.append_section(
                sections::ESCALATIONS,
                &format!(
                    "**{who}:** {}\n\nI didn't send it on: the same problem came back after the last answer, \
                     so it would only fail the same way again.",
                    decision.trim()
                ),
            );
            t.touch();
        }
        Outcome::Resolve { choice, decision } => {
            let by = format!("the {} in chat", role.as_str());
            resolve_escalation(t, choice, &by, "Carry on as decided", &decision, rules)?;
        }
        Outcome::Failed { error } => {
            t.append_section(
                sections::ESCALATIONS,
                &format!("_The {} couldn't answer: {}. Ask again, or pick an option._", role.as_str(), error.trim()),
            );
            t.touch();
        }
        // Nothing to say: the project's banner already does.
        Outcome::Cancelled | Outcome::ModelProblem { .. } => {}
        other => bail!("{}: {other:?} is not an answer in a chat", t.id()),
    }
    Ok(())
}

/// Did you write in the chat after the open escalation was raised?
fn you_spoke_since_raised(t: &Ticket) -> bool {
    let log = t.section(sections::ESCALATIONS).unwrap_or("");
    log.rfind("**Raised by ").is_some_and(|at| log[at..].contains("\n**You:** "))
}

/// "Coder", for chat lines.
fn role_title(role: Role) -> String {
    let s = role.as_str().replace('_', " ");
    let mut c = s.chars();
    c.next().map_or(String::new(), |f| f.to_uppercase().chain(c).collect())
}

/// Called by the orchestrator after the merge strategy ran.
/// A conflict goes back to the coder as open item `M1` (answer it in
/// `responses`); after `max_merge_attempts` send-backs the human decides.
pub fn apply_merge_result(t: &mut Ticket, result: std::result::Result<String, String>, rules: &Rules) -> Result<()> {
    match result {
        Ok(note) => {
            t.meta.merge_attempts = 0;
            t.append_section(sections::SUMMARY, &format!("Merged: {}", note.trim()));
            move_to(t, Status::Done)
        }
        Err(conflict) => {
            t.meta.merge_attempts += 1;
            t.append_section(
                sections::REVIEW_LOG,
                &format!(
                    "**Merge attempt {}: doesn't merge**\n- **M1** [BLOCKING] The branch no longer merges cleanly \
                     into the base branch (skill `merge-conflicts`):\n\n{}",
                    t.meta.merge_attempts,
                    conflict.trim()
                ),
            );
            t.meta.open_items = vec!["M1".into()];
            if t.meta.merge_attempts > rules.max_merge_attempts {
                return escalate(
                    t,
                    Status::ChangesRequested,
                    Escalation::system(
                        format!(
                            "This branch has failed to merge {} times: other work keeps landing on the same code.",
                            t.meta.merge_attempts
                        ),
                        "How should this ticket proceed?",
                        vec![
                            Choice::new("Another try", "Send it back to the coder to merge the base again", None),
                            Choice::new("Re-spec", "Rethink it on top of the current code", Some(Status::Backlog)),
                        ],
                    ),
                );
            }
            move_to(t, Status::ChangesRequested)
        }
    }
}

/// The PM's review of the open PR on GitHub, handled like the review
/// screen's outcomes. Returns true for an approval (the caller merges the PR).
/// Request changes sends a ticket that is waiting on its PR back to the coder.
pub fn apply_pr_review(t: &mut Ticket, review: &crate::github::PrReview) -> Result<bool> {
    t.meta.pr_review_seen = t.meta.pr_review_seen.max(review.id);
    let (comments, note) = (&review.comments, &review.note);
    match review.verdict {
        ReviewVerdict::Approve => {
            let (block, _) = render_human_review("Product manager: approved on GitHub", comments, note, false);
            t.append_section(sections::REVIEW_LOG, &block);
            Ok(true)
        }
        ReviewVerdict::RequestChanges => {
            let (block, open) =
                render_human_review("Product manager: changes requested on GitHub", comments, note, true);
            if open.is_empty() {
                t.touch();
                return Ok(false);
            }
            t.append_section(sections::REVIEW_LOG, &block);
            t.meta.open_items = open;
            t.meta.approval = None;
            move_to(t, Status::ChangesRequested)?;
            Ok(false)
        }
        ReviewVerdict::Comment => {
            let (block, _) = render_human_review("Product manager: comments on GitHub", comments, note, false);
            t.append_section(sections::REVIEW_LOG, &block);
            t.touch();
            Ok(false)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn submit(log: &str) -> Outcome {
        Outcome::SubmitForReview {
            work_log: log.into(),
            assumptions: vec![],
            screenshots: vec![],
            shots: vec![],
            responses: vec![],
            follow_ups: vec![],
            proof: None,
        }
    }

    #[test]
    fn any_open_ticket_can_be_dismissed_unless_an_agent_has_it_or_it_merges() {
        use Status::*;
        let all = [
            Backlog,
            Intake,
            Refining,
            AwaitingUser,
            SpecReview,
            FannedOut,
            Acceptance,
            Todo,
            InProgress,
            Review,
            InReview,
            ChangesRequested,
            MergeReview,
            Merging,
            NeedsHuman,
            Done,
            Dismissed,
        ];
        for s in all {
            let mut t = ticket(s);
            let r = apply_human(&mut t, HumanAction::Dismiss { reason: "not needed".into() }, &Rules::default());
            assert_eq!(r.is_ok(), dismissable(s), "{s}");
            if r.is_ok() {
                assert_eq!(t.meta.status, Dismissed);
            }
        }
        assert!(!dismissable(InProgress) && !dismissable(Merging) && !dismissable(Done));

        let kid = |id: &str, status: Status, parent: &str| {
            let mut t = Ticket::new(id, id, crate::ticket::Kind::Task, status);
            t.meta.parent = Some(parent.into());
            t
        };
        let tickets = [kid("T-1", MergeReview, "R-1"), kid("T-2", Done, "R-1"), kid("T-3", Todo, "R-9")];
        assert_eq!(open_children("R-1", tickets.iter(), |_| false).unwrap(), ["T-1"]);
        let err = open_children("R-1", tickets.iter(), |id| id == "T-1").unwrap_err();
        assert!(format!("{err}").contains("T-1 is being worked on or merging"), "{err}");
        let merging = [kid("T-4", Merging, "R-1")];
        assert!(open_children("R-1", merging.iter(), |_| false).is_err());
        assert!(dismissable(MergeReview) && dismissable(FannedOut) && dismissable(ChangesRequested));

        // And back: a task to the backlog, a request to intake.
        let mut t = ticket(MergeReview);
        apply_human(&mut t, HumanAction::Dismiss { reason: "x".into() }, &Rules::default()).unwrap();
        apply_human(&mut t, HumanAction::Reopen, &Rules::default()).unwrap();
        assert_eq!(t.meta.status, Backlog);
        let mut r = ticket(Dismissed);
        r.meta.kind = Kind::Request;
        apply_human(&mut r, HumanAction::Reopen, &Rules::default()).unwrap();
        assert_eq!(r.meta.status, Intake);
        assert!(apply_human(&mut ticket(Todo), HumanAction::Reopen, &Rules::default()).is_err());
    }

    #[test]
    fn a_coder_out_of_turns_carries_on_twice_then_you_decide() {
        let mut t = claimed(Status::Todo);
        continue_after_budget(&mut t, "Grid renders; keyboard row 3 still broken.").unwrap();
        assert_eq!(t.meta.status, Status::Todo, "queued again, not Needs human");
        assert_eq!(t.meta.continuations, 1);
        assert!(t.section(sections::WORK_LOG).unwrap().contains("keyboard row 3 still broken"));

        start_claim(&mut t).unwrap();
        continue_after_budget(&mut t, "almost").unwrap();
        start_claim(&mut t).unwrap();
        assert!(continue_after_budget(&mut t, "again").is_err(), "a third time is yours to decide");
        assert_eq!(t.meta.status, Status::InProgress);

        let mut review = claimed(Status::Review);
        assert!(continue_after_budget(&mut review, "x").is_err(), "only a coder's claim");
    }

    #[test]
    fn submitted_shots_land_in_the_screenshots_section() {
        let mut t = claimed(Status::Todo);
        let shot = Shot { name: "home".into(), after: Some("a.png".into()), ..Default::default() };
        let o = Outcome::SubmitForReview {
            work_log: "w".into(),
            assumptions: vec![],
            screenshots: vec![],
            shots: vec![shot],
            responses: vec![],
            follow_ups: vec![],
            proof: None,
        };
        apply_outcome(&mut t, o, &Rules::default()).unwrap();
        let section = t.section(sections::SCREENSHOTS).unwrap();
        assert_eq!(crate::shots::parse_section(section)[0].1[0].after.as_deref(), Some("a.png"));
    }

    fn ticket(status: Status) -> Ticket {
        Ticket::new("T-001", "t", Kind::Task, status)
    }

    fn claimed(status: Status) -> Ticket {
        let mut t = ticket(status);
        start_claim(&mut t).unwrap();
        t
    }

    #[test]
    fn claim_table() {
        assert_eq!(claim(Status::Intake), Some((Role::Refiner, Status::Refining)));
        assert_eq!(claim(Status::Todo), Some((Role::Coder, Status::InProgress)));
        assert_eq!(claim(Status::ChangesRequested), Some((Role::Coder, Status::InProgress)));
        assert_eq!(claim(Status::Review), Some((Role::Reviewer, Status::InReview)));
        for s in [
            Status::Backlog,
            Status::AwaitingUser,
            Status::SpecReview,
            Status::MergeReview,
            Status::NeedsHuman,
            Status::Done,
        ] {
            assert_eq!(claim(s), None, "{s} must wait for a human");
        }
    }

    #[test]
    fn illegal_moves_are_rejected() {
        let mut t = ticket(Status::Todo);
        assert!(move_to(&mut t, Status::Done).is_err());
        assert!(move_to(&mut t, Status::MergeReview).is_err());
        assert_eq!(t.meta.status, Status::Todo);
        assert!(!is_allowed(Status::Done, Status::Todo));
        assert!(
            !is_allowed(Status::NeedsHuman, Status::InProgress),
            "humans can't skip the queue into a running state"
        );
    }

    #[test]
    fn happy_path_task() {
        let rules = Rules::default();
        let mut t = claimed(Status::Todo);
        assert_eq!(t.meta.status, Status::InProgress);
        apply_outcome(&mut t, submit("did it"), &rules).unwrap();
        assert_eq!(t.meta.status, Status::Review);

        start_claim(&mut t).unwrap();
        let fx = apply_outcome(
            &mut t,
            Outcome::Approve { notes: "lgtm".into(), summary: "adds X".into(), follow_ups: vec![] },
            &rules,
        )
        .unwrap();
        assert_eq!((t.meta.status, fx), (Status::MergeReview, Effect::None));

        let fx = apply_human(&mut t, HumanAction::ApproveMerge, &Rules::default()).unwrap();
        assert_eq!((t.meta.status, fx), (Status::Merging, Effect::StartMerge));
        apply_merge_result(&mut t, Ok("abc123".into()), &Rules::default()).unwrap();
        assert_eq!(t.meta.status, Status::Done);
        assert!(t.section(sections::SUMMARY).unwrap().contains("adds X"));
    }

    #[test]
    fn docs_chores_skip_the_merge_gate() {
        let mut t = Ticket::new("T-002", "docs", Kind::Chore, Status::Review);
        start_claim(&mut t).unwrap();
        let fx = apply_outcome(
            &mut t,
            Outcome::Approve { notes: "".into(), summary: "".into(), follow_ups: vec![] },
            &Rules::default(),
        )
        .unwrap();
        assert_eq!((t.meta.status, fx), (Status::Merging, Effect::StartMerge));
    }

    #[test]
    fn autonomy_approves_like_a_click_and_says_so() {
        let mut t = ticket(Status::MergeReview);
        let fx = auto_approve(&mut t, &Rules::default()).unwrap();
        assert_eq!((t.meta.status, fx), (Status::Merging, Effect::StartMerge));
        assert!(t.section(sections::REVIEW_LOG).unwrap().contains("Approved by Dibber for you"));
        assert!(auto_approve(&mut ticket(Status::Todo), &Rules::default()).is_err());

        let mut w = ticket(Status::MergeReview);
        note_waiting(&mut w, &["it's size M".into(), "it's a bug fix".into()]);
        assert!(
            w.section(sections::REVIEW_LOG)
                .unwrap()
                .contains("**Waiting for you because** it's size M; it's a bug fix.")
        );
        assert_eq!(w.meta.status, Status::MergeReview);
    }

    #[test]
    fn a_github_review_of_a_waiting_pr_maps_onto_the_outcomes() {
        use crate::github::PrReview;
        let review = |id, verdict, note: &str, comments| PrReview { id, verdict, note: note.into(), comments };
        let line = ReviewComment { file: "src/a.rs".into(), line: 7, end_line: None, body: "rename".into() };

        let mut t = ticket(Status::Merging);
        let r = review(5, ReviewVerdict::RequestChanges, "", vec![line.clone()]);
        assert!(!apply_pr_review(&mut t, &r).unwrap());
        assert_eq!(
            (t.meta.status, t.meta.open_items.clone(), t.meta.pr_review_seen),
            (Status::ChangesRequested, vec!["P1".into()], 5)
        );
        assert!(t.section(sections::REVIEW_LOG).unwrap().contains("`src/a.rs:7` rename"));

        let mut t = ticket(Status::Merging);
        assert!(apply_pr_review(&mut t, &review(6, ReviewVerdict::Approve, "ship it", vec![])).unwrap());
        assert_eq!((t.meta.status, t.meta.pr_review_seen), (Status::Merging, 6));

        let mut t = ticket(Status::Merging);
        assert!(!apply_pr_review(&mut t, &review(7, ReviewVerdict::Comment, "hm", vec![line])).unwrap());
        assert!(t.meta.open_items.is_empty());
        assert_eq!(t.meta.status, Status::Merging);
    }

    #[test]
    fn your_review_comments_become_open_items_or_notes() {
        let c = |file: &str, line, end_line, body: &str| ReviewComment {
            file: file.into(),
            line,
            end_line,
            body: body.into(),
        };
        let comments =
            vec![c("src/cart.rs", 12, Some(14), "Round, don't truncate"), c("README.md", 0, None, "Mention it")];
        let finish = |verdict, comments: &[ReviewComment], note: &str| HumanAction::FinishReview {
            verdict,
            comments: comments.to_vec(),
            note: note.into(),
        };

        let mut t = ticket(Status::MergeReview);
        apply_human(&mut t, finish(ReviewVerdict::RequestChanges, &comments, "Also the empty cart"), &Rules::default())
            .unwrap();
        assert_eq!(
            (t.meta.status, t.meta.open_items.clone()),
            (Status::ChangesRequested, vec!["P1".into(), "P2".into(), "P3".into()])
        );
        let log = t.section(sections::REVIEW_LOG).unwrap();
        assert!(log.contains("- **P1** [BLOCKING] Also the empty cart"), "{log}");
        assert!(log.contains("- **P2** [BLOCKING] `src/cart.rs:12-14` Round, don't truncate"), "{log}");
        assert!(log.contains("- **P3** [BLOCKING] `README.md` Mention it"), "{log}");

        let mut empty = ticket(Status::MergeReview);
        assert!(apply_human(&mut empty, finish(ReviewVerdict::RequestChanges, &[], " "), &Rules::default()).is_err());

        let mut n = ticket(Status::MergeReview);
        apply_human(&mut n, finish(ReviewVerdict::Comment, &comments[..1], ""), &Rules::default()).unwrap();
        assert_eq!((n.meta.status, n.meta.open_items.len()), (Status::MergeReview, 0), "nothing waits");
        assert!(n.section(sections::REVIEW_LOG).unwrap().contains("- `src/cart.rs:12-14` Round, don't truncate"));

        let mut a = ticket(Status::MergeReview);
        let fx = apply_human(&mut a, finish(ReviewVerdict::Approve, &[], "Nice"), &Rules::default()).unwrap();
        assert_eq!((a.meta.status, fx), (Status::Merging, Effect::StartMerge));
        assert!(a.section(sections::REVIEW_LOG).unwrap().contains("Product manager: approved"));
    }

    fn blocking(note: &str) -> Feedback {
        Feedback {
            severity: Severity::Blocking,
            file: Some("game.js".into()),
            line: Some(213),
            scenario: "Reach the gate".into(),
            failure: "idle ship dies at ~2s".into(),
            evidence: "check_page shows RUN OVER".into(),
            note: note.into(),
        }
    }

    fn lead(title: &str) -> FollowUp {
        FollowUp {
            kind: LeadKind::Bug,
            title: title.into(),
            file: Some("a.js".into()),
            line: Some(3),
            note: String::new(),
            risk: false,
        }
    }

    #[test]
    fn blocking_items_are_numbered_answered_and_leads_recorded() {
        let rules = Rules::default();
        let mut t = ticket(Status::Review);
        start_claim(&mut t).unwrap();
        let suggestion = Feedback { severity: Severity::Suggestion, ..blocking("rename x") };
        let o = Outcome::RequestChanges {
            feedback: vec![blocking("keep planets away"), suggestion, blocking("seed each run")],
            follow_ups: vec![lead("Best score lost on reload")],
        };
        apply_outcome(&mut t, o, &rules).unwrap();
        assert_eq!(t.meta.open_items, vec!["B1", "B2"]);
        let log = t.section(sections::REVIEW_LOG).unwrap();
        assert!(
            log.contains("**B1** [BLOCKING] `game.js:213` (scenario: Reach the gate) idle ship dies at ~2s"),
            "{log}"
        );
        assert!(log.contains("  - Evidence: check_page shows RUN OVER") && log.contains("**B2** [BLOCKING]"), "{log}");
        assert!(log.contains("- [suggestion]"), "{log}");

        start_claim(&mut t).unwrap();
        let fixed = Outcome::SubmitForReview {
            work_log: "fixed".into(),
            assumptions: vec![],
            screenshots: vec![],
            shots: vec![],
            responses: vec![Response {
                item: "B1".into(),
                status: ResponseStatus::Fixed,
                evidence: "test passes".into(),
            }],
            follow_ups: vec![lead("Pause key missing")],
            proof: None,
        };
        apply_outcome(&mut t, fixed, &rules).unwrap();
        assert!(t.meta.open_items.is_empty());
        assert!(t.section(sections::WORK_LOG).unwrap().contains("- **B1** fixed: test passes"));
        let ids: Vec<(&str, &str)> = t.meta.follow_ups.iter().map(|l| (l.id.as_str(), l.from.as_str())).collect();
        assert_eq!(ids, vec![("F1", "reviewer"), ("F2", "coder")]);
        let section = t.section(sections::FOLLOW_UPS).unwrap();
        assert!(
            section.contains(
                "**F1** Best score lost on reload. Bug in `a.js:3`, noted by the reviewer. Not on the backlog yet."
            ),
            "{section}"
        );
    }

    #[test]
    fn review_rounds_bump_tier_then_escalate() {
        let rules = Rules { max_review_rounds: 3, ..Rules::default() };
        let changes = || Outcome::RequestChanges { feedback: vec![blocking("nope")], follow_ups: vec![] };
        let mut t = ticket(Status::Review);
        for round in 1..=3 {
            start_claim(&mut t).unwrap();
            apply_outcome(&mut t, changes(), &rules).unwrap();
            if round < 3 {
                assert_eq!(t.meta.status, Status::ChangesRequested);
                start_claim(&mut t).unwrap();
                apply_outcome(&mut t, submit("fix"), &rules).unwrap();
            }
            if round == 2 {
                assert_eq!(t.meta.tier.as_deref(), Some("strong"));
            }
        }
        assert_eq!(t.meta.status, Status::NeedsHuman);
        assert!(t.meta.escalation.is_some());

        // Picking "ship it as is" goes to the merge gate.
        apply_human(&mut t, HumanAction::ResolveEscalation { choice: Some(1), note: String::new() }, &Rules::default())
            .unwrap();
        assert_eq!(t.meta.status, Status::MergeReview);
        assert!(t.meta.escalation.is_none());
    }

    #[test]
    fn agent_escalation_resumes_where_it_was_queued() {
        let mut t = claimed(Status::ChangesRequested);
        let e = Escalation {
            summary: "Spec says both A and not A".into(),
            decision: "Which one?".into(),
            options: vec![Choice::new("A", "", None), Choice::new("not A", "", None)],
            assumptions: vec![],
            raised_by: Some(Role::Coder),
            repeats: 0,
        };
        apply_outcome(&mut t, Outcome::Escalate(e), &Rules::default()).unwrap();
        assert_eq!(t.meta.status, Status::NeedsHuman);
        apply_human(
            &mut t,
            HumanAction::ResolveEscalation { choice: Some(0), note: "A, obviously".into() },
            &Rules::default(),
        )
        .unwrap();
        assert_eq!(t.meta.status, Status::ChangesRequested);
        assert!(t.section(sections::ESCALATIONS).unwrap().contains("A, obviously"));
    }

    #[test]
    fn structured_answers_go_into_the_conversation() {
        let rules = Rules::default();
        let mut r = Ticket::new("R-001", "game", Kind::Request, Status::Intake);
        start_claim(&mut r).unwrap();
        let qs = vec![
            Question {
                question: "Which game?".into(),
                why: "Sets scope".into(),
                options: vec!["Breakout".into(), "Snake".into()],
            },
            Question { question: "Theme?".into(), why: String::new(), options: vec!["Neon".into()] },
            Question::new("Anything to avoid?"),
        ];
        apply_outcome(&mut r, Outcome::AskUser { questions: qs, research: vec![] }, &rules).unwrap();
        assert_eq!(r.meta.questions.len(), 3);
        assert!(r.section(sections::CONVERSATION).unwrap().contains("Breakout (recommended) / Snake"));

        let answers = vec![
            Answer { choice: Some(1), note: "with power-ups".into() },
            Answer::default(),
            Answer { choice: None, note: "No ads".into() },
        ];
        apply_human(&mut r, HumanAction::AnswerQuestions { answers, note: "Have fun".into() }, &rules).unwrap();
        assert_eq!(r.meta.status, Status::Intake);
        assert!(r.meta.questions.is_empty());
        let conv = r.section(sections::CONVERSATION).unwrap();
        assert!(conv.contains("→ Snake. with power-ups"), "{conv}");
        assert!(conv.contains("→ your call: go with your recommendation (Neon)"), "{conv}");
        assert!(conv.contains("→ No ads"), "{conv}");
        assert!(conv.contains("Have fun"), "{conv}");
    }

    #[test]
    fn refiner_grilling_then_spec_approval_fans_out() {
        let rules = Rules::default();
        let mut r = Ticket::new("R-001", "login", Kind::Request, Status::Intake);
        start_claim(&mut r).unwrap();
        apply_outcome(
            &mut r,
            Outcome::AskUser { questions: vec![Question::new("Which users?")], research: vec![] },
            &rules,
        )
        .unwrap();
        assert_eq!(r.meta.status, Status::AwaitingUser);
        apply_human(&mut r, HumanAction::Answer { text: "Admins".into() }, &Rules::default()).unwrap();
        assert_eq!(r.meta.status, Status::Intake);
        assert!(r.section(sections::CONVERSATION).unwrap().contains("Admins"));

        start_claim(&mut r).unwrap();
        let draft = TicketDraft {
            title: "Error message".into(),
            user_story: "As an admin...".into(),
            goal: "show error".into(),
            bdd: "GIVEN..WHEN..THEN".into(),
            pointers: String::new(),
            depends_on: vec![],
            size: Size::S,
            tier: None,
            why_not_split: None,
            value: Some(4),
            risk: None,
            confidence: None,
            class: None,
            goal_id: None,
        };
        let spec = SpecProposal {
            user_story: "As an admin".into(),
            scenarios: "GIVEN".into(),
            tickets: vec![draft.clone()],
            assumptions: vec![],
            research: vec![],
            images: None,
        };
        apply_outcome(&mut r, Outcome::ProposeSpec(Box::new(spec)), &rules).unwrap();
        assert_eq!(r.meta.status, Status::SpecReview);

        // The proposal survives a save/load round trip of the ticket file.
        let mut r = Ticket::parse(&r.to_markdown()).unwrap();
        let mut noted = r.clone();
        let fx = apply_human(&mut r, HumanAction::ApproveSpec { note: String::new() }, &Rules::default()).unwrap();
        assert_eq!(fx, Effect::CreateTickets(vec![draft]));

        // A note typed while approving reaches the tickets, not only the request.
        let approve = HumanAction::ApproveSpec { note: " Keep it to one page. ".into() };
        let Effect::CreateTickets(drafts) = apply_human(&mut noted, approve, &Rules::default()).unwrap() else {
            panic!("expected tickets")
        };
        assert!(drafts[0].pointers.ends_with("Keep it to one page."), "{}", drafts[0].pointers);
        assert!(noted.section(sections::CONVERSATION).unwrap().contains("Keep it to one page."));
        assert_eq!(r.meta.status, Status::FannedOut);
    }

    #[test]
    fn cancel_releases_claim() {
        let mut t = claimed(Status::ChangesRequested);
        apply_outcome(&mut t, Outcome::Cancelled, &Rules::default()).unwrap();
        assert_eq!(t.meta.status, Status::ChangesRequested);
    }

    #[test]
    fn model_problem_releases_claim_without_escalating() {
        let mut t = claimed(Status::ChangesRequested);
        let problem = Outcome::ModelProblem { kind: crate::llm::ModelErrorKind::Unreachable, error: "refused".into() };
        apply_outcome(&mut t, problem, &Rules::default()).unwrap();
        assert_eq!(t.meta.status, Status::ChangesRequested);
        assert!(t.meta.escalation.is_none());
    }

    #[test]
    fn promote_routes_by_readiness() {
        let mut vague = Ticket::new("T-003", "idea", Kind::Proposal, Status::Backlog);
        apply_human(&mut vague, HumanAction::Promote, &Rules::default()).unwrap();
        assert_eq!((vague.meta.status, vague.meta.kind), (Status::Intake, Kind::Request));

        let mut ready = Ticket::new("T-004", "idea", Kind::Proposal, Status::Backlog);
        ready.set_section(sections::ACCEPTANCE, "GIVEN x WHEN y THEN z");
        apply_human(&mut ready, HumanAction::Promote, &Rules::default()).unwrap();
        assert_eq!((ready.meta.status, ready.meta.kind), (Status::Todo, Kind::Task));
    }

    #[test]
    fn escalation_chat_replies_then_resolves() {
        let rules = Rules::default();
        let mut t = claimed(Status::Todo);
        let e = Escalation {
            summary: "Two save formats".into(),
            decision: "Keep the old one?".into(),
            options: vec![Choice::new("Keep", "", None), Choice::new("Park it", "", Some(Status::Backlog))],
            assumptions: vec![],
            raised_by: Some(Role::Coder),
            repeats: 0,
        };
        apply_outcome(&mut t, Outcome::Escalate(e), &rules).unwrap();
        assert_eq!(chat_role(&t), Role::Coder);

        let fx = apply_human(&mut t, HumanAction::Chat { text: "Who still uses the old one?".into() }, &rules).unwrap();
        assert_eq!((t.meta.status, fx), (Status::NeedsHuman, Effect::StartChat));
        assert!(apply_human(&mut t, HumanAction::Chat { text: "  ".into() }, &rules).is_err());

        apply_chat(&mut t, Role::Coder, Outcome::Reply { message: "Nobody since v2.".into() }, &rules).unwrap();
        assert_eq!(t.meta.status, Status::NeedsHuman, "a reply leaves the decision with you");
        apply_chat(&mut t, Role::Coder, Outcome::Failed { error: "model down".into() }, &rules).unwrap();
        let bad = Outcome::Resolve { choice: Some(7), decision: "x".into() };
        assert!(apply_chat(&mut t.clone(), Role::Coder, bad, &rules).is_err(), "no such option");

        let done = Outcome::Resolve { choice: None, decision: "Drop the old format; PM agreed.".into() };
        apply_chat(&mut t, Role::Coder, done, &rules).unwrap();
        assert_eq!(t.meta.status, Status::Todo, "back where it was queued");
        let log = t.section(sections::ESCALATIONS).unwrap();
        assert!(log.contains("**You:** Who still uses the old one?"), "{log}");
        assert!(log.contains("**Coder:** Nobody since v2."), "{log}");
        assert!(log.contains("couldn't answer: model down"), "{log}");
        assert!(log.contains("**Resolved by the coder in chat:** Carry on as decided\n\nDrop the old format"), "{log}");
        assert!(apply_chat(&mut t, Role::Coder, Outcome::Reply { message: "late".into() }, &rules).is_err());

        // System escalations go to whoever picks the ticket up next.
        let mut r = Ticket::new("R-001", "r", Kind::Request, Status::Intake);
        start_claim(&mut r).unwrap();
        apply_outcome(&mut r, Outcome::Failed { error: "boom".into() }, &rules).unwrap();
        assert_eq!(chat_role(&r), Role::Refiner);
    }

    #[test]
    fn the_same_problem_raised_again_is_counted_and_not_retried_by_an_agent() {
        let rules = Rules::default();
        let failed = || {
            Escalation::system(
                "Merging didn't happen: git is broken",
                "Fix it, then approve again?",
                vec![Choice::new("Back to merge review", "", None)],
            )
        };
        let mut t = ticket(Status::Merging);
        escalate(&mut t, Status::MergeReview, failed()).unwrap();
        assert_eq!(t.meta.escalation.as_ref().unwrap().repeats, 0, "the first time is just a problem");
        // An agent may answer a first-time problem.
        let retry = || Outcome::Resolve { choice: Some(0), decision: "Try again.".into() };
        apply_chat(&mut t, Role::Coder, retry(), &rules).unwrap();
        assert_eq!(t.meta.status, Status::MergeReview);

        apply_human(&mut t, HumanAction::ApproveMerge, &rules).unwrap();
        escalate(&mut t, Status::MergeReview, failed()).unwrap();
        assert_eq!(t.meta.escalation.as_ref().unwrap().repeats, 1);
        assert!(t.section(sections::ESCALATIONS).unwrap().contains("same problem again**, 2 times now"));
        // Back again: an agent's retry would only go round, so it stays with you.
        apply_chat(&mut t, Role::Coder, retry(), &rules).unwrap();
        assert_eq!(t.meta.status, Status::NeedsHuman);
        assert!(t.section(sections::ESCALATIONS).unwrap().contains("I didn't send it on"));
        // You still decide.
        apply_human(&mut t, HumanAction::ResolveEscalation { choice: Some(0), note: String::new() }, &rules).unwrap();
        assert_eq!(t.meta.status, Status::MergeReview);
    }

    #[test]
    fn your_words_in_the_chat_let_an_agent_answer_a_repeated_problem() {
        let rules = Rules::default();
        let failed = || Escalation::system("The agent run failed: x", "Retry?", vec![Choice::new("Retry", "", None)]);
        let mut t = ticket(Status::InProgress);
        escalate(&mut t, Status::ChangesRequested, failed()).unwrap();
        apply_human(&mut t, HumanAction::ResolveEscalation { choice: Some(0), note: String::new() }, &rules).unwrap();
        move_to(&mut t, Status::InProgress).unwrap();
        escalate(&mut t, Status::ChangesRequested, failed()).unwrap();
        assert_eq!(t.meta.escalation.as_ref().unwrap().repeats, 1);

        let answer = || Outcome::Resolve { choice: None, decision: "Remove the ignore rule first.".into() };
        apply_human(&mut t, HumanAction::Chat { text: "The ignore rule is the cause.".into() }, &rules).unwrap();
        apply_chat(&mut t, Role::Coder, answer(), &rules).unwrap();
        assert_eq!(t.meta.status, Status::ChangesRequested, "you said what changes, so it goes on");

        // Raised once more: your earlier words belong to the last round.
        move_to(&mut t, Status::InProgress).unwrap();
        escalate(&mut t, Status::ChangesRequested, failed()).unwrap();
        apply_chat(&mut t, Role::Coder, answer(), &rules).unwrap();
        assert_eq!(t.meta.status, Status::NeedsHuman);
    }

    #[test]
    fn dibber_retries_its_own_failed_merge_with_the_approval_standing() {
        let rules = Rules::default();
        let mut t = ticket(Status::Merging);
        let e = Escalation::system("Merging didn't happen: x", "Retry?", vec![]);
        escalate(&mut t, Status::MergeReview, e).unwrap();
        assert_eq!(retry_merge(&mut t, "handled now", &rules).unwrap(), Effect::StartMerge);
        assert_eq!((t.meta.status, t.meta.escalation.is_none()), (Status::Merging, true));
        assert!(retry_merge(&mut ticket(Status::Todo), "", &rules).is_err());
    }

    #[test]
    fn an_approved_spec_with_no_tickets_closes_the_request() {
        let rules = Rules::default();
        let mut r = Ticket::new("R-001", "Rename the config", Kind::Request, Status::Intake);
        start_claim(&mut r).unwrap();
        let spec = SpecProposal {
            user_story: "As a maintainer...".into(),
            scenarios: "Scenario: already shipped".into(),
            tickets: vec![],
            assumptions: vec![],
            research: vec![],
            images: None,
        };
        apply_outcome(&mut r, Outcome::ProposeSpec(Box::new(spec)), &rules).unwrap();
        assert!(r.section(sections::PROPOSED_TICKETS).unwrap().contains("nothing is left to build"));
        let fx = apply_human(&mut r, HumanAction::ApproveSpec { note: String::new() }, &rules).unwrap();
        assert_eq!((r.meta.status, fx), (Status::Done, Effect::None));
        assert!(r.section(sections::SUMMARY).unwrap().contains(NOTHING_TO_BUILD));
    }

    #[test]
    fn what_the_product_manager_asked_for_is_found_in_the_review_log() {
        let mut t = ticket(Status::MergeReview);
        let said = "Compare transactions, not files.\n\nAlso on a second import.";
        apply_human(&mut t, HumanAction::RequestChanges { comment: said.into() }, &Rules::default()).unwrap();
        t.append_section(sections::REVIEW_LOG, "**Round 2: approved**\n\nNot theirs.");
        assert_eq!(pm_requests(&t), vec![said.to_string()]);
        // The same from the review screen.
        t.meta.status = Status::MergeReview;
        let on_screen = HumanAction::FinishReview {
            verdict: ReviewVerdict::RequestChanges,
            comments: vec![ReviewComment { file: "a.py".into(), line: 3, end_line: None, body: "Use cents".into() }],
            note: "Round up".into(),
        };
        apply_human(&mut t, on_screen, &Rules::default()).unwrap();
        let both = pm_requests(&t);
        assert!(both.len() == 2 && both[1].contains("Round up") && both[1].contains("Use cents"), "{both:?}");
        assert!(pm_requests(&ticket(Status::Todo)).is_empty());
    }

    #[test]
    fn an_approval_stands_until_something_new_shows_up() {
        let rules = Rules::default();
        let now = |risks: &[&str], assumptions: &[&str]| Approval {
            risks: risks.iter().map(|s| s.to_string()).collect(),
            assumptions: assumptions.iter().map(|s| s.to_string()).collect(),
            given: false,
        };
        let conflict = |t: &mut Ticket| {
            apply_merge_result(t, Err("CONFLICT".into()), &rules).unwrap();
            t.meta.status = Status::MergeReview; // fixed and reviewed again
        };
        let mut t = ticket(Status::MergeReview);
        assert_eq!(approval_stands(&mut t, now(&["it's a bug fix"], &["A1"]), &rules), Err(vec![]), "not approved yet");
        apply_human(&mut t, HumanAction::ApproveMerge, &rules).unwrap();
        conflict(&mut t);
        // It holds for one conflict after another.
        for _ in 0..2 {
            let fx = approval_stands(&mut t, now(&["it's a bug fix"], &["A1"]), &rules);
            assert_eq!((fx, t.meta.status), (Ok(Effect::StartMerge), Status::Merging));
            t.meta.merge_attempts = 0;
            conflict(&mut t);
        }
        let new = approval_stands(&mut t, now(&["it adds no tests"], &["A1", "A2"]), &rules).unwrap_err();
        assert!(new[0] == "it adds no tests" && new[1].contains("a new assumption"), "{new:?}");
        assert_eq!(t.meta.status, Status::MergeReview);
        // Your own change request ends it.
        apply_human(&mut t, HumanAction::ApproveMerge, &rules).unwrap();
        conflict(&mut t);
        apply_human(&mut t, HumanAction::RequestChanges { comment: "no".into() }, &rules).unwrap();
        t.meta.status = Status::MergeReview;
        assert_eq!(approval_stands(&mut t, now(&[], &[]), &rules), Err(vec![]));
    }

    #[test]
    fn merge_conflict_goes_back_to_coder() {
        let mut t = ticket(Status::MergeReview);
        apply_human(&mut t, HumanAction::ApproveMerge, &Rules::default()).unwrap();
        let rules = Rules { max_merge_attempts: 1, ..Rules::default() };
        apply_merge_result(&mut t, Err("CONFLICT in src/lib.rs".into()), &rules).unwrap();
        assert_eq!(t.meta.status, Status::ChangesRequested);
        assert_eq!((t.meta.merge_attempts, t.meta.open_items.clone()), (1, vec!["M1".to_string()]));
        assert!(t.section(sections::REVIEW_LOG).unwrap().contains("**M1** [BLOCKING]"));

        // The next conflict is one too many: the human decides.
        t.meta.status = Status::Merging;
        apply_merge_result(&mut t, Err("CONFLICT again".into()), &rules).unwrap();
        assert_eq!(t.meta.status, Status::NeedsHuman);
        assert_eq!(t.meta.resume_status, Some(Status::ChangesRequested));

        t.meta.status = Status::Merging;
        apply_merge_result(&mut t, Ok("abc".into()), &rules).unwrap();
        assert_eq!(t.meta.merge_attempts, 0);
    }
}
