//! The autonomy dial: which specs and merges Dibber approves for you.
//!
//! Your attention is the scarcest thing on the team, so a gate only waits
//! for you when something about the work is risky. Each gate in `[autonomy]`
//! (project.toml) is one of:
//!
//! - `always`: always wait for you (projects made before the dial have this)
//! - `risky`: wait only when a risk signal fires (new projects start here)
//! - `never`: approve whatever the agents approved
//!
//! The `acceptance` gate (is a finished request accepted for you?) is the
//! exception to "never": a walkthrough where a scenario failed, or that couldn't run,
//! always waits, because there is nothing to accept.
//!
//! Risk comes from cheap deterministic signals, never from a model's opinion:
//! size, bug/security class, sensitive paths in the diff, tests that the
//! red-green proof (`tdd.rs`) found missing or toothless, a ticket that went
//! several review rounds or was escalated, work you sent back before, and a
//! project with no checks to prove anything works, and a diff that weakens
//! the tests (assertions removed, tests skipped or focused, the checks
//! edited). The reasons a gate waits are written on the ticket, so you can
//! see why it needs you.
//!
//! A merge's reasons are grouped into four named [`Dimension`]s, so you see
//! at a glance what kind of risk it is: damage, blast radius, complexity,
//! and reversibility. Anything unknown (no size, a diff that couldn't be
//! read) counts as a risk, never as safe.

use globset::{GlobBuilder, GlobMatcher};
use serde::{Deserialize, Serialize};

use crate::tdd::Verdict;
use crate::ticket::{PriorityClass, Size, Ticket, WalkthroughSummary, sections};
use crate::workflow::TicketDraft;

/// How a gate is handled: wait for you, or approve itself when it is safe.
#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq, Default)]
#[serde(rename_all = "snake_case")]
pub enum Gate {
    /// Always wait for you.
    #[default]
    Always,
    /// Wait for you only when a risk signal fires.
    Risky,
    /// Never wait: the agents' approval is enough.
    Never,
}

impl Gate {
    pub const ALL: [Gate; 3] = [Gate::Always, Gate::Risky, Gate::Never];

    /// As written in project.toml.
    pub fn as_str(self) -> &'static str {
        match self {
            Gate::Always => "always",
            Gate::Risky => "risky",
            Gate::Never => "never",
        }
    }
}

/// The per-project dial for which gates need you (`[autonomy]` in project.toml).
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
#[serde(default)]
pub struct Autonomy {
    /// Approving the refiner's spec (and the tickets it fans out into).
    pub spec_review: Gate,
    /// Approving a reviewer-approved change for merging.
    pub merge_review: Gate,
    /// Accepting a request whose walkthrough passed every scenario. Anything less
    /// than all passing always waits for you, whatever the gate says.
    pub acceptance: Gate,
    /// The biggest ticket that can pass a `risky` gate without you.
    pub max_size: Size,
    /// Globs (`**/migrations/**`, `*.lock`) for files whose change needs your
    /// eyes: schema, auth, CI, dependencies, infrastructure. A pattern
    /// without `/` matches a file name anywhere.
    pub sensitive_paths: Vec<String>,
    /// Approvals in a row (of one gate) after which Dibber proposes loosening
    /// it (`trust.rs`). 0 = never propose.
    pub trust_after: u32,
    /// While a gate approves for you, one item in this many still comes to
    /// you as a spot check. 0 = no spot checks.
    pub audit_one_in: u32,
    /// A change of more added plus removed lines than this waits for you.
    pub max_diff_lines: u32,
}

/// Facts about a piece of work that the ticket itself doesn't hold.
#[derive(Default, Clone, Debug)]
pub struct Signals {
    /// Lines added plus removed by the branch.
    pub lines_changed: usize,
    /// Files the branch deletes.
    pub deleted: Vec<String>,
    /// Unreviewed one-way assumptions on the ticket (reversible ones are only noted).
    pub one_way_open: usize,
    /// The request's forecast had too little history behind it (`forecast.rs`).
    pub low_forecast: bool,
    /// How the diff weakens the tests or checks ([`weakened_tests`]).
    pub weakened: Vec<String>,
}

/// What kind of risk a reason is (after Qodo's merge-risk model).
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Dimension {
    /// What breaks, and whether anything would notice: bug and security
    /// work, missing or weakened tests, a project with no checks.
    Damage,
    /// How far it reaches: diff size, ticket size, dependencies, CI, auth.
    BlastRadius,
    /// How hard it was to get right: review rounds, escalations, work sent
    /// back, unreviewed assumptions, an unsized ticket.
    Complexity,
    /// One-way doors: migrations, infrastructure, one-way assumptions.
    Reversibility,
}

impl Dimension {
    pub fn as_str(self) -> &'static str {
        match self {
            Dimension::Damage => "damage",
            Dimension::BlastRadius => "blast radius",
            Dimension::Complexity => "complexity",
            Dimension::Reversibility => "reversibility",
        }
    }
}

/// One reason a merge waits for you.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Risk {
    pub dim: Dimension,
    pub why: String,
}

fn risk(dim: Dimension, why: impl Into<String>) -> Risk {
    Risk { dim, why: why.into() }
}

/// The reasons that are about the work itself: what it touches, deletes or
/// leaves untested. How long it took and how many lines it has are left out,
/// because settling a conflict changes those without changing the work.
pub fn lasting(risks: &[Risk]) -> Vec<String> {
    risks
        .iter()
        .filter(|r| match r.dim {
            Dimension::Damage | Dimension::Reversibility => true,
            Dimension::BlastRadius => r.why.starts_with(SENSITIVE),
            Dimension::Complexity => false,
        })
        .map(|r| r.why.clone())
        .collect()
}

/// How the risk of touching [`Autonomy::sensitive_paths`] starts.
const SENSITIVE: &str = "it touches sensitive files";

/// The reasons, one line per dimension in a fixed order:
/// "damage: it's a bug fix and it adds no tests".
pub fn grouped(risks: &[Risk]) -> Vec<String> {
    let mut dims: Vec<Dimension> = risks.iter().map(|r| r.dim).collect();
    dims.sort();
    dims.dedup();
    dims.into_iter()
        .map(|d| {
            let whys: Vec<&str> = risks.iter().filter(|r| r.dim == d).map(|r| r.why.as_str()).collect();
            format!("{}: {}", d.as_str(), whys.join(" and "))
        })
        .collect()
}

/// How closely a person should look at a merge (after the review-lane
/// idea from code review practice): skim it, look at a few files, or read it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Lane {
    /// Nothing flagged: read the summary, skim the change.
    Auto,
    /// Something flagged: look at the files it names.
    Targeted,
    /// A one-way door, or risk on three or more fronts: read it all.
    Deep,
}

impl Lane {
    pub fn as_str(self) -> &'static str {
        match self {
            Lane::Auto => "auto",
            Lane::Targeted => "targeted",
            Lane::Deep => "deep",
        }
    }
}

/// The review lane for a merge, and the changed files to look at first.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ReviewPlan {
    pub lane: Lane,
    /// One-way files, then sensitive files, then files the reviewer
    /// flagged, then tests when damage is a risk. Only files the branch changes.
    pub look_here: Vec<String>,
}

/// Pick the lane from the merge's risks ([`merge_risk_list`]).
pub fn review_plan(t: &Ticket, risks: &[Risk], changed: &[String], a: &Autonomy) -> ReviewPlan {
    let mut dims: Vec<Dimension> = risks.iter().map(|r| r.dim).collect();
    dims.sort();
    dims.dedup();
    let lane = if risks.is_empty() {
        Lane::Auto
    } else if dims.contains(&Dimension::Reversibility) || dims.len() >= 3 {
        Lane::Deep
    } else {
        Lane::Targeted
    };
    let touched = sensitive(changed, &a.sensitive_paths);
    let one_way = sensitive(&touched, &ONE_WAY_PATHS.map(String::from));
    let mut look: Vec<String> = one_way.clone();
    look.extend(touched.into_iter().filter(|p| !one_way.contains(p)));
    look.extend(
        t.meta.follow_ups.iter().filter(|l| l.risk).filter_map(|l| l.file.clone()).filter(|f| changed.contains(f)),
    );
    if dims.contains(&Dimension::Damage) {
        look.extend(changed.iter().filter(|p| is_test_path(p)).cloned());
    }
    let mut seen = std::collections::HashSet::new();
    look.retain(|p| seen.insert(p.clone()));
    ReviewPlan { lane, look_here: look }
}

/// Sensitive paths that are one-way doors rather than a wide reach.
const ONE_WAY_PATHS: [&str; 3] = ["**/migrations/**", "**/terraform/**", "**/infra/**"];

impl Default for Autonomy {
    fn default() -> Self {
        Self {
            spec_review: Gate::Always,
            merge_review: Gate::Always,
            acceptance: Gate::Always,
            max_size: Size::S,
            trust_after: 10,
            audit_one_in: 5,
            max_diff_lines: 400,
            sensitive_paths: [
                // dependencies
                "Cargo.toml",
                "*.lock",
                "package.json",
                "package-lock.json",
                "pnpm-lock.yaml",
                "go.mod",
                "go.sum",
                "requirements*.txt",
                "pyproject.toml",
                "Gemfile",
                "*.csproj",
                // schema, auth, CI, infrastructure, secrets
                "**/migrations/**",
                "**/auth/**",
                "**/security/**",
                ".github/**",
                "Dockerfile",
                "docker-compose*.yml",
                "**/terraform/**",
                "**/infra/**",
                ".env*",
            ]
            .map(String::from)
            .to_vec(),
        }
    }
}

impl Autonomy {
    /// What a brand-new project gets: wait only for risky work.
    pub fn for_new_project() -> Self {
        Self { spec_review: Gate::Risky, merge_review: Gate::Risky, acceptance: Gate::Risky, ..Self::default() }
    }
}

/// Why a finished walkthrough should wait for you (empty = every scenario passed).
pub fn acceptance_risks(d: &WalkthroughSummary) -> Vec<String> {
    if let Some(e) = &d.error {
        return vec![format!("the walkthrough couldn't run ({e})")];
    }
    if d.total == 0 {
        return vec!["the request has no scenarios to show".into()];
    }
    if d.failed.is_empty() {
        return vec![];
    }
    vec![format!("{} of {} scenarios didn't pass: {}", d.failed.len(), d.total, d.failed.join("; "))]
}

/// Does the gate let this through without you?
pub fn passes(gate: Gate, risks: &[String]) -> bool {
    match gate {
        Gate::Always => false,
        Gate::Risky => risks.is_empty(),
        Gate::Never => true,
    }
}

/// Why a spec should wait for you (empty = nothing risky).
pub fn spec_risks(request: &Ticket, drafts: &[TicketDraft], x: &Signals, a: &Autonomy) -> Vec<String> {
    let mut out = assumption_risks(x);
    let big: Vec<String> =
        drafts.iter().filter(|d| d.size > a.max_size).map(|d| format!("\"{}\" ({:?})", d.title, d.size)).collect();
    if !big.is_empty() {
        out.push(format!("bigger than {:?}: {}", a.max_size, big.join(", ")));
    }
    let security = drafts.iter().any(|d| d.class == Some(PriorityClass::Security))
        || class(request) == Some(PriorityClass::Security);
    if security {
        out.push("it's security work".into());
    }
    if request.section(sections::CONVERSATION).is_some_and(|c| c.contains("**You (spec feedback):**")) {
        out.push("you sent back an earlier spec for it".into());
    }
    out
}

/// Why a reviewer-approved change should wait for you before merging.
/// `changed` are the paths the branch touches; `has_checks` says whether the
/// project has checks that prove the code works.
pub fn merge_risks(t: &Ticket, changed: &[String], has_checks: bool, x: &Signals, a: &Autonomy) -> Vec<String> {
    merge_risk_list(t, changed, has_checks, x, a).into_iter().map(|r| r.why).collect()
}

/// [`merge_risks`] with each reason's [`Dimension`].
pub fn merge_risk_list(t: &Ticket, changed: &[String], has_checks: bool, x: &Signals, a: &Autonomy) -> Vec<Risk> {
    use Dimension::*;
    let mut out = assumption_risk_list(x);
    if a.max_diff_lines > 0 && x.lines_changed > a.max_diff_lines as usize {
        out.push(risk(BlastRadius, format!("it changes {} lines (more than {})", x.lines_changed, a.max_diff_lines)));
    }
    let tests: Vec<&str> = x.deleted.iter().map(String::as_str).filter(|p| is_test_path(p)).collect();
    if !tests.is_empty() {
        let shown = tests.iter().take(5).copied().collect::<Vec<_>>().join(", ");
        out.push(risk(Damage, format!("it deletes test files: {shown}")));
    }
    for w in &x.weakened {
        out.push(risk(Damage, w.clone()));
    }
    match t.meta.size {
        Some(s) if s > a.max_size => {
            out.push(risk(BlastRadius, format!("it's size {s:?} (bigger than {:?})", a.max_size)))
        }
        None => out.push(risk(Complexity, "it has no size")),
        _ => {}
    }
    match class(t) {
        Some(PriorityClass::Security) => out.push(risk(Damage, "it's a security fix")),
        Some(PriorityClass::Bug) => out.push(risk(Damage, "it's a bug fix")),
        None => {}
    }
    let flagged: Vec<&str> =
        t.meta.follow_ups.iter().filter(|l| l.risk && l.from == "reviewer").map(|l| l.title.as_str()).collect();
    if !flagged.is_empty() {
        out.push(risk(Damage, format!("the reviewer flagged concerns: {}", flagged.join("; "))));
    }
    if !has_checks {
        out.push(risk(Damage, "the project has no checks, so nothing proves it works"));
    }
    if t.meta.review_round >= 2 {
        out.push(risk(Complexity, format!("coder and reviewer went {} rounds", t.meta.review_round + 1)));
    }
    if t.section(sections::ESCALATIONS).is_some_and(|s| !s.is_empty()) {
        out.push(risk(Complexity, "it was escalated to you along the way"));
    }
    if t.section(sections::REVIEW_LOG).is_some_and(|s| s.contains("**Product manager: changes requested**")) {
        out.push(risk(Complexity, "you sent it back before"));
    }
    match t.meta.red_green {
        Some(Verdict::NotRed) => out.push(risk(Damage, "its new tests pass without the change, so they don't test it")),
        Some(Verdict::NoTests) => out.push(risk(Damage, "it adds no tests")),
        _ => {}
    }
    let touched = sensitive(changed, &a.sensitive_paths);
    let one_way = sensitive(&touched, &ONE_WAY_PATHS.map(String::from));
    let wide: Vec<String> = touched.into_iter().filter(|p| !one_way.contains(p)).collect();
    if !one_way.is_empty() {
        out.push(risk(Reversibility, format!("it touches one-way files: {}", listed(&one_way))));
    }
    if !wide.is_empty() {
        out.push(risk(BlastRadius, format!("{SENSITIVE}: {}", listed(&wide))));
    }
    out
}

/// Up to five paths, then "and N more".
fn listed(paths: &[String]) -> String {
    let shown: Vec<&str> = paths.iter().take(5).map(String::as_str).collect();
    let more = if paths.len() > 5 { format!(" and {} more", paths.len() - 5) } else { String::new() };
    format!("{}{more}", shown.join(", "))
}

/// Unreviewed assumptions an agent made instead of asking you.
fn assumption_risks(x: &Signals) -> Vec<String> {
    assumption_risk_list(x).into_iter().map(|r| r.why).collect()
}

fn assumption_risk_list(x: &Signals) -> Vec<Risk> {
    use Dimension::*;
    let mut out = vec![];
    if x.low_forecast {
        out.push(risk(Complexity, "its forecast is low-confidence (too little history for its size)"));
    }
    if x.one_way_open > 0 {
        out.push(risk(Reversibility, format!("{} one-way assumption(s) you haven't reviewed", x.one_way_open)));
    }
    out
}

/// Ways a unified diff weakens the tests or the checks that guard merges:
/// assertions removed (net, outside deleted files, which count on their
/// own), tests skipped or focused (`.only` silently skips the rest), and
/// edits to `.dibber/project.toml`, which holds the checks. Plain text
/// patterns across common test frameworks; no language is assumed.
pub fn weakened_tests(diff: &str) -> Vec<String> {
    // Lowercase. Each must start a token: "xit(" matches "xit(" but not "exit(".
    const SKIPS: [&str; 20] = [
        "#[ignore",
        "it.skip(",
        "describe.skip(",
        "test.skip(",
        "it.only(",
        "describe.only(",
        "test.only(",
        "it.todo(",
        "test.todo(",
        "xit(",
        "xdescribe(",
        "xtest(",
        "fit(",
        "fdescribe(",
        "t.skip(",
        "@pytest.mark.skip",
        "@pytest.mark.xfail",
        "@unittest.skip",
        "@disabled",
        "@ignore",
    ];
    let is_assert = |l: &str| {
        let l = l.to_lowercase();
        l.contains("assert") || (l.contains("expect(") && !l.contains(".expect(")) || l.contains(".should")
    };
    let mut file = String::new();
    let mut deleted = false;
    let (mut removed, mut added) = (0usize, 0usize);
    let mut skipped: Vec<String> = vec![];
    let mut checks_edited = false;
    for line in diff.lines() {
        if let Some(paths) = line.strip_prefix("diff --git ") {
            file = paths.rsplit(" b/").next().unwrap_or(paths).to_string();
            deleted = false;
            checks_edited |= file == ".dibber/project.toml";
            continue;
        }
        if line.starts_with("+++ /dev/null") {
            deleted = true;
        }
        if line.starts_with("+++ ") || line.starts_with("--- ") {
            continue;
        }
        if let Some(l) = line.strip_prefix('-') {
            removed += usize::from(!deleted && is_assert(l));
        } else if let Some(l) = line.strip_prefix('+') {
            added += usize::from(is_assert(l));
            let low = l.to_lowercase();
            if SKIPS.iter().any(|s| starts_token(&low, s)) && !skipped.contains(&file) {
                skipped.push(file.clone());
            }
        }
    }
    let mut out = vec![];
    if removed > added {
        out.push(format!("it removes {} assertion(s) from the tests", removed - added));
    }
    if !skipped.is_empty() {
        out.push(format!("it skips or focuses tests in {}", listed(&skipped)));
    }
    if checks_edited {
        out.push("it edits .dibber/project.toml, where the checks live".into());
    }
    out
}

/// Does `pat` occur in `s` where it isn't the tail of a longer word?
fn starts_token(s: &str, pat: &str) -> bool {
    s.match_indices(pat).any(|(i, _)| {
        let prev = s[..i].chars().next_back();
        !prev.is_some_and(|c| c.is_alphanumeric() || c == '_' || c == '.')
    })
}

/// Does the path look like a test file or sit in a test folder?
pub fn is_test_path(path: &str) -> bool {
    let p = path.replace('\\', "/").to_lowercase();
    let name = p.rsplit('/').next().unwrap_or(&p);
    p.split('/').any(|d| matches!(d, "test" | "tests" | "__tests__" | "spec" | "specs"))
        || name.contains(".test.")
        || name.contains(".spec.")
        || name.contains("_test.")
        || name.starts_with("test_")
}

fn class(t: &Ticket) -> Option<PriorityClass> {
    t.meta.priority.as_ref().and_then(|p| p.class)
}

/// The changed paths that match a sensitive pattern.
fn sensitive(changed: &[String], patterns: &[String]) -> Vec<String> {
    let matchers: Vec<GlobMatcher> = patterns
        .iter()
        .filter_map(|p| {
            // A bare file name ("Cargo.toml", "*.lock") matches in any folder.
            let p = if p.contains('/') { p.clone() } else { format!("**/{p}") };
            GlobBuilder::new(&p).case_insensitive(true).literal_separator(true).build().ok()
        })
        .map(|g| g.compile_matcher())
        .collect();
    changed
        .iter()
        .filter(|path| {
            let path = path.replace('\\', "/");
            matchers.iter().any(|m| m.is_match(&path))
        })
        .cloned()
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ticket::{Kind, Priority, Status};

    fn task(size: Option<Size>) -> Ticket {
        let mut t = Ticket::new("T-001", "t", Kind::Task, Status::MergeReview);
        t.meta.size = size;
        t
    }

    fn draft(title: &str, size: Size) -> TicketDraft {
        TicketDraft {
            title: title.into(),
            user_story: String::new(),
            goal: String::new(),
            bdd: String::new(),
            pointers: String::new(),
            depends_on: vec![],
            size,
            tier: None,
            why_not_split: None,
            value: None,
            risk: None,
            confidence: None,
            class: None,
            goal_id: None,
        }
    }

    #[test]
    fn gates() {
        let risky = vec!["x".to_string()];
        assert!(!passes(Gate::Always, &[]));
        assert!(passes(Gate::Risky, &[]) && !passes(Gate::Risky, &risky));
        assert!(passes(Gate::Never, &risky));
    }

    #[test]
    fn small_checked_change_is_not_risky() {
        let a = Autonomy::for_new_project();
        let changed = vec!["src/game.js".to_string(), "tests/game.test.js".to_string()];
        assert_eq!(merge_risks(&task(Some(Size::S)), &changed, true, &Signals::default(), &a), Vec::<String>::new());
    }

    #[test]
    fn merge_risk_signals() {
        let a = Autonomy::default();
        let mut t = task(Some(Size::M));
        t.meta.priority = Some(Priority { class: Some(PriorityClass::Security), ..Priority::default() });
        t.meta.review_round = 2;
        t.meta.red_green = Some(Verdict::NotRed);
        t.set_section(sections::ESCALATIONS, "stuck");
        t.set_section(sections::REVIEW_LOG, "**Product manager: changes requested**\n\nno");
        let changed: Vec<String> =
            ["db/migrations/001.sql", "Cargo.lock", "web/package.json", "src/ok.rs"].map(String::from).to_vec();
        let r = merge_risks(&t, &changed, false, &Signals::default(), &a).join(" | ");
        for want in [
            "size M",
            "security fix",
            "no checks",
            "went 3 rounds",
            "don't test it",
            "escalated",
            "sent it back",
            "one-way files: db/migrations/001.sql",
            "sensitive files: Cargo.lock, web/package.json",
        ] {
            assert!(r.contains(want), "missing {want:?} in {r}");
        }
        let g = grouped(&merge_risk_list(&t, &changed, false, &Signals::default(), &a));
        let dims: Vec<&str> = g.iter().map(|l| l.split(':').next().unwrap()).collect();
        assert_eq!(dims, ["damage", "blast radius", "complexity", "reversibility"]);
        assert!(g[0].starts_with("damage: it's a security fix and the project has no checks"), "{g:?}");
        assert!(!r.contains("src/ok.rs"));
        assert!(merge_risks(&task(None), &[], true, &Signals::default(), &a)[0].contains("no size"));
    }

    #[test]
    fn a_low_confidence_forecast_is_a_risk() {
        let a = Autonomy::for_new_project();
        let t = task(Some(Size::S));
        assert!(merge_risks(&t, &[], true, &Signals::default(), &a).is_empty());
        let r = merge_risks(&t, &[], true, &Signals { low_forecast: true, ..Default::default() }, &a);
        assert!(r.join(" ").contains("low-confidence"), "{r:?}");
    }

    #[test]
    fn diff_size_deleted_tests_and_assumptions_are_risks() {
        let a = Autonomy::for_new_project();
        let t = task(Some(Size::S));
        let calm = Signals { lines_changed: 400, ..Default::default() };
        assert!(merge_risks(&t, &[], true, &calm, &a).is_empty());
        let x = Signals {
            lines_changed: 401,
            deleted: vec!["src/a.rs".into(), "tests/a_test.rs".into()],
            one_way_open: 1,
            ..Default::default()
        };
        let r = merge_risks(&t, &[], true, &x, &a).join(" | ");
        for want in ["one-way assumption", "401 lines", "deletes test files: tests/a_test.rs"] {
            assert!(r.contains(want), "missing {want:?} in {r}");
        }
        assert!(!r.contains("src/a.rs"));
        let req = Ticket::new("R-001", "r", Kind::Request, Status::SpecReview);
        assert!(spec_risks(&req, &[], &Signals { one_way_open: 1, ..Default::default() }, &a)[0].contains("one-way"));
        let off = Autonomy { max_diff_lines: 0, ..a };
        assert!(merge_risks(&t, &[], true, &Signals { lines_changed: 99999, ..Default::default() }, &off).is_empty());
    }

    #[test]
    fn reviewer_flagged_concerns_are_a_risk() {
        let a = Autonomy::for_new_project();
        let mut t = task(Some(Size::S));
        let lead = |risk: bool, from: &str| crate::ticket::Lead {
            id: "F1".into(),
            kind: crate::ticket::LeadKind::Bug,
            title: "Race on save".into(),
            file: None,
            line: None,
            note: String::new(),
            risk,
            from: from.into(),
            status: Default::default(),
            resolution: String::new(),
        };
        t.meta.follow_ups = vec![lead(false, "reviewer"), lead(true, "coder")];
        assert!(merge_risks(&t, &[], true, &Signals::default(), &a).is_empty());
        t.meta.follow_ups.push(lead(true, "reviewer"));
        let r = merge_risks(&t, &[], true, &Signals::default(), &a);
        assert_eq!(r, ["the reviewer flagged concerns: Race on save"]);
    }

    #[test]
    fn weakened_tests_are_a_damage_risk() {
        let diff = "\
diff --git a/tests/cart.test.js b/tests/cart.test.js
--- a/tests/cart.test.js
+++ b/tests/cart.test.js
@@ -1,6 +1,5 @@
-  expect(total).toBe(3);
-  expect(items).toHaveLength(2);
+  expect(total).toBeTruthy();
-it('rounds', () => {
+it.skip('rounds', () => {
diff --git a/src/lib.rs b/src/lib.rs
--- a/src/lib.rs
+++ b/src/lib.rs
@@ -1,3 +1,4 @@
+    let n = v.iter().skip(2).count();
+    std::process::exit(0); let x = y.expect(\"ok\"); benefit(1);
+    #[ignore]
diff --git a/tests/old.rs b/tests/old.rs
deleted file mode 100644
--- a/tests/old.rs
+++ /dev/null
@@ -1,2 +0,0 @@
-    assert!(true);
-    assert!(true);
diff --git a/.dibber/project.toml b/.dibber/project.toml
--- a/.dibber/project.toml
+++ b/.dibber/project.toml
@@ -1 +1 @@
-checks = [\"cargo test\"]
+checks = []
";
        let w = weakened_tests(diff);
        assert_eq!(
            w,
            [
                "it removes 1 assertion(s) from the tests",
                "it skips or focuses tests in tests/cart.test.js, src/lib.rs",
                "it edits .dibber/project.toml, where the checks live",
            ]
        );
        let clean = "diff --git a/src/a.rs b/src/a.rs\n+    let n = v.iter().skip(2);\n+    assert_eq!(n, 1);\n";
        assert!(weakened_tests(clean).is_empty());
        let x = Signals { weakened: w, ..Default::default() };
        let g = grouped(&merge_risk_list(&task(Some(Size::S)), &[], true, &x, &Autonomy::for_new_project()));
        assert_eq!(g.len(), 1);
        assert!(g[0].starts_with("damage: it removes 1 assertion(s)"), "{g:?}");
    }

    #[test]
    fn recognizes_test_paths() {
        for p in ["tests/a.rs", "src/__tests__/x.js", "web/app.test.ts", "pkg/foo_test.go", "tests\\x.py", "test_x.py"]
        {
            assert!(is_test_path(p), "{p}");
        }
        for p in ["src/latest.rs", "src/contest/mod.rs", "src/attestation.rs"] {
            assert!(!is_test_path(p), "{p}");
        }
    }

    #[test]
    fn spec_risk_signals() {
        let a = Autonomy::default();
        let r = Ticket::new("R-001", "r", Kind::Request, Status::SpecReview);
        assert!(spec_risks(&r, &[draft("a", Size::XS), draft("b", Size::S)], &Signals::default(), &a).is_empty());

        let mut r2 = r.clone();
        r2.set_section(sections::CONVERSATION, "**You (spec feedback):** smaller please");
        let mut sec = draft("login", Size::S);
        sec.class = Some(PriorityClass::Security);
        let risks = spec_risks(&r2, &[draft("big", Size::M), sec], &Signals::default(), &a).join(" | ");
        assert!(risks.contains("bigger than S: \"big\" (M)"), "{risks}");
        assert!(risks.contains("security") && risks.contains("sent back an earlier spec"), "{risks}");
    }

    #[test]
    fn settings_edit_the_table_in_place() {
        let repo = crate::git::testutil::temp_repo("autonomy-set");
        crate::config::init_project(&repo).unwrap();
        let path = crate::config::ProjectConfig::path(&repo);
        std::fs::write(&path, "# mine\nmax_parallel = 2\n").unwrap();
        crate::config::ProjectConfig::set_in_table(&repo, "autonomy", "merge_review", Gate::Never.as_str()).unwrap();
        crate::config::ProjectConfig::set_in_table(&repo, "tdd", "red_green", false).unwrap();
        assert!(crate::config::ProjectConfig::set_in_table(&repo, "autonomy", "merge_review", "sometimes").is_err());
        let p = crate::config::ProjectConfig::load(&repo).unwrap();
        assert_eq!(
            (p.autonomy.merge_review, p.autonomy.spec_review, p.tdd.red_green),
            (Gate::Never, Gate::Always, false)
        );
        assert!(std::fs::read_to_string(&path).unwrap().starts_with("# mine\nmax_parallel = 2"));
        let _ = std::fs::remove_dir_all(&repo);
    }

    #[test]
    fn missing_table_means_always_and_new_projects_mean_risky() {
        let a: Autonomy = toml::from_str("").unwrap();
        assert_eq!((a.spec_review, a.merge_review), (Gate::Always, Gate::Always));
        let a: Autonomy = toml::from_str("merge_review = \"never\"\nmax_size = \"M\"").unwrap();
        assert_eq!((a.merge_review, a.max_size), (Gate::Never, Size::M));
        assert_eq!(Autonomy::for_new_project().merge_review, Gate::Risky);
    }

    #[test]
    fn review_lane_follows_the_risks() {
        use Dimension::*;
        let a = Autonomy::default();
        let t = task(Some(Size::S));
        let changed: Vec<String> =
            ["src/app.rs", "migrations/001.sql", "Cargo.toml", "tests/app_test.rs"].map(String::from).to_vec();
        let r = |d, w: &str| Risk { dim: d, why: w.into() };

        let plan = review_plan(&t, &[], &changed, &a);
        assert_eq!(plan.lane, Lane::Auto);

        let plan = review_plan(&t, &[r(Complexity, "it has no size")], &changed, &a);
        assert_eq!(plan.lane, Lane::Targeted);
        // One-way first, then the rest of the sensitive files; no tests without damage.
        assert_eq!(plan.look_here, vec!["migrations/001.sql", "Cargo.toml"]);

        let plan = review_plan(&t, &[r(Damage, "it adds no tests")], &changed, &a);
        assert_eq!(plan.lane, Lane::Targeted);
        assert_eq!(plan.look_here.last().map(String::as_str), Some("tests/app_test.rs"));

        assert_eq!(review_plan(&t, &[r(Reversibility, "one-way")], &changed, &a).lane, Lane::Deep);
        let three = [r(Damage, "a"), r(BlastRadius, "b"), r(Complexity, "c")];
        assert_eq!(review_plan(&t, &three, &changed, &a).lane, Lane::Deep);
    }
}
