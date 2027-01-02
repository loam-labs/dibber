//! A role = system prompt + the tools it may use.
//!
//! Prompts are layered, most specific wins:
//!   1. `<repo>/.dibber/roles/<role>.md`   (this project only)
//!   2. `~/.dibber/roles/<role>.md`        (your defaults)
//!   3. built-in `prompts/<role>.md`       (generic, codebase-agnostic)
//!
//! The same lookup applies to `_preamble.md`, the rules every role shares.
//! Project knowledge comes from the repo's `AGENTS.md` (the open standard
//! every agent tool reads; see agents.md), else `CLAUDE.md`, else the
//! legacy `.dibber/context.md`. Nested AGENTS.md files are listed so agents
//! read the closest one before editing under its folder.

use std::path::Path;
use std::time::Duration;

use anyhow::{Result, bail};

use crate::config::{Compaction, DIBBER_DIR, EditMode, ProjectConfig, dibber_home};
use crate::services::{self, DockerIssue};
use crate::skills;
use crate::ticket::{Kind, Status, Ticket, sections};
use crate::tools::{Toolbox, browser, finish, fs, git, hashline, service, shell, skill, web};
use crate::workflow::Role;

/// What a role is told and may do: its prompt, tools and turn limit.
pub struct RoleSpec {
    pub role: Role,
    pub system_prompt: String,
    pub toolbox: Toolbox,
    /// The project's checks, run by the loop before the first turn (baseline)
    /// and again when the coder submits (gate). Coder and reviewer only.
    pub checks: Vec<String>,
    /// The project's formatter, run on submit before the gate. Coder only.
    pub format: Vec<String>,
    /// Seconds to wait before each retry of an unreachable model server
    /// (a field so tests needn't wait).
    pub retry_secs: &'static [u64],
    /// How a long run makes room in the context window (`agent::compact`).
    pub compaction: Compaction,
}

fn builtin_prompt(name: &str) -> Option<&'static str> {
    Some(match name {
        "_preamble" => include_str!("../prompts/_preamble.md"),
        "refiner" => include_str!("../prompts/refiner.md"),
        "coder" => include_str!("../prompts/coder.md"),
        "reviewer" => include_str!("../prompts/reviewer.md"),
        "review_look" => include_str!("../prompts/review_look.md"),
        "_ceremony" => include_str!("../prompts/_ceremony.md"),
        "dreamer" => include_str!("../prompts/dreamer.md"),
        "retro" => include_str!("../prompts/retro.md"),
        "skillsmith" => include_str!("../prompts/skillsmith.md"),
        "onboarder" => include_str!("../prompts/onboarder.md"),
        "tester" => include_str!("../prompts/tester.md"),
        "tester_look" => include_str!("../prompts/tester_look.md"),
        "tester_doubts" => include_str!("../prompts/tester_doubts.md"),
        "docs_gardener" => include_str!("../prompts/docs_gardener.md"),
        "unblock" => include_str!("../prompts/unblock.md"),
        "_new_project" => include_str!("../prompts/_new_project.md"),
        "_skeleton_pending" => include_str!("../prompts/_skeleton_pending.md"),
        "assistant" => include_str!("../prompts/assistant.md"),
        "asset_planner" => include_str!("../prompts/asset_planner.md"),
        "asset_in_place" => include_str!("../prompts/asset_in_place.md"),
        "asset_reviewer" => include_str!("../prompts/asset_reviewer.md"),
        "asset_set" => include_str!("../prompts/asset_set.md"),
        "asset_styles" => include_str!("../prompts/asset_styles.md"),
        _ => return None,
    })
}

/// Find a prompt file using the project -> global -> built-in layering.
pub fn load_prompt(name: &str, repo: &Path) -> Result<String> {
    let file = format!("{name}.md");
    for dir in [repo.join(DIBBER_DIR).join("roles"), dibber_home().join("roles")] {
        let p = dir.join(&file);
        if p.exists() {
            return Ok(std::fs::read_to_string(p)?);
        }
    }
    match builtin_prompt(name) {
        Some(s) => Ok(s.to_string()),
        None => bail!("no prompt for '{name}' (add .dibber/roles/{file})"),
    }
}

/// The skills a role is offered in this project: the web skill only when
/// the web tools are on.
fn offered_skills(role: Role, repo: &Path, project: &ProjectConfig) -> Vec<skills::Skill> {
    let mut offered = skills::for_role(repo, role);
    offered.retain(|s| !project.skills.disabled.contains(&s.name));
    if !project.web.enabled {
        offered.retain(|s| s.name != skills::WEB_SKILL);
    }
    offered
}

/// Read-only basics every role gets (files, and the web unless the project
/// turned it off), plus `use_skill` when it has skills.
fn read_only(role: Role, repo: &Path, project: &ProjectConfig) -> Toolbox {
    // Line anchors only where they're used: the coder in hashline mode.
    let anchored = role == Role::Coder && project.edit_mode == EditMode::Hashline;
    let tb = if anchored { Toolbox::default().with(fs::ReadAnchored) } else { Toolbox::default().with(fs::ReadFile) };
    let mut tb = tb.with(fs::ListDir).with(fs::Grep);
    if project.web.enabled {
        tb = tb.with(web::WebSearch).with(web::FetchUrl);
    }
    match skill::UseSkill::new(repo, role, &offered_skills(role, repo, project)) {
        Some(s) => tb.with(s),
        None => tb,
    }
}

fn toolbox(role: Role, repo: &Path, project: &ProjectConfig) -> Result<Toolbox> {
    let read_only = || read_only(role, repo, project);
    let shell = &project.shell_prefix();
    let tb = match role {
        Role::Refiner => read_only().with(finish::ask_user()).with(finish::propose_spec()).with(finish::escalate()),
        Role::Coder => {
            let tb = read_only().with(fs::WriteFile);
            let tb = match project.edit_mode {
                EditMode::Replace => tb.with(fs::EditFile),
                EditMode::Hashline => tb.with(hashline::EditLines),
            };
            tb.with(git::Git)
                .with(shell::RunCommand::new(shell))
                .with(shell::WaitCommand)
                .with(browser::CheckPage)
                .with(finish::submit_for_review())
                .with(finish::escalate())
        }
        Role::Reviewer => read_only()
            .with(git::Git)
            .with(shell::RunCommand::new(shell))
            .with(shell::WaitCommand)
            .with(browser::CheckPage)
            .with(finish::approve())
            .with(finish::request_changes())
            .with(finish::escalate()),
        // Ceremonies read and propose; `build_ceremony` may add run_command.
        Role::Dreamer | Role::Retro | Role::DocsGardener | Role::Ceremony => {
            read_only().with(finish::propose_tickets())
        }
        Role::Skillsmith => read_only().with(crate::skillsmith::ProposeSkills::new(repo)),
        // Read-only plus the web, and no `run_command`: it changes nothing,
        // and Dibber runs the commands it proposes itself before asking you.
        Role::Onboarder => read_only().with(crate::onboarding::ProposeSetup::new(repo)),
        // Works in a throwaway checkout of the merged base, so commands are fine;
        // `check_page` only when there is an app to open.
        Role::Tester => {
            let tb = read_only().with(shell::RunCommand::new(shell)).with(shell::WaitCommand);
            let tb = if project.preview.configured() { tb.with(browser::CheckPage) } else { tb };
            tb.with(finish::submit_walkthrough())
        }
        // The project chat reads and answers; it changes nothing.
        Role::Assistant => read_only().with(finish::answer()),
        Role::Artist => bail!("images are made by a pass, not by an agent"),
    };
    // Code roles look after the ticket's Docker services, when there are any.
    let code = matches!(role, Role::Coder | Role::Reviewer);
    Ok(if code && !project.services.is_empty() { tb.with(service::Service) } else { tb })
}

/// What the system prompt says about `[services]`, if the project has any.
fn services_note(project: &ProjectConfig) -> String {
    if project.services.is_empty() {
        return String::new();
    }
    let mut lines = vec![];
    for (name, s) in &project.services {
        let env: Vec<&str> = s.expose.keys().map(String::as_str).collect();
        let env = if env.is_empty() { String::new() } else { format!("; its connection is in {}", env.join(", ")) };
        lines.push(format!("- `{name}`: {}{env}", s.image));
    }
    format!(
        "# Services\n\nThis ticket has its own copy of these services, running in Docker and started for you \
         before the run. Their environment variables are set in every command, check and app server:\n{}\n\
         Use those variables, never hard-coded hosts or ports. Use the `service` tool for status, logs, \
         restart, or a fresh empty copy (`reset`).\n\n",
        lines.join("\n")
    )
}

/// Is this the ticket that sets up a new project's stack (its title says so)?
pub fn is_skeleton(t: &Ticket) -> bool {
    t.meta.kind == Kind::Task && t.meta.title.to_lowercase().contains("walking skeleton")
}

/// The walking skeleton that hasn't merged yet, if the board has one.
pub fn open_skeleton<'a>(board: impl IntoIterator<Item = &'a Ticket>) -> Option<&'a Ticket> {
    board.into_iter().find(|t| is_skeleton(t) && !matches!(t.meta.status, Status::Done | Status::Dismissed))
}

/// What the refiner is told about an unmerged skeleton: its title, goal,
/// pointers and research (where the chosen stack and versions are written).
pub fn skeleton_summary(t: &Ticket) -> String {
    let mut out = format!("## {}: {}\n", t.id(), t.meta.title);
    for heading in [sections::GOAL, sections::CONTEXT, sections::RESEARCH] {
        if let Some(body) = t.section(heading).filter(|b| !b.trim().is_empty()) {
            out.push_str(&format!("\n### {heading}\n{}\n", body.trim()));
        }
    }
    out
}

/// Assemble a role for one project.
pub fn build(role: Role, repo: &Path, project: &ProjectConfig) -> Result<RoleSpec> {
    build_with_skeleton(role, repo, project, None)
}

/// Like `build`; `skeleton` is the summary of a walking skeleton still
/// waiting to merge, which the refiner builds on instead of asking for a stack.
pub fn build_with_skeleton(
    role: Role,
    repo: &Path,
    project: &ProjectConfig,
    skeleton: Option<&str>,
) -> Result<RoleSpec> {
    let role_prompt = load_prompt(role.as_str(), repo)?;
    let system_prompt = system_prompt(role, &role_prompt, repo, project, skeleton)?;
    let checks = match role {
        Role::Coder | Role::Reviewer => project.checks.clone(),
        _ => vec![],
    };
    Ok(RoleSpec {
        role,
        system_prompt,
        toolbox: toolbox(role, repo, project)?,
        checks,
        format: if role == Role::Coder { project.format.clone() } else { vec![] },
        retry_secs: crate::agent::MODEL_RETRY_SECS,
        compaction: project.compaction,
    })
}

/// Assemble a ceremony: the shared ceremony rules + its own instructions
/// (`.dibber/roles/<name>.md`, or the built-in prompt for built-ins).
pub fn build_ceremony(name: &str, allow_commands: bool, repo: &Path, project: &ProjectConfig) -> Result<RoleSpec> {
    let role = match name {
        "dreamer" => Role::Dreamer,
        "retro" => Role::Retro,
        "skillsmith" => Role::Skillsmith,
        "docs_gardener" => Role::DocsGardener,
        _ => Role::Ceremony,
    };
    // The shared ceremony rules are about proposing tickets; the skillsmith has its own.
    let prompt = if role == Role::Skillsmith {
        load_prompt(name, repo)?
    } else {
        format!("{}\n\n{}", load_prompt("_ceremony", repo)?, load_prompt(name, repo)?)
    };
    let mut toolbox = toolbox(role, repo, project)?;
    if allow_commands {
        toolbox = toolbox.with(shell::RunCommand::new(&project.shell_prefix())).with(shell::WaitCommand);
    }
    Ok(RoleSpec {
        role,
        system_prompt: system_prompt(role, &prompt, repo, project, None)?,
        toolbox,
        checks: vec![],
        format: vec![],
        retry_secs: crate::agent::MODEL_RETRY_SECS,
        compaction: project.compaction,
    })
}

/// The short run that answers the product manager in an escalation's chat:
/// the shared rules + `unblock.md` (with `{role}` filled in), read-only tools,
/// and `reply` / `resolve`. It never changes code.
pub fn build_chat(role: Role, repo: &Path, project: &ProjectConfig) -> Result<RoleSpec> {
    let prompt = load_prompt("unblock", repo)?.replace("{role}", role.as_str());
    let toolbox = read_only(role, repo, project).with(finish::reply()).with(finish::resolve());
    Ok(RoleSpec {
        role,
        system_prompt: system_prompt(role, &prompt, repo, project, None)?,
        toolbox,
        checks: vec![],
        format: vec![],
        retry_secs: crate::agent::MODEL_RETRY_SECS,
        compaction: project.compaction,
    })
}

/// Instruction files every agent tool reads, in the order Dibber tries them.
pub const INSTRUCTION_FILES: [&str; 2] = ["AGENTS.md", "CLAUDE.md"];
/// Where older projects kept their context (read until it's moved to AGENTS.md).
pub const LEGACY_CONTEXT: &str = "context.md";
/// More than this goes unread in the prompt; the agent can read the rest.
const MAX_INSTRUCTIONS: usize = 32 * 1024;

/// The project's instructions for the system prompt: a heading naming the
/// file, its text (capped) and any nested AGENTS.md files.
pub fn project_instructions(repo: &Path) -> String {
    let found = INSTRUCTION_FILES
        .iter()
        .map(|f| (f.to_string(), repo.join(f)))
        .chain(std::iter::once((format!("{DIBBER_DIR}/{LEGACY_CONTEXT}"), repo.join(DIBBER_DIR).join(LEGACY_CONTEXT))))
        .find_map(|(name, p)| std::fs::read_to_string(p).ok().map(|t| (name, t)));
    let mut out = match found {
        Some((name, text)) => {
            let mut text = text.trim().to_string();
            if text.len() > MAX_INSTRUCTIONS {
                let mut cut = MAX_INSTRUCTIONS;
                while !text.is_char_boundary(cut) {
                    cut -= 1;
                }
                text.truncate(cut);
                text.push_str(&format!("\n\n(cut here: read the rest of `{name}` with read_file)"));
            }
            format!("# Project instructions (`{name}`)\n\n{text}")
        }
        None => "# Project instructions\n\n(no AGENTS.md yet; learn the project from the repository)".to_string(),
    };
    let nested: Vec<String> = crate::git::git(repo, &["ls-files", "--", "*/AGENTS.md"])
        .map(|s| s.lines().map(|l| format!("- `{}`", l.trim())).collect())
        .unwrap_or_default();
    if !nested.is_empty() {
        out.push_str(&format!(
            "\n\nThese folders have their own AGENTS.md. Before changing files under one, read the closest \
             one: it takes precedence over the instructions above.\n{}",
            nested.join("\n")
        ));
    }
    out
}

/// What `.dibber/product.md` says, for the roles that decide what work is
/// worth doing (the refiner and the proposing ceremonies). Without the file
/// the dreamer is told so, and to stay close to what people asked for.
fn product_section(role: Role, repo: &Path) -> String {
    if !matches!(role, Role::Refiner | Role::Dreamer | Role::Retro | Role::DocsGardener | Role::Ceremony) {
        return String::new();
    }
    match crate::product::context(repo, crate::product::MAX_PROMPT_CHARS) {
        Some(text) => format!("{text}\n\n"),
        None if role == Role::Dreamer => "# Product\n\nThere is no `.dibber/product.md`, so nobody has said what this \
            product is for. Don't invent features or goals: stay close to explicit requests, bugs, failing or missing \
            tests and rough edges you can show in the code. When in doubt, propose fewer things.\n\n"
            .to_string(),
        None => String::new(),
    }
}

/// What a role's fixed prompt is made of, in characters: each part of the
/// system prompt, then the tool definitions that go with every model call.
/// Together they are sent on every turn, so this is where a lean prompt pays.
pub fn prompt_breakdown(role: Role, repo: &Path, project: &ProjectConfig) -> Result<Vec<(&'static str, usize)>> {
    let spec = build(role, repo, project)?;
    let mut parts = vec![
        ("shared rules", load_prompt("_preamble", repo)?.len()),
        ("role prompt", load_prompt(role.as_str(), repo)?.len()),
        ("skill index", skills::index(&offered_skills(role, repo, project)).len()),
        ("project instructions", project_instructions(repo).len()),
        ("product", product_section(role, repo).len()),
    ];
    let named: usize = parts.iter().map(|(_, n)| n).sum();
    parts.push(("checks, date and other notes", spec.system_prompt.len().saturating_sub(named)));
    let tools: usize =
        spec.toolbox.specs().iter().map(|t| t.name.len() + t.description.len() + t.parameters.to_string().len()).sum();
    parts.push(("tool definitions", tools));
    Ok(parts)
}

/// A hung Docker must not hold up the run that only wants to know if it's there.
const DOCKER_WAIT: Duration = Duration::from_secs(4);

/// Which place to recommend for a new project, going by what works here now.
fn where_to_run(docker: &std::result::Result<(), DockerIssue>) -> &'static str {
    match docker {
        Ok(()) => "Docker is running on this computer, so either works: put your recommendation first.",
        Err(DockerIssue::NotRunning(_)) => {
            "Docker is installed on this computer but not running, so recommend \"On this machine\" and put it \
             first. Say in the other option's `why` that Docker has to be started for it."
        }
        Err(DockerIssue::NotInstalled) => {
            "Docker isn't installed on this computer, so recommend \"On this machine\" and put it first. Say in the \
             other option's `why` that Docker has to be installed for it."
        }
    }
}

/// Preamble + role prompt + skill index + project instructions + checks.
fn system_prompt(
    role: Role,
    role_prompt: &str,
    repo: &Path,
    project: &ProjectConfig,
    skeleton: Option<&str>,
) -> Result<String> {
    let preamble = load_prompt("_preamble", repo)?;
    // A repo with no code yet: the PM chooses the stack, and the first ticket sets it up.
    // Once that ticket exists (unmerged), later requests build on its stack instead.
    let role_prompt = if role == Role::Refiner && crate::onboarding::fingerprint(repo, &project.base_branch).empty {
        let extra = match skeleton {
            Some(s) => load_prompt("_skeleton_pending", repo)?.replace("{skeleton}", s.trim_end()),
            None => load_prompt("_new_project", repo)?
                .replace("{docker}", where_to_run(&services::docker_status_within(DOCKER_WAIT))),
        };
        format!("{}\n\n{extra}", role_prompt.trim_end())
    } else {
        role_prompt.to_string()
    };
    let context = format!("{}\n\n{}", project_instructions(repo), product_section(role, repo).trim_end());
    let context = context.trim_end().to_string();
    let checks = if project.checks.is_empty() {
        "No checks configured in project.toml; find the project's build/test commands yourself.".to_string()
    } else {
        project.checks.iter().map(|c| format!("- `{c}`")).collect::<Vec<_>>().join("\n")
    };
    let format = if role == Role::Coder && !project.format.is_empty() {
        let cmds = project.format.iter().map(|c| format!("- `{c}`")).collect::<Vec<_>>().join("\n");
        format!(
            "# Formatter\n\nDibber runs this when you submit, before the checks. Don't spend turns on whitespace or style it fixes:\n\n{cmds}\n\n"
        )
    } else {
        String::new()
    };
    let shell = project.shell_prefix().join(" ");
    let skills = skills::index(&offered_skills(role, repo, project));
    let skills = if skills.is_empty() { skills } else { format!("\n\n{skills}") };
    // Models assume their training cutoff is "now"; say what today is.
    let today = chrono::Local::now().format("%Y-%m-%d");
    Ok(format!(
        "{preamble}\n\nToday's date: {today}.\n\n{role_prompt}{skills}\n\n{context}\n\n\
         # Checks\n\n{checks}\n\n{format}{services}Commands run via `{shell} <command>`.\n",
        services = services_note(project)
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn prompt_breakdown_adds_up_to_the_system_prompt_plus_tools() {
        let repo = std::env::temp_dir().join(format!("dibber-roles-breakdown-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&repo);
        crate::config::init_project(&repo).unwrap();
        std::fs::write(repo.join("AGENTS.md"), "Use tabs.").unwrap();
        let cfg = ProjectConfig::default();
        let parts = prompt_breakdown(Role::Coder, &repo, &cfg).unwrap();
        let get = |name: &str| parts.iter().find(|(n, _)| *n == name).unwrap().1;
        let spec = build(Role::Coder, &repo, &cfg).unwrap();
        let system: usize = parts.iter().filter(|(n, _)| *n != "tool definitions").map(|(_, c)| c).sum();
        assert_eq!(system, spec.system_prompt.len());
        assert!(get("project instructions") > "Use tabs.".len());
        assert!(get("tool definitions") > 1000, "the coder has many tools: {parts:?}");
        let _ = std::fs::remove_dir_all(&repo);
    }

    #[test]
    fn hashline_mode_gives_only_the_coder_anchored_tools() {
        let repo = std::env::temp_dir().join(format!("dibber-roles-hashline-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&repo);
        crate::config::init_project(&repo).unwrap();
        let desc = |role, mode| {
            let cfg = ProjectConfig { edit_mode: mode, ..Default::default() };
            let specs = build(role, &repo, &cfg).unwrap().toolbox.specs();
            let d = |n: &str| specs.iter().find(|s| s.name == n).map(|s| s.description.clone()).unwrap_or_default();
            (d("read_file"), d("edit_file"))
        };
        let (read, edit) = desc(Role::Coder, EditMode::Hashline);
        assert!(read.contains("anchor") && edit.contains("anchors"), "{read} / {edit}");
        let (read, edit) = desc(Role::Coder, EditMode::Replace);
        assert!(!read.contains("anchor") && edit.contains("exact snippet"), "{read} / {edit}");
        let (read, _) = desc(Role::Reviewer, EditMode::Hashline);
        assert!(!read.contains("anchor"), "reviewers read plain lines: {read}");
    }

    #[test]
    fn project_prompt_overrides_builtin() {
        let repo = std::env::temp_dir().join(format!("dibber-roles-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&repo);
        crate::config::init_project(&repo).unwrap();
        let cfg = ProjectConfig::default();

        let spec = build(Role::Reviewer, &repo, &cfg).unwrap();
        assert!(spec.system_prompt.contains("Role: Reviewer"));
        assert!(spec.system_prompt.contains("End user first"));
        assert!(spec.toolbox.names().contains(&"approve"));
        assert!(!spec.toolbox.names().contains(&"write_file"), "reviewers don't edit code");
        assert!(spec.toolbox.names().contains(&"use_skill"));
        assert!(spec.system_prompt.contains("- `check-page`:"), "reviewers see the browser skill");
        assert!(!spec.system_prompt.contains("- `merge-conflicts`:"), "only coders resolve conflicts");
        let refiner = build(Role::Refiner, &repo, &cfg).unwrap();
        assert!(refiner.system_prompt.contains("- `web-research`:"), "everyone can research");
        assert!(!refiner.system_prompt.contains("- `check-page`:"), "the refiner doesn't check pages");
        for role in [Role::Refiner, Role::Coder, Role::Reviewer] {
            let names = build(role, &repo, &cfg).unwrap().toolbox.names().join(",");
            assert!(names.contains("web_search") && names.contains("fetch_url"), "{role:?}: {names}");
        }
        assert!(build_chat(Role::Coder, &repo, &cfg).unwrap().toolbox.names().contains(&"web_search"));
        // The onboarder reads and researches but changes nothing and runs nothing.
        let onboarder = build(Role::Onboarder, &repo, &cfg).unwrap().toolbox.names().join(",");
        assert!(
            onboarder.contains("propose_setup") && onboarder.contains("web_search") && onboarder.contains("read_file"),
            "{onboarder}"
        );
        assert!(!onboarder.contains("run_command") && !onboarder.contains("write_file"), "{onboarder}");

        // `[web] enabled = false`: no web tools and no web skill (so no skills at all for the refiner).
        let offline = ProjectConfig {
            web: crate::config::WebConfig { enabled: false, ..Default::default() },
            ..ProjectConfig::default()
        };
        let refiner = build(Role::Refiner, &repo, &offline).unwrap();
        assert!(!refiner.toolbox.names().contains(&"web_search") && !refiner.toolbox.names().contains(&"fetch_url"));
        assert!(!refiner.system_prompt.contains("# Skills"), "no skills for the refiner offline");
        assert!(!refiner.toolbox.names().contains(&"use_skill"));
        let coder = build(Role::Coder, &repo, &offline).unwrap();
        assert!(coder.system_prompt.contains("- `check-page`:") && !coder.system_prompt.contains("web-research"));

        // `[services]`: code roles get the `service` tool and the prompt names the env vars.
        assert!(!build(Role::Coder, &repo, &cfg).unwrap().toolbox.names().contains(&"service"));
        let mut with_db = ProjectConfig::default();
        with_db.services.insert(
            "db".into(),
            crate::config::ServiceConfig {
                image: "postgres:17".into(),
                expose: [("DATABASE_URL".to_string(), "x:{port}".to_string())].into_iter().collect(),
                ..Default::default()
            },
        );
        for role in [Role::Coder, Role::Reviewer] {
            let spec = build(role, &repo, &with_db).unwrap();
            assert!(spec.toolbox.names().contains(&"service"), "{role:?}");
            assert!(spec.system_prompt.contains("- `db`: postgres:17; its connection is in DATABASE_URL"));
        }
        assert!(!build(Role::Refiner, &repo, &with_db).unwrap().toolbox.names().contains(&"service"));

        let with_checks = ProjectConfig { checks: vec!["cargo test".into()], ..ProjectConfig::default() };
        assert_eq!(build(Role::Coder, &repo, &with_checks).unwrap().checks, vec!["cargo test".to_string()]);
        assert!(build(Role::Refiner, &repo, &with_checks).unwrap().checks.is_empty(), "only code roles run checks");

        std::fs::write(repo.join(".dibber/roles/reviewer.md"), "Be extremely strict about naming.").unwrap();
        let spec = build(Role::Reviewer, &repo, &cfg).unwrap();
        assert!(spec.system_prompt.contains("extremely strict"));
        assert!(!spec.system_prompt.contains("Role: Reviewer"));
        let _ = std::fs::remove_dir_all(&repo);
    }

    #[test]
    fn product_goes_to_the_roles_that_choose_work() {
        let repo = std::env::temp_dir().join(format!("dibber-roles-product-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&repo);
        std::fs::create_dir_all(&repo).unwrap();
        let project = ProjectConfig::default();
        let prompt = |name: &str| build_ceremony(name, false, &repo, &project).unwrap().system_prompt;
        let refiner = || build(Role::Refiner, &repo, &project).unwrap().system_prompt;
        // No file: the dreamer is told to stay close to requests and bugs.
        assert!(prompt("dreamer").contains("There is no `.dibber/product.md`") && !refiner().contains("# Product (`"));
        crate::product::write_new(&repo, "## Vision\nA word game.\n\n## Goals\n- G1: Players can share scores")
            .unwrap();
        for p in [prompt("dreamer"), refiner(), prompt("retro")] {
            assert!(
                p.contains("# Product (`.dibber/product.md`)") && p.contains("G1: Players can share scores"),
                "{p}"
            );
            assert!(!p.contains("There is no `.dibber/product.md`"));
        }
        assert!(
            !build(Role::Coder, &repo, &project).unwrap().system_prompt.contains("A word game."),
            "coders work from the ticket"
        );
        let _ = std::fs::remove_dir_all(&repo);
    }

    #[test]
    fn agents_md_then_claude_md_and_nested_files_are_listed() {
        let repo = crate::git::testutil::temp_repo("roles-agents");
        crate::config::init_project(&repo).unwrap();
        assert!(project_instructions(&repo).contains("(no AGENTS.md yet"));
        std::fs::write(repo.join("CLAUDE.md"), "Use pnpm.").unwrap();
        assert!(project_instructions(&repo).starts_with("# Project instructions (`CLAUDE.md`)\n\nUse pnpm."));
        std::fs::write(repo.join("AGENTS.md"), "Use bun.").unwrap();
        std::fs::create_dir_all(repo.join("web")).unwrap();
        std::fs::write(repo.join("web/AGENTS.md"), "Web rules.").unwrap();
        crate::git::git(&repo, &["add", "AGENTS.md", "web/AGENTS.md"]).unwrap();
        let text = project_instructions(&repo);
        assert!(text.starts_with("# Project instructions (`AGENTS.md`)\n\nUse bun."), "{text}");
        assert!(!text.contains("pnpm"), "AGENTS.md wins over CLAUDE.md");
        assert!(text.contains("read the closest\none") || text.contains("read the closest one"), "{text}");
        assert!(text.contains("- `web/AGENTS.md`") && !text.contains("- `AGENTS.md`"), "{text}");

        std::fs::write(repo.join("AGENTS.md"), "é".repeat(MAX_INSTRUCTIONS)).unwrap();
        assert!(project_instructions(&repo).contains("(cut here: read the rest of `AGENTS.md` with read_file)"));
        let _ = std::fs::remove_dir_all(&repo);
    }

    #[test]
    fn a_repo_without_code_makes_the_refiner_ask_for_the_stack_first() {
        let repo = crate::git::testutil::temp_repo("roles-new");
        crate::config::init_project(&repo).unwrap();
        crate::git::commit_all(&repo, "dibber").unwrap();
        let p = ProjectConfig::default();
        let new = "# This is a new project";
        let refiner = build(Role::Refiner, &repo, &p).unwrap().system_prompt;
        assert!(refiner.contains(new) && refiner.contains("walking skeleton"), "a README and .dibber/ only");
        assert!(!build(Role::Coder, &repo, &p).unwrap().system_prompt.contains(new), "only the refiner");
        std::fs::write(repo.join("index.html"), "<h1>hi</h1>").unwrap();
        crate::git::commit_all(&repo, "code").unwrap();
        assert!(!build(Role::Refiner, &repo, &p).unwrap().system_prompt.contains(new), "the stack is set");
        let _ = std::fs::remove_dir_all(&repo);
    }

    #[test]
    fn a_dev_container_is_only_recommended_where_docker_runs() {
        assert!(!where_to_run(&Ok(())).contains("On this machine"));
        for missing in [DockerIssue::NotInstalled, DockerIssue::NotRunning("no daemon".into())] {
            assert!(where_to_run(&Err(missing)).contains("recommend \"On this machine\""));
        }
        let repo = crate::git::testutil::temp_repo("roles-docker");
        let prompt = build(Role::Refiner, &repo, &ProjectConfig::default()).unwrap().system_prompt;
        assert!(prompt.contains("Where should it run?") && !prompt.contains("{docker}"));
        let _ = std::fs::remove_dir_all(&repo);
    }

    #[test]
    fn an_unmerged_skeleton_replaces_the_stack_question_for_later_requests() {
        let repo = crate::git::testutil::temp_repo("roles-skeleton");
        crate::config::init_project(&repo).unwrap();
        crate::git::commit_all(&repo, "dibber").unwrap();
        let p = ProjectConfig::default();

        let mut skeleton = Ticket::new("T-001", "Walking skeleton: Vite + Vitest", Kind::Task, Status::Todo);
        skeleton.set_section(sections::CONTEXT, "Vite 7.1 (vite.dev, 2026-12-01)");
        let other = Ticket::new("T-002", "Add a score", Kind::Task, Status::Todo);
        let board = [other.clone(), skeleton.clone()];
        assert_eq!(open_skeleton(&board).map(Ticket::id), Some("T-001"));

        let summary = skeleton_summary(open_skeleton(&board).unwrap());
        let refiner = build_with_skeleton(Role::Refiner, &repo, &p, Some(&summary)).unwrap().system_prompt;
        assert!(refiner.contains("Vite 7.1") && refiner.contains("already chosen"), "{refiner}");
        assert!(!refiner.contains("What should we build\n  this with?"), "no second stack question");
        let fresh = build_with_skeleton(Role::Refiner, &repo, &p, None).unwrap().system_prompt;
        assert!(fresh.contains("# This is a new project"), "no skeleton yet: ask for the stack");

        skeleton.meta.status = Status::Done;
        assert!(open_skeleton(&[other, skeleton]).is_none(), "a merged skeleton is just code");
        let _ = std::fs::remove_dir_all(&repo);
    }
}
