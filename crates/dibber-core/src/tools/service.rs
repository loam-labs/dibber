//! `service`: look after the project's Docker services (see `services.rs`):
//! status, logs, restart, or reset to a fresh, empty copy.

use std::time::Duration;

use anyhow::{Result, bail};
use serde_json::{Value, json};

use super::{Tool, ToolCtx, ToolResult, arg_opt_u64, arg_str};

/// The `service` tool: status, logs, restart or reset a ticket's backing services.
pub struct Service;

impl Tool for Service {
    fn name(&self) -> &str {
        "service"
    }
    fn description(&self) -> &str {
        "Look after this ticket's services (databases etc. running in Docker; they're already up \
         and their connection details are in every command's environment). `status`: is each one \
         running, and where. `logs`: what a service printed (connection errors, crashes). \
         `restart`: restart it, data kept. `reset`: throw it away and start an empty one, e.g. \
         before re-running migrations from scratch; same address. Don't `docker run` services \
         yourself."
    }
    fn parameters(&self) -> Value {
        json!({"type":"object","properties":{
            "action":{"type":"string","enum":["status","logs","restart","reset"]},
            "name":{"type":"string","description":"The service, for logs/restart/reset."},
            "lines":{"type":"integer","description":"logs: how many of the last lines. Default 60."}
        },"required":["action"]})
    }
    fn time_limit(&self, _args: &Value, _ctx: &ToolCtx) -> Duration {
        Duration::from_secs(300)
    }
    fn run(&self, args: Value, ctx: &ToolCtx) -> Result<ToolResult> {
        let Some(plan) = &ctx.services else { bail!("this project declares no services") };
        let action = arg_str(&args, "action")?;
        let name = || -> Result<String> {
            let n = args.get("name").and_then(Value::as_str).unwrap_or_default().trim().to_string();
            if n.is_empty() {
                bail!("give the service's name ({})", plan.names().join(", "));
            }
            Ok(n)
        };
        let up = |r: crate::services::Running| {
            let env: Vec<String> = r.env.iter().map(|(k, _)| k.clone()).collect();
            format!(
                "{} is up{}. Same environment as before ({}).",
                r.name,
                r.host_port.map(|p| format!(" on 127.0.0.1:{p}")).unwrap_or_default(),
                if env.is_empty() { "nothing exposed".into() } else { env.join(", ") }
            )
        };
        let out = match action.trim() {
            "status" => plan.status(),
            "logs" => {
                let lines = arg_opt_u64(&args, "lines").unwrap_or(60).clamp(1, 500) as usize;
                let text = plan.logs(&name()?, lines)?;
                if text.trim().is_empty() { "(no output)".into() } else { text }
            }
            "restart" => up(plan.restart(&name()?, &ctx.cancel)?),
            "reset" => format!("{} All its data is gone.", up(plan.reset(&name()?, &ctx.cancel)?)),
            other => bail!("unknown action {other:?}; use status, logs, restart or reset"),
        };
        Ok(ToolResult::Output(out))
    }
}
