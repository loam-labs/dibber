//! Commands that change the whole computer: installing a program, or switching
//! the version of one that everything else uses too. Agents work on one
//! project, so `run_command` refuses these when commands run on this machine.
//! In a dev container they only change the container and are fine.
//!
//! This catches an agent doing what it thinks is helpful. It is not a sandbox:
//! a dev container is.

/// Programs that install for the whole computer, and what they do it with.
const INSTALLERS: &[(&[&str], &[&str])] = &[
    (
        &["winget", "choco", "scoop", "brew", "port", "snap", "apt", "apt-get", "dnf", "yum", "zypper", "apk"],
        &["install", "add", "upgrade", "update", "uninstall", "remove"],
    ),
    (
        &["nvm", "fnm", "volta", "pyenv", "rbenv", "asdf", "sdk"],
        &["install", "uninstall", "default", "global", "alias"],
    ),
    (&["rustup"], &["install", "update", "default", "toolchain"]),
    (&["corepack"], &["enable", "disable"]),
];

/// Words that only introduce the real command.
const WRAPPERS: &[&str] = &[
    "sudo",
    "command",
    "exec",
    "time",
    "env",
    "bash",
    "sh",
    "zsh",
    "cmd",
    "powershell",
    "pwsh",
    "-c",
    "-lc",
    "/c",
    "-command",
    "-noprofile",
];

/// The part of `command` that would change the whole computer, if any.
pub fn machine_change(command: &str) -> Option<String> {
    // What a here-document writes to a file is text, not a command.
    let command = command.split("<<").next().unwrap_or(command);
    command.split([';', '&', '|', '\n']).map(str::trim).find(|part| changes_machine(part)).map(str::to_string)
}

fn changes_machine(part: &str) -> bool {
    let words: Vec<String> = part
        .split_whitespace()
        .map(|w| w.trim_matches(['"', '\'', '(', ')']).to_lowercase())
        .skip_while(|w| WRAPPERS.contains(&program(w)) || w.contains('='))
        .collect();
    let Some((first, args)) = words.split_first() else { return false };
    let name = program(first);
    if name == "pacman" {
        // `-Q`, `-Ss` and `-Si` only read. (Words are lowercase here.)
        let sync = |a: &String| a.starts_with("-s") && !a.starts_with("-ss") && !a.starts_with("-si");
        return args.iter().any(|a| sync(a) || a.starts_with("-r") || a.starts_with("-u"));
    }
    let Some(verb) = args.iter().find(|a| !a.starts_with('-')) else { return false };
    let global = args.iter().any(|a| a == "-g" || a == "--global" || a == "--location=global");
    match name {
        // `list`, `ls` and `root` only read.
        "npm" | "pnpm" | "bun" => {
            global
                && matches!(verb.as_str(), "install" | "i" | "add" | "update" | "uninstall" | "remove" | "rm" | "link")
        }
        "yarn" => verb == "global" && args.iter().any(|a| matches!(a.as_str(), "add" | "remove" | "upgrade")),
        "mise" => global && verb == "use",
        // On Windows `nvm use` moves every program; elsewhere only this shell.
        "nvm" if cfg!(windows) && matches!(verb.as_str(), "use" | "on" | "off") => true,
        _ => INSTALLERS.iter().any(|(names, verbs)| names.contains(&name) && verbs.contains(&verb.as_str())),
    }
}

/// `C:/tools/nvm.exe` → `nvm`.
fn program(word: &str) -> &str {
    let name = word.rsplit(['/', '\x5c']).next().unwrap_or(word);
    let name = name.strip_suffix(".exe").or_else(|| name.strip_suffix(".cmd")).unwrap_or(name);
    // `/c` is a flag, not a path.
    if word == "/c" { word } else { name }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn installs_and_global_switches_change_the_machine() {
        for c in [
            "nvm install 24",
            "cd app && nvm install 24 && node -v",
            ". ~/.nvm/nvm.sh; nvm alias default 24",
            "winget install -e --id OpenJS.NodeJS",
            "sudo apt-get install -y ruby",
            "sudo pacman -S nodejs",
            "npm install -g pnpm",
            "npm -g i pnpm",
            "yarn global add vite",
            "bash -c \"brew install node\"",
            "CI=1 C:/tools/volta.exe install node@24",
            "rustup default nightly",
            "corepack enable",
        ] {
            assert!(machine_change(c).is_some(), "{c}");
        }
        assert_eq!(machine_change("nvm use 24").is_some(), cfg!(windows));
        assert_eq!(machine_change("cd app && nvm install 24 && node -v").as_deref(), Some("nvm install 24"));
    }

    #[test]
    fn project_commands_and_questions_are_fine() {
        for c in [
            "npm install",
            "npm install --save-dev vitest",
            "npm ci && npm test",
            "npm ls -g",
            "npx -y node@24 --version",
            "nvm list",
            "node --version",
            "cargo install --path . --root ./bin",
            "brew list",
            "pacman -Q",
            "pacman -Ss node",
            "pip install -r requirements.txt",
            "grep -rn 'nvm install' README.md",
            "cat > README.md <<EOF\nnvm install 24\nEOF",
            "",
        ] {
            assert_eq!(machine_change(c), None, "{c}");
        }
    }
}
