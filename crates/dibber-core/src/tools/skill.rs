//! `use_skill`: read one of the how-to guides listed under "# Skills" in the
//! system prompt (see `skills.rs`).

use std::path::PathBuf;

use anyhow::Result;
use serde_json::{Value, json};

use super::{Tool, ToolCtx, ToolResult, arg_str};
use crate::skills;
use crate::workflow::Role;

/// The `use_skill` tool: load a skill's instructions.
pub struct UseSkill {
    /// The main repo: skills come from its checkout of the base branch.
    repo: PathBuf,
    role: Role,
    names: Vec<String>,
}

impl UseSkill {
    /// None when no skill is offered (then the tool is left out). `offered`
    /// is the role's skills in this project (see `roles.rs`).
    pub fn new(repo: &std::path::Path, role: Role, offered: &[skills::Skill]) -> Option<Self> {
        let names: Vec<String> = offered.iter().map(|s| s.name.clone()).collect();
        (!names.is_empty()).then(|| Self { repo: repo.to_path_buf(), role, names })
    }
}

impl Tool for UseSkill {
    fn name(&self) -> &str {
        "use_skill"
    }
    fn description(&self) -> &str {
        "Load a how-to guide from the Skills list in your instructions. Load it when you are about to \
         do that kind of work, then follow it. A guide may list files of its own (references, scripts, \
         templates): read one by passing `file`."
    }
    fn parameters(&self) -> Value {
        json!({"type":"object","properties":{
            "name":{"type":"string","enum":self.names,"description":"The skill's name."},
            "file":{"type":"string","description":"Optional: one of the files the guide lists, e.g. `references/schema.md`."}
        },"required":["name"]})
    }
    fn run(&self, args: Value, _ctx: &ToolCtx) -> Result<ToolResult> {
        let skill = skills::load(&self.repo, self.role, &arg_str(&args, "name")?)?;
        if let Some(file) = args.get("file").and_then(Value::as_str).filter(|f| !f.trim().is_empty()) {
            let text = skills::read_file(&skill, file)?;
            return Ok(ToolResult::Output(format!("# Skill {}: {file}\n\n{text}", skill.name)));
        }
        let files = if skill.files.is_empty() {
            String::new()
        } else {
            format!("\n\nFiles in this skill (read one with `use_skill` and `file`): {}", skill.files.join(", "))
        };
        Ok(ToolResult::Output(format!("# Skill: {}\n\n{}{files}", skill.name, skill.body)))
    }
}
