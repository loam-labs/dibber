//! Run one agent role on one ticket file against a real model, and print the result.
//! Read-only with respect to the board: it does not move the ticket.
//!
//!   cargo run -p dibber-core --example run_role -- <role> <ticket.md> [repo]
//!
//! role: refiner | coder | reviewer. repo defaults to the current directory.
//! The model comes from the ticket's tier, else the role's tier in
//! .dibber/project.toml, resolved through ~/.dibber/config.toml.
//! Careful: `coder` really edits files and runs commands in <repo>.

use std::io::Write;
use std::path::PathBuf;

use anyhow::{Context, Result, bail};
use dibber_core::agent::{self, AgentEvent, RunInput};
use dibber_core::config::{GlobalConfig, ProjectConfig};
use dibber_core::llm::openai::OpenAiCompat;
use dibber_core::roles;
use dibber_core::ticket::Ticket;
use dibber_core::tools::ToolCtx;
use dibber_core::workflow::Role;

fn main() -> Result<()> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let [role, ticket_path, rest @ ..] = args.as_slice() else {
        bail!("usage: run_role <refiner|coder|reviewer> <ticket.md> [repo]");
    };
    let role = match role.as_str() {
        "refiner" => Role::Refiner,
        "coder" => Role::Coder,
        "reviewer" => Role::Reviewer,
        r => bail!("unknown role {r}"),
    };
    let repo = rest.first().map(PathBuf::from).unwrap_or(std::env::current_dir()?);
    let ticket_md = std::fs::read_to_string(ticket_path).context("reading ticket")?;
    let ticket = Ticket::parse(&ticket_md)?;

    let global = GlobalConfig::load_or_init()?;
    let project = ProjectConfig::load(&repo).unwrap_or_default();
    let model = global.resolve_for_role(role, ticket.meta.tier.as_deref(), Some(&project))?;
    eprintln!("== {} on {} with {} ({}) at {}", role.as_str(), ticket.id(), model.name, model.model, model.base_url);

    let spec = roles::build(role, &repo, &project)?;
    let llm = OpenAiCompat::new(model);
    let ctx = ToolCtx::new(&repo, project.shell_prefix());
    let input = RunInput {
        ticket_markdown: ticket_md,
        attachments: vec![],
        images: vec![],
        open_items: vec![],
        red_green: None,
    };

    let outcome = agent::run(&spec, &input, &llm, &ctx, project.max_agent_turns, &mut |e| match e {
        AgentEvent::Turn { n } => eprintln!("\n-- turn {n}"),
        AgentEvent::Started { .. } | AgentEvent::Thinking { .. } => {}
        AgentEvent::Harness { kind, note } => eprintln!("\n[harness: {kind:?} {note}]"),
        AgentEvent::Text { text: t } => {
            print!("{t}");
            let _ = std::io::stdout().flush();
        }
        AgentEvent::ToolCall { name, arguments } => eprintln!("\n> {name} {arguments}"),
        AgentEvent::ToolOutput { output, .. } => {
            let preview: String = output.lines().take(8).collect::<Vec<_>>().join("\n");
            eprintln!("< {preview}");
        }
        AgentEvent::Usage(u) => eprintln!("  (tokens: {} in / {} out)", u.prompt_tokens, u.completion_tokens),
    });

    println!("\n\n== outcome ==\n{}", serde_json::to_string_pretty(&outcome)?);
    Ok(())
}
