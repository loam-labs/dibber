//! A ticket is a self-contained Markdown file: YAML frontmatter + `## Section`s.
//!
//! It is the *only* memory an agent gets. If a fresh agent could not do the
//! work from this file alone, the ticket is missing information.

use anyhow::{Context, Result, bail};
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

use crate::escalation::{Escalation, Question};

/// Well-known section headings, in the order they appear in a new ticket.
pub mod sections {
    /// Heading of the user story section.
    pub const USER_STORY: &str = "User story";
    /// Heading of the goal section.
    pub const GOAL: &str = "Goal";
    /// Heading of the acceptance (BDD scenarios) section.
    pub const ACCEPTANCE: &str = "Acceptance (BDD)";
    /// Heading of the context and pointers section.
    pub const CONTEXT: &str = "Context / Pointers";
    /// Facts the refiner looked up, with source and date (see `research.rs`).
    pub const RESEARCH: &str = "Research";
    /// A skill proposal's text, indented (the file in `skills/proposed/` is what gets applied).
    pub const SKILL_DRAFT: &str = "Skill draft";
    /// An onboarding proposal: what was checked and what will be written (see `onboarding.rs`).
    pub const SETUP: &str = "Proposed setup";
    /// An onboarding proposal's AGENTS.md draft, indented.
    pub const AGENTS_DRAFT: &str = "AGENTS.md draft";
    /// An onboarding proposal's `devcontainer.json` draft, indented.
    pub const DEVCONTAINER_DRAFT: &str = "devcontainer.json draft";
    /// An onboarding proposal's `.dibber/product.md` draft, indented.
    pub const PRODUCT_DRAFT: &str = "product.md draft";
    /// Heading of the conversation section.
    pub const CONVERSATION: &str = "Conversation";
    /// The refiner's proposed fan-out, awaiting the human's spec approval.
    pub const PROPOSED_TICKETS: &str = "Proposed tickets";
    /// Heading of the work log section.
    pub const WORK_LOG: &str = "Work log";
    /// Before/after screenshots per round (see `shots.rs`).
    pub const SCREENSHOTS: &str = "Screenshots";
    /// The images it needs or makes, and what each look said (see `assets/`).
    pub const IMAGES: &str = "Images";
    /// Heading of the review log section.
    pub const REVIEW_LOG: &str = "Review log";
    /// Heading of the escalations section.
    pub const ESCALATIONS: &str = "Escalations";
    /// Out-of-scope bugs and improvements noticed while working (see `Lead`).
    pub const FOLLOW_UPS: &str = "Follow-ups";
    /// What agents decided instead of asking (see `assumptions.rs`), rendered from the ledger.
    pub const ASSUMPTIONS: &str = "Assumptions";
    /// A request's walkthrough card: did each scenario work on the merged base
    /// (see `walkthrough.rs`).
    pub const WALKTHROUGH: &str = "Walkthrough";
    /// Heading of the summary section.
    pub const SUMMARY: &str = "Summary";

    /// Every section heading, in the order they are written.
    pub const ALL: &[&str] = &[
        USER_STORY,
        GOAL,
        ACCEPTANCE,
        CONTEXT,
        RESEARCH,
        SKILL_DRAFT,
        SETUP,
        AGENTS_DRAFT,
        DEVCONTAINER_DRAFT,
        CONVERSATION,
        PROPOSED_TICKETS,
        IMAGES,
        WORK_LOG,
        SCREENSHOTS,
        REVIEW_LOG,
        ESCALATIONS,
        FOLLOW_UPS,
        ASSUMPTIONS,
        WALKTHROUGH,
        SUMMARY,
    ];
}

/// What approving a skill proposal does.
#[derive(Serialize, Deserialize, Clone, Copy, PartialEq, Eq, Debug)]
#[serde(rename_all = "snake_case")]
pub enum SkillAction {
    /// A new project skill, on trial.
    Add,
    /// Replace a project skill's text.
    Update,
    /// Its trial went well: mark it kept.
    Keep,
    /// Retire it (project skill: moved to `retired/`; built-in or global:
    /// listed in `[skills] disabled`).
    Retire,
}

impl SkillAction {
    /// The button text for the skill action.
    pub fn label(self) -> &'static str {
        match self {
            SkillAction::Add => "Add skill",
            SkillAction::Update => "Update skill",
            SkillAction::Keep => "Keep skill",
            SkillAction::Retire => "Retire skill",
        }
    }
}

/// A proposed change to a skill, carried by a ticket.
#[derive(Serialize, Deserialize, Clone, PartialEq, Debug)]
pub struct SkillChange {
    pub name: String,
    pub action: SkillAction,
}

/// What you had in front of you at a merge review, and whether you approved it.
/// While nothing in here has grown, your approval outlives a conflict fix.
#[derive(Serialize, Deserialize, Clone, PartialEq, Debug, Default)]
pub struct Approval {
    /// The risks that are about the work itself (`autonomy::lasting`).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub risks: Vec<String>,
    /// Ids of the ticket's assumptions.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub assumptions: Vec<String>,
    /// You approved it.
    #[serde(default)]
    pub given: bool,
}

/// What a ticket is: a request, a task, a chore and so on.
#[derive(Serialize, Deserialize, Clone, Copy, PartialEq, Eq, Debug, Hash)]
#[serde(rename_all = "snake_case")]
pub enum Kind {
    /// A raw user ask (R-xxx). Gets refined into BDD, then fans out into tasks.
    Request,
    /// A unit of code work (T-xxx).
    Task,
    /// Docs-only work, usually opened by the docs gardener.
    Chore,
    /// A dreamer/retro idea waiting in the backlog for the human to promote.
    Proposal,
    /// Images an image model makes in a pass (see `assets/`).
    Asset,
}

impl Kind {
    /// The prefix of ids of this kind (`T` for tasks, and so on).
    pub fn id_prefix(self) -> &'static str {
        match self {
            Kind::Request => "R",
            Kind::Task | Kind::Chore | Kind::Proposal | Kind::Asset => "T",
        }
    }
}

/// Every status a ticket can be in. Which moves are legal lives in `workflow.rs`.
#[derive(Serialize, Deserialize, Clone, Copy, PartialEq, Eq, Debug, Hash, PartialOrd, Ord)]
#[serde(rename_all = "snake_case")]
pub enum Status {
    Backlog,
    // --- request lifecycle ---
    Intake,
    Refining,
    AwaitingUser,
    SpecReview,
    FannedOut,
    /// All its tickets are done: the tester walked its scenarios on the
    /// merged base, and the human decides whether the request worked.
    Acceptance,
    // --- task lifecycle ---
    Todo,
    InProgress,
    Review,
    InReview,
    ChangesRequested,
    MergeReview,
    Merging,
    // --- shared ---
    NeedsHuman,
    Done,
    Dismissed,
}

impl Status {
    /// The status as it is written in a ticket's front matter.
    pub fn as_str(self) -> &'static str {
        match self {
            Status::Backlog => "backlog",
            Status::Intake => "intake",
            Status::Refining => "refining",
            Status::AwaitingUser => "awaiting_user",
            Status::SpecReview => "spec_review",
            Status::FannedOut => "fanned_out",
            Status::Acceptance => "acceptance",
            Status::Todo => "todo",
            Status::InProgress => "in_progress",
            Status::Review => "review",
            Status::InReview => "in_review",
            Status::ChangesRequested => "changes_requested",
            Status::MergeReview => "merge_review",
            Status::Merging => "merging",
            Status::NeedsHuman => "needs_human",
            Status::Done => "done",
            Status::Dismissed => "dismissed",
        }
    }
}

impl std::fmt::Display for Status {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

/// T-shirt size, set by the refiner. Drives forecasting and priority.
#[derive(Serialize, Deserialize, Clone, Copy, PartialEq, Eq, Debug, Hash, PartialOrd, Ord)]
pub enum Size {
    XS,
    S,
    M,
    L,
}

impl Size {
    /// Relative effort used by the priority score.
    pub fn points(self) -> f32 {
        match self {
            Size::XS => 1.0,
            Size::S => 2.0,
            Size::M => 3.0,
            Size::L => 5.0,
        }
    }
}

/// Something out of a ticket's scope that a coder or reviewer noticed: a bug
/// that was there before the change, or an improvement. Leads wait on the
/// ticket where they were found until the dreamer proposes them for the
/// backlog or skips them.
#[derive(Serialize, Deserialize, Clone, PartialEq, Debug)]
pub struct Lead {
    /// `F1`, `F2`... within the ticket; `T-002/F1` across the board.
    pub id: String,
    pub kind: LeadKind,
    pub title: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub file: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub line: Option<u32>,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub note: String,
    /// Flagged by the reviewer as worth your eyes before merging.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub risk: bool,
    /// The role that noticed it.
    pub from: String,
    #[serde(default)]
    pub status: LeadStatus,
    /// The proposal it became, or why it was skipped.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub resolution: String,
}

/// What a lead points at: a bug or an improvement.
#[derive(Serialize, Deserialize, Clone, Copy, PartialEq, Eq, Debug)]
#[serde(rename_all = "snake_case")]
pub enum LeadKind {
    Bug,
    Improvement,
}

/// Where a lead stands.
#[derive(Serialize, Deserialize, Clone, Copy, PartialEq, Eq, Debug, Default)]
#[serde(rename_all = "snake_case")]
pub enum LeadStatus {
    #[default]
    Open,
    Proposed,
    Skipped,
}

impl Lead {
    /// One line for humans and the dreamer.
    pub fn line(&self) -> String {
        let kind = match self.kind {
            LeadKind::Bug => "Bug",
            LeadKind::Improvement => "Improvement",
        };
        let at = match (&self.file, self.line) {
            (Some(f), Some(l)) => format!(" in `{f}:{l}`"),
            (Some(f), None) => format!(" in `{f}`"),
            _ => String::new(),
        };
        let note = if self.note.trim().is_empty() { String::new() } else { format!(": {}", self.note.trim()) };
        format!("{}{note}. {kind}{at}, noted by the {}.", self.title.trim(), self.from)
    }
}

/// How much a ticket matters: value, risk and confidence.
#[derive(Serialize, Deserialize, Clone, PartialEq, Debug, Default)]
pub struct Priority {
    /// User impact, 1-5, judged from the end user's point of view.
    pub value: u8,
    /// Risk/urgency, 0-5 (bugs/security score high).
    pub risk: u8,
    /// How sure the proposer is about value and effort, 0.0-1.0.
    pub confidence: f32,
    /// Manual position set by the human; wins over the computed score.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rank_override: Option<u32>,
    /// Bugs and security issues get a risk floor (see `priority.rs`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub class: Option<PriorityClass>,
}

/// A kind of work that is prioritized specially: a bug or a security issue.
#[derive(Serialize, Deserialize, Clone, Copy, PartialEq, Eq, Debug)]
#[serde(rename_all = "snake_case")]
pub enum PriorityClass {
    Bug,
    Security,
}

/// The numbers of a request's walkthrough (the card itself is the `Walkthrough` section).
#[derive(Serialize, Deserialize, Clone, PartialEq, Debug, Default)]
pub struct WalkthroughSummary {
    /// Scenarios that passed, out of `total`.
    pub passed: usize,
    pub total: usize,
    /// The scenarios that didn't (their text), for the reply's follow-up request.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub failed: Vec<String>,
    /// Why the walkthrough couldn't run (then there are no numbers to trust).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

impl WalkthroughSummary {
    /// Every scenario was shown to work.
    pub fn all_passed(&self) -> bool {
        self.error.is_none() && self.total > 0 && self.passed == self.total
    }

    /// "3 of 4 scenarios passed", or why there is no answer.
    pub fn line(&self) -> String {
        match &self.error {
            Some(e) => format!("The walkthrough couldn't run: {e}"),
            None => format!("{} of {} scenarios passed", self.passed, self.total),
        }
    }
}

/// The YAML frontmatter.
#[derive(Serialize, Deserialize, Clone, PartialEq, Debug)]
pub struct Meta {
    pub id: String,
    pub title: String,
    pub kind: Kind,
    pub status: Status,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub depends_on: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub branch: Option<String>,
    /// Pull request URL, with `merge = "github_pr"`, once one is open.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pr: Option<String>,
    /// Id of the last GitHub review of that PR Dibber has handled.
    #[serde(default, skip_serializing_if = "is_zero_u64")]
    pub pr_review_seen: u64,
    #[serde(default, skip_serializing_if = "is_zero")]
    pub review_round: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub size: Option<Size>,
    /// Model tier name (see `[tiers]` in config). None = the role's default.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tier: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub priority: Option<Priority>,
    /// The product goal this serves (`G2`, from `.dibber/product.md`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub goal: Option<String>,
    /// Set while an agent is working on the ticket: the queued status it was
    /// claimed from. Used to release the claim (crash, cancel) cleanly.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub claimed_from: Option<Status>,
    /// The open question for the human while status is `needs_human`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub escalation: Option<Escalation>,
    /// The refiner's open questions while status is `awaiting_user`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub questions: Vec<Question>,
    /// Where an escalation returns to when resolved with "carry on".
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resume_status: Option<Status>,
    /// Blocking review items (`B1`...) the coder must answer on its next submit.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub open_items: Vec<String>,
    /// Times the branch went back to the coder because it no longer merged
    /// (reset once merged). Past `max_merge_attempts` the human decides.
    #[serde(default, skip_serializing_if = "is_zero")]
    pub merge_attempts: u32,
    /// Out-of-scope bugs and improvements noticed while working on this ticket.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub follow_ups: Vec<Lead>,
    /// The latest red-green proof of the coder's tests (`tdd.rs`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub red_green: Option<crate::tdd::Verdict>,
    /// On a skillsmith proposal: the change to `.dibber/skills/` that
    /// approving it makes (see `skillsmith.rs`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub skill: Option<SkillChange>,
    /// On an onboarding proposal: the settings and AGENTS.md draft that
    /// approving it writes (see `onboarding.rs`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub setup: Option<crate::onboarding::SetupDraft>,
    /// On a trust card: the loosening of an autonomy gate that approving it
    /// makes (see `trust.rs`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub trust: Option<crate::trust::Proposal>,
    /// The bug Dibber filed because the base branch's checks went red after
    /// a merge. While one is open, other merges wait (see `trunk` in the orchestrator).
    #[serde(default, skip_serializing_if = "is_false")]
    pub trunk_fix: bool,
    /// The task Dibber filed because the setup run kept failing: the base's
    /// setup fingerprint it was filed for. While open, setup waits for it
    /// (see `onboarding::fix_for`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub setup_fix: Option<String>,
    /// In merge review: the files that would conflict with the base branch, so
    /// you know before you approve. Looked at again after every merge.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub conflicts: Vec<String>,
    /// What you saw at the last merge review (`workflow::approval_stands`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub approval: Option<Approval>,
    /// It was approved, and then reviewed once more together with work that
    /// merged meanwhile. Once per ticket, so a busy board doesn't go round in circles.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub tried_together: bool,
    /// Local merges: the branch commit whose checks (run after Dibber merged
    /// the base into the branch) haven't answered yet. Survives a restart, so
    /// an interrupted check is run again instead of being skipped. On a
    /// merged trunk-fix ticket it is "_trunk": the base check that confirms
    /// the fix hasn't answered yet.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub checks_owed: Option<String>,
    /// On a request in acceptance: how its walkthrough went. None = the walkthrough hasn't
    /// run yet (the scheduler starts it); "Walk through it again" clears it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub walkthrough: Option<WalkthroughSummary>,
    /// How often Dibber made tickets from what a walkthrough of this request found.
    #[serde(default, skip_serializing_if = "is_zero")]
    pub walkthrough_fixes: u32,
    /// Off the board: a finished ticket filed under `.dibber/archive/`
    /// (see `archive.rs`). Its file and history are kept.
    #[serde(default, skip_serializing_if = "is_false")]
    pub archived: bool,
    /// Coder runs that ran out of turns and were continued without asking
    /// you (see `workflow::continue_after_budget`).
    #[serde(default, skip_serializing_if = "is_zero")]
    pub continuations: u32,
    /// On a request: the images planned for it. On an asset ticket: the ones
    /// it makes, and how far each is.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub assets: Option<crate::assets::ledger::AssetSet>,
    pub created: DateTime<Utc>,
    pub updated: DateTime<Utc>,
}

fn is_zero(n: &u32) -> bool {
    *n == 0
}

fn is_zero_u64(n: &u64) -> bool {
    *n == 0
}

fn is_false(b: &bool) -> bool {
    !*b
}

/// One `##` section of a ticket's body.
#[derive(Clone, PartialEq, Debug)]
pub struct Section {
    pub heading: String,
    pub body: String,
}

/// A ticket: front matter (`meta`) plus its body sections.
#[derive(Clone, PartialEq, Debug)]
pub struct Ticket {
    pub meta: Meta,
    pub sections: Vec<Section>,
}

impl Ticket {
    /// A new ticket with the given id, title, kind and status.
    pub fn new(id: impl Into<String>, title: impl Into<String>, kind: Kind, status: Status) -> Self {
        let now = Utc::now();
        Self {
            meta: Meta {
                id: id.into(),
                title: title.into(),
                kind,
                status,
                parent: None,
                depends_on: vec![],
                branch: None,
                pr: None,
                pr_review_seen: 0,
                review_round: 0,
                size: None,
                tier: None,
                priority: None,
                goal: None,
                claimed_from: None,
                escalation: None,
                questions: vec![],
                resume_status: None,
                open_items: vec![],
                merge_attempts: 0,
                follow_ups: vec![],
                red_green: None,
                skill: None,
                setup: None,
                trust: None,
                trunk_fix: false,
                conflicts: vec![],
                approval: None,
                tried_together: false,
                setup_fix: None,
                checks_owed: None,
                walkthrough: None,
                walkthrough_fixes: 0,
                archived: false,
                continuations: 0,
                assets: None,
                created: now,
                updated: now,
            },
            sections: vec![],
        }
    }

    /// The ticket's id.
    pub fn id(&self) -> &str {
        &self.meta.id
    }

    /// The body of the section with this heading, if present.
    pub fn section(&self, heading: &str) -> Option<&str> {
        self.sections.iter().find(|s| s.heading == heading).map(|s| s.body.as_str())
    }

    /// Replace a section's body, creating the section in canonical order if missing.
    pub fn set_section(&mut self, heading: &str, body: impl Into<String>) {
        let body = body.into().trim().to_string();
        if let Some(s) = self.sections.iter_mut().find(|s| s.heading == heading) {
            s.body = body;
            return;
        }
        let rank = |h: &str| sections::ALL.iter().position(|x| *x == h).unwrap_or(usize::MAX);
        let my_rank = rank(heading);
        let at = self.sections.iter().position(|s| rank(&s.heading) > my_rank).unwrap_or(self.sections.len());
        self.sections.insert(at, Section { heading: heading.to_string(), body });
    }

    /// Append a block (separated by a blank line) to a section. Logs only grow.
    pub fn append_section(&mut self, heading: &str, block: &str) {
        let existing = self.section(heading).unwrap_or("").to_string();
        let joined =
            if existing.is_empty() { block.trim().to_string() } else { format!("{existing}\n\n{}", block.trim()) };
        self.set_section(heading, joined);
    }

    /// Set the updated time to now.
    pub fn touch(&mut self) {
        self.meta.updated = Utc::now();
    }

    // ---------- (de)serialization ----------

    /// The ticket as the markdown file written to disk.
    pub fn to_markdown(&self) -> String {
        let yaml = serde_yaml::to_string(&self.meta).expect("ticket meta always serializes");
        let mut out = format!("---\n{yaml}---\n\n# {}\n", self.meta.title);
        for s in &self.sections {
            out.push_str(&format!("\n## {}\n\n", s.heading));
            if !s.body.is_empty() {
                out.push_str(&s.body);
                out.push('\n');
            }
        }
        out
    }

    /// Parse a ticket from its markdown file.
    pub fn parse(text: &str) -> Result<Self> {
        let text = text.replace("\r\n", "\n");
        let rest = text.strip_prefix("---\n").context("ticket must start with '---' frontmatter")?;
        let Some(end) = rest.find("\n---\n") else {
            bail!("unterminated frontmatter");
        };
        let meta: Meta = serde_yaml::from_str(&rest[..end]).context("bad ticket frontmatter")?;
        let body = &rest[end + "\n---\n".len()..];

        let mut sections: Vec<Section> = vec![];
        for line in body.lines() {
            if let Some(h) = line.strip_prefix("## ") {
                sections.push(Section { heading: h.trim().to_string(), body: String::new() });
            } else if let Some(cur) = sections.last_mut() {
                cur.body.push_str(line);
                cur.body.push('\n');
            }
            // Text before the first `##` (the `# Title` line) is derived from meta.
        }
        for s in &mut sections {
            s.body = s.body.trim().to_string();
        }
        Ok(Self { meta, sections })
    }
}

/// The text's first sentence, cut at a word when longer than `max` chars.
pub fn first_sentence(text: &str, max: usize) -> String {
    let mut end = text.len();
    for (i, _) in text.match_indices(". ") {
        let before = &text[..i];
        if !(before.ends_with("e.g") || before.ends_with("i.e") || before.ends_with("etc")) {
            end = i + 1;
            break;
        }
    }
    let sentence = text[..end].trim();
    if sentence.chars().count() <= max {
        return sentence.to_string();
    }
    let cut: String = sentence.chars().take(max).collect();
    let cut = cut.rsplit_once(' ').map_or(cut.as_str(), |(head, _)| head);
    format!("{}…", cut.trim_end_matches([',', ';', ':']))
}

/// A request's title when the PM gave none: its first sentence, without the
/// full stop, so it reads as a name and not a cut-off line.
pub fn request_title(text: &str) -> String {
    let flat = text.split_whitespace().collect::<Vec<_>>().join(" ");
    let title = first_sentence(&flat, 60);
    let title = title.strip_suffix('.').unwrap_or(&title).trim();
    if title.is_empty() { "Request".into() } else { title.to_string() }
}

/// Text copied out of a terminal can carry its frame: a `│` gutter at the
/// start of every line, and the indent under it. When every non-blank line
/// has the same gutter, it is taken out, along with the indent they share.
pub fn clean_pasted(text: &str) -> String {
    const GUTTERS: [char; 4] = ['│', '┃', '║', '▏'];
    let lines: Vec<&str> = text.lines().collect();
    let filled: Vec<&str> = lines.iter().map(|l| l.trim_start()).filter(|l| !l.is_empty()).collect();
    let gutter = filled.first().and_then(|l| l.chars().next()).filter(|c| GUTTERS.contains(c));
    let lines: Vec<&str> = match gutter {
        Some(g) if filled.iter().all(|l| l.starts_with(g)) => {
            lines.iter().map(|l| l.trim_start().strip_prefix(g).unwrap_or("")).collect()
        }
        _ => lines,
    };
    let indent =
        lines.iter().filter(|l| !l.trim().is_empty()).map(|l| l.len() - l.trim_start().len()).min().unwrap_or(0);
    let mut out: Vec<&str> = lines.iter().map(|l| if l.trim().is_empty() { "" } else { &l[indent..] }).collect();
    // A first line typed right after the gutter has less indent than the rest.
    if indent == 0 && lines.len() > 1 {
        let rest = lines[1..].iter().filter(|l| !l.trim().is_empty()).map(|l| l.len() - l.trim_start().len()).min();
        if let Some(rest) = rest.filter(|&r| r > 0) {
            for l in out.iter_mut().skip(1) {
                if !l.trim().is_empty() {
                    *l = &l[rest.min(l.len() - l.trim_start().len())..];
                }
            }
        }
    }
    out.join("\n").trim().to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample() -> Ticket {
        let mut t = Ticket::new("T-012", "Show login error", Kind::Task, Status::Todo);
        t.meta.parent = Some("R-003".into());
        t.meta.depends_on = vec!["T-011".into()];
        t.meta.size = Some(Size::S);
        t.meta.priority = Some(Priority {
            value: 4,
            risk: 2,
            confidence: 0.75,
            rank_override: Some(2),
            class: Some(PriorityClass::Bug),
        });
        t.set_section(
            sections::ACCEPTANCE,
            "Scenario: bad credentials\n  GIVEN a user on /login\n  WHEN they submit a wrong password\n  THEN \"Invalid credentials\" is shown",
        );
        t.set_section(sections::USER_STORY, "As a user, I want a clear error, so that I can retry.");
        t
    }

    #[test]
    fn round_trips_through_markdown() {
        let t = sample();
        let md = t.to_markdown();
        let back = Ticket::parse(&md).unwrap();
        assert_eq!(back, t);
        // And is stable on a second pass.
        assert_eq!(back.to_markdown(), md);
    }

    #[test]
    fn sections_are_kept_in_canonical_order() {
        let t = sample();
        let headings: Vec<_> = t.sections.iter().map(|s| s.heading.as_str()).collect();
        assert_eq!(headings, vec![sections::USER_STORY, sections::ACCEPTANCE]);
    }

    #[test]
    fn append_grows_logs() {
        let mut t = sample();
        t.append_section(sections::REVIEW_LOG, "Round 1: missing test");
        t.append_section(sections::REVIEW_LOG, "Round 2: approved");
        assert_eq!(t.section(sections::REVIEW_LOG).unwrap(), "Round 1: missing test\n\nRound 2: approved");
    }

    #[test]
    fn parses_crlf_files_edited_on_windows() {
        let t = sample();
        let md = t.to_markdown().replace('\n', "\r\n");
        assert_eq!(Ticket::parse(&md).unwrap(), t);
    }

    #[test]
    fn rejects_missing_frontmatter() {
        assert!(Ticket::parse("# just a doc").is_err());
    }

    /// The coffee store's request, pasted from a terminal: a `│` gutter on
    /// every line, and a title cut off at 60 chars mid-sentence.
    #[test]
    fn a_pasted_request_loses_its_terminal_frame_and_gets_a_sentence_title() {
        let pasted = "│ Build an online store for a small coffee roastery. Shoppers can browse\n \
                      │ the catalog with filters.\n │\n │ Seed eight products.";
        let text = clean_pasted(pasted);
        assert_eq!(
            text,
            "Build an online store for a small coffee roastery. Shoppers can browse\nthe catalog with filters.\n\nSeed eight products."
        );
        assert_eq!(request_title(&text), "Build an online store for a small coffee roastery");
        // The same request typed with an indented continuation, and no gutter.
        let typed = "Build a store. Shoppers can\n   browse it.";
        assert_eq!(clean_pasted(typed), "Build a store. Shoppers can\nbrowse it.");
        assert_eq!(clean_pasted("Fix the | in the menu"), "Fix the | in the menu");
        assert_eq!(request_title(&"word ".repeat(30)).chars().count(), 60);
    }
}
