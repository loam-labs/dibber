//! The first-run guide: what this computer still needs before agents can work,
//! and a quick try of the model you pick.
//!
//! The app shows it while Dibber has no projects. Everything here answers one
//! question a new user has: is this going to work? So each tool says what it
//! adds and what to do when it's missing, and a model isn't only listed but
//! asked to call a tool, which is the one thing every agent run depends on.

use std::time::{Duration, Instant};

use anyhow::{Result, bail};
use serde_json::json;

use crate::github::{self, Account};
use crate::llm::{Msg, Provider, ToolSpec};
use crate::services::{self, DockerIssue};

/// Something Dibber uses on this computer.
#[derive(Clone, Debug, PartialEq)]
pub struct Tool {
    pub name: &'static str,
    /// Agents can't work without it.
    pub required: bool,
    /// Ready to use.
    pub ready: bool,
    /// What it adds when it's ready, or what's wrong and what to do.
    pub note: String,
    /// Where to get it, when it isn't installed.
    pub link: Option<&'static str>,
}

/// Can agents start work, as far as this computer goes?
pub fn ready(tools: &[Tool]) -> bool {
    tools.iter().all(|t| t.ready || !t.required)
}

/// Look at this computer. Starts programs and may take a few seconds: call it
/// off the UI thread.
pub fn tools() -> Vec<Tool> {
    std::thread::scope(|s| {
        let docker = s.spawn(services::docker_status);
        let account = s.spawn(github::account);
        let mut out = vec![git_tool(git_version().as_deref(), identity().is_some())];
        if cfg!(windows) {
            out.push(shell_tool(crate::config::ProjectConfig::default().shell_prefix().first().map(String::as_str)));
        }
        out.push(browser_tool(crate::browser::find_browser("").is_ok()));
        out.push(github_tool(&account.join().unwrap_or(Account::NoCli)));
        out.push(docker_tool(&docker.join().unwrap_or(Err(DockerIssue::NotInstalled))));
        out
    })
}

fn git(args: &[&str]) -> Option<String> {
    // The home folder, so a repository Dibber happens to be started in has no say.
    let mut cmd = crate::proc::command("git");
    if let Some(home) = dirs::home_dir() {
        cmd.current_dir(home);
    }
    let out = cmd.args(args).output().ok().filter(|o| o.status.success())?;
    Some(String::from_utf8_lossy(&out.stdout).trim().to_string())
}

fn git_version() -> Option<String> {
    git(&["--version"])
}

/// The name and email git puts on commits, when both are set.
pub fn identity() -> Option<(String, String)> {
    let get = |key: &str| git(&["config", key]).filter(|v| !v.is_empty());
    Some((get("user.name")?, get("user.email")?))
}

/// Tell git who you are, for every repository on this computer.
pub fn set_identity(name: &str, email: &str) -> Result<()> {
    let (name, email) = check_identity(name, email)?;
    for (key, value) in [("user.name", name), ("user.email", email)] {
        if git(&["config", "--global", key, value]).is_none() {
            bail!("Git couldn't save {key}.");
        }
    }
    Ok(())
}

fn check_identity<'a>(name: &'a str, email: &'a str) -> Result<(&'a str, &'a str)> {
    let (name, email) = (name.trim(), email.trim());
    if name.is_empty() || name.starts_with('-') {
        bail!("Type the name your commits should carry.");
    }
    if !email.contains('@') || email.starts_with('-') || email.contains(char::is_whitespace) {
        bail!("Type an email address for your commits.");
    }
    Ok((name, email))
}

fn tool(name: &'static str, required: bool, state: Result<&str, (&str, Option<&'static str>)>) -> Tool {
    let (ready, note, link) = match state {
        Ok(note) => (true, note, None),
        Err((note, link)) => (false, note, link),
    };
    Tool { name, required, ready, note: note.into(), link }
}

fn git_tool(version: Option<&str>, identity: bool) -> Tool {
    let state = match (version, identity) {
        (None, _) => Err((
            "Agents keep their work in git. Install it, then restart Dibber.",
            Some("https://git-scm.com/downloads"),
        )),
        (Some(_), false) => Err(("Git needs a name and an email to put on commits.", None)),
        (Some(_), true) => Ok("Keeps every change, so you can always go back."),
    };
    tool("Git", true, state)
}

/// Windows only: agents write bash far more reliably than `cmd`.
fn shell_tool(shell: Option<&str>) -> Tool {
    let bash = shell.is_some_and(|s| s.to_ascii_lowercase().contains("bash"));
    let state = if bash {
        Ok("Agents run their commands in bash.")
    } else {
        Err((
            "Agents make fewer mistakes in bash than in cmd. It comes with Git for Windows.",
            Some("https://git-scm.com/downloads/win"),
        ))
    };
    tool("Git Bash", false, state)
}

fn browser_tool(found: bool) -> Tool {
    let state = if found {
        Ok("Agents open your app, click through it and take screenshots.")
    } else {
        Err((
            "With Chrome, Edge or Chromium, agents can open your app and check their work.",
            Some("https://www.google.com/chrome/"),
        ))
    };
    tool("Browser", false, state)
}

fn github_tool(account: &Account) -> Tool {
    let signed_in = |user: &str| format!("Signed in as {user}. Projects on GitHub get pull requests.");
    let text;
    let state = match account {
        Account::SignedIn(user) => {
            text = signed_in(user);
            Ok(text.as_str())
        }
        Account::SignedOut => {
            text = format!("To get pull requests, run `{}` in a terminal.", github::SIGN_IN);
            Err((text.as_str(), None))
        }
        Account::NoCli => Err((
            "Merges stay on this computer. The GitHub CLI turns them into pull requests.",
            Some("https://cli.github.com"),
        )),
    };
    tool("GitHub", false, state)
}

fn docker_tool(status: &Result<(), DockerIssue>) -> Tool {
    let state = match status {
        Ok(()) => Ok("Projects can run in a container, with their own databases."),
        Err(DockerIssue::NotRunning(_)) => {
            Err(("Installed, but not running. Start it for projects that use containers or databases.", None))
        }
        Err(DockerIssue::NotInstalled) => Err((
            "Without it, agents run commands directly on this computer.",
            Some("https://www.docker.com/get-started/"),
        )),
    };
    tool("Docker", false, state)
}

/// How a model did when it was asked to call a tool.
#[derive(Clone, Debug, PartialEq)]
pub enum Trial {
    /// It called the tool. How long that took, loading the model included.
    Works(Duration),
    /// It answered, but without calling the tool. Agents won't get anywhere.
    NoToolCall,
}

/// Ask a model to call one tool, the way agents do.
pub fn try_model(model: &dyn Provider) -> Result<Trial> {
    let _permit = model.acquire(&|| false, &mut |_| {});
    let ready = ToolSpec {
        name: "report_ready".into(),
        description: "Say that you are ready to work.".into(),
        parameters: json!({"type": "object", "properties": {"ready": {"type": "boolean"}}, "required": ["ready"]}),
    };
    let msgs = [
        Msg::System("You are being tested before you start work. Answer only by calling the tool.".into()),
        Msg::User("Call `report_ready` with `ready` set to true.".into()),
    ];
    let start = Instant::now();
    let reply = model.chat(&msgs, &[ready], &mut |_| {})?;
    let called = reply.tool_calls.iter().any(|c| c.name == "report_ready");
    Ok(if called { Trial::Works(start.elapsed()) } else { Trial::NoToolCall })
}

/// A request to start from, for people who want to see Dibber work first.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Example {
    pub label: &'static str,
    pub text: &'static str,
}

/// For a folder with no code yet: small apps that show something on the page
/// after the first merge.
pub const NEW_PROJECT: [Example; 3] = [
    Example {
        label: "Recipe box",
        text: "A recipe box for home cooks. I can add a recipe with its ingredients and steps, search my recipes, \
               and see one full screen while I cook. Everything stays in my browser. It should work well on a phone.",
    },
    Example {
        label: "Habit tracker",
        text: "A habit tracker for people who forget. I add a habit, tick it off each day, and see my streak for the \
               last few weeks at a glance. Everything stays in my browser, and it is still there after a reload.",
    },
    Example {
        label: "Small game",
        text: "A one-screen browser game I can play with the arrow keys: catch falling apples in a basket, and it gets \
               faster. Show my score and my best score, and let me start again with one key.",
    },
];

/// For a project that has code: things that are useful almost anywhere and
/// small enough to review in a few minutes.
pub const EXISTING_PROJECT: [Example; 3] = [
    Example {
        label: "Fix something",
        text: "Fix a bug: when I [what you do], I see [what happens]. I expected [what should happen].",
    },
    Example {
        label: "Add a test",
        text: "Find the most important behavior in this project that has no test yet, and add tests for it. Don't \
               change how anything works.",
    },
    Example {
        label: "Improve the README",
        text: "Check the README against the code. Fix what is wrong or missing, so that someone new can install and \
               run this project by following it.",
    },
];

#[cfg(test)]
mod tests {
    use super::*;
    use crate::llm::{ModelErrorKind, ScriptedProvider};

    #[test]
    fn only_git_with_a_name_is_required() {
        let missing = [
            git_tool(Some("git version 2.49"), true),
            shell_tool(Some("cmd")),
            browser_tool(false),
            github_tool(&Account::NoCli),
            docker_tool(&Err(DockerIssue::NotInstalled)),
        ];
        assert!(ready(&missing));
        assert_eq!(missing.iter().filter(|t| t.ready).count(), 1);
        for git in [git_tool(None, false), git_tool(Some("git version 2.49"), false)] {
            assert!(!ready(&[git]));
        }
    }

    #[test]
    fn a_missing_tool_says_where_to_get_it_and_an_installed_one_does_not() {
        assert!(git_tool(None, false).link.is_some());
        assert!(git_tool(Some("git version 2.49"), false).link.is_none());
        assert!(docker_tool(&Err(DockerIssue::NotRunning("no daemon".into()))).link.is_none());
        assert!(github_tool(&Account::SignedOut).note.contains("gh auth login"));
        assert!(shell_tool(Some(r"C:\Program Files\Git\bin\bash.exe")).ready);
    }

    #[test]
    fn a_name_and_email_are_checked_before_git_gets_them() {
        assert_eq!(check_identity(" Ada ", "ada@example.com ").unwrap(), ("Ada", "ada@example.com"));
        for (name, email) in [("", "a@b.c"), ("Ada", "ada"), ("--unset", "a@b.c"), ("Ada", "a b@c.d")] {
            assert!(check_identity(name, email).is_err(), "{name} {email}");
        }
    }

    #[test]
    fn a_model_has_to_call_the_tool() {
        let works = ScriptedProvider::new(vec![ScriptedProvider::call("report_ready", json!({"ready": true}))]);
        assert!(matches!(try_model(&works).unwrap(), Trial::Works(_)));
        assert_eq!(works.tools_seen.lock().unwrap()[0], ["report_ready"]);
        let talks = ScriptedProvider::new(vec![ScriptedProvider::say("I am ready!")]);
        assert_eq!(try_model(&talks).unwrap(), Trial::NoToolCall);
        let down = ScriptedProvider::with_steps(vec![ScriptedProvider::fail(ModelErrorKind::Unreachable, "refused")]);
        assert!(try_model(&down).unwrap_err().to_string().contains("refused"));
    }
}
