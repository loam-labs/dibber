//! The one way Dibber starts a program.
//!
//! The Windows release is a GUI app with no console of its own, so every
//! console program it starts (git, gh, docker, sh, taskkill...) would open a
//! console window of its own for a moment. `command` asks Windows not to.
//! Output pipes work the same either way. Elsewhere it is plain
//! `Command::new`. `clippy.toml` forbids `Command::new` outside this file.

use std::ffi::OsStr;
use std::process::Command;

/// `Command::new(program)`, without a console window on Windows.
#[allow(clippy::disallowed_methods)]
pub fn command(program: impl AsRef<OsStr>) -> Command {
    let mut cmd = Command::new(program);
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        cmd.creation_flags(CREATE_NO_WINDOW);
    }
    #[cfg(not(windows))]
    let _ = &mut cmd;
    cmd
}

#[cfg(test)]
mod tests {
    #[test]
    fn output_still_comes_back() {
        let out = super::command("git").arg("--version").output().unwrap();
        assert!(String::from_utf8_lossy(&out.stdout).contains("git version"));
    }
}
