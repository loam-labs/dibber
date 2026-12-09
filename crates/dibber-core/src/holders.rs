//! Which process is holding a folder open? Asked when a worktree can't be
//! deleted, so the message can say "held by Code (pid 4242)" instead of
//! "a process is probably still running in it".
//!
//! Windows asks the Restart Manager (the API installers use to find what
//! locks a file); Unix runs `lsof +D` if it is installed. Best effort: no
//! answer is an empty list, never an error. The Restart Manager only knows
//! open files, not a process whose working directory is the folder.

use std::path::Path;

/// A process with something open under a folder.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Holder {
    pub name: String,
    pub pid: u32,
}

/// "held by Code (pid 4242), node (pid 17)"; empty when nobody is named.
pub fn describe(holders: &[Holder]) -> String {
    if holders.is_empty() {
        return String::new();
    }
    let list: Vec<String> = holders.iter().map(|h| format!("{} (pid {})", h.name, h.pid)).collect();
    format!("held by {}", list.join(", "))
}

/// The processes holding files open under `dir`.
pub fn holders(dir: &Path) -> Vec<Holder> {
    #[cfg(windows)]
    return windows_impl::holders(dir);
    #[cfg(not(windows))]
    return lsof(dir);
}

/// Parse `lsof +D` output: a header line, then `COMMAND PID USER FD ...`.
/// lsof writes a space inside a command name as `\x20`.
#[cfg_attr(windows, allow(dead_code))]
fn parse_lsof(out: &str) -> Vec<Holder> {
    let mut found: Vec<Holder> = vec![];
    for line in out.lines().skip(1) {
        let mut cols = line.split_whitespace();
        let (Some(cmd), Some(pid)) = (cols.next(), cols.next()) else { continue };
        let Ok(pid) = pid.parse::<u32>() else { continue };
        let h = Holder { name: cmd.replace("\\x20", " "), pid };
        if !found.contains(&h) {
            found.push(h);
        }
    }
    found
}

#[cfg(not(windows))]
fn lsof(dir: &Path) -> Vec<Holder> {
    let out = crate::proc::command("lsof").arg("+D").arg(dir).output();
    match out {
        Ok(o) => parse_lsof(&String::from_utf8_lossy(&o.stdout)),
        Err(_) => vec![], // lsof isn't installed: skip
    }
}

#[cfg(windows)]
mod windows_impl {
    use std::os::windows::ffi::OsStrExt;
    use std::path::{Path, PathBuf};

    use windows::Win32::System::RestartManager::{
        CCH_RM_SESSION_KEY, RM_PROCESS_INFO, RmEndSession, RmGetList, RmRegisterResources, RmStartSession,
    };
    use windows::core::{PCWSTR, PWSTR};

    use super::Holder;

    /// Files the Restart Manager is asked about; a folder is far more than it needs.
    const MAX_FILES: usize = 2000;
    const ERROR_MORE_DATA: u32 = 234;

    fn files_under(dir: &Path) -> Vec<PathBuf> {
        let mut files = vec![];
        let mut todo = vec![dir.to_path_buf()];
        while let Some(d) = todo.pop() {
            let Ok(entries) = std::fs::read_dir(&d) else { continue };
            for e in entries.flatten() {
                let Ok(kind) = e.file_type() else { continue };
                if kind.is_dir() {
                    todo.push(e.path());
                } else if kind.is_file() && files.len() < MAX_FILES {
                    files.push(e.path());
                }
            }
        }
        files
    }

    pub fn holders(dir: &Path) -> Vec<Holder> {
        let wide: Vec<Vec<u16>> =
            files_under(dir).iter().map(|f| f.as_os_str().encode_wide().chain(Some(0)).collect()).collect();
        if wide.is_empty() {
            return vec![];
        }
        let names: Vec<PCWSTR> = wide.iter().map(|w| PCWSTR(w.as_ptr())).collect();
        let mut session = 0u32;
        let mut key = [0u16; CCH_RM_SESSION_KEY as usize + 1];
        // SAFETY: plain Win32 calls; `wide` and `names` outlive the session,
        // and the session is always ended below.
        unsafe {
            if RmStartSession(&mut session, None, PWSTR(key.as_mut_ptr())).0 != 0 {
                return vec![];
            }
            let found = list(session, &names);
            let _ = RmEndSession(session);
            found
        }
    }

    /// # Safety
    /// `session` is open and the pointers in `names` are valid.
    unsafe fn list(session: u32, names: &[PCWSTR]) -> Vec<Holder> {
        unsafe {
            if RmRegisterResources(session, Some(names), None, None).0 != 0 {
                return vec![];
            }
            let (mut needed, mut have, mut reasons) = (0u32, 0u32, 0u32);
            let mut infos: Vec<RM_PROCESS_INFO> = vec![];
            for _ in 0..3 {
                let err =
                    RmGetList(session, &mut needed, &mut have, infos.first_mut().map(|i| i as *mut _), &mut reasons);
                if err.0 == 0 {
                    infos.truncate(have as usize);
                    break;
                }
                if err.0 != ERROR_MORE_DATA {
                    return vec![];
                }
                // Room for what it said it needs, plus any that started since.
                infos.resize(needed as usize + 4, RM_PROCESS_INFO::default());
                have = infos.len() as u32;
            }
            infos
                .iter()
                .take(have as usize)
                .map(|i| {
                    let end = i.strAppName.iter().position(|c| *c == 0).unwrap_or(i.strAppName.len());
                    Holder { name: String::from_utf16_lossy(&i.strAppName[..end]), pid: i.Process.dwProcessId }
                })
                .collect()
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_lsof_output() {
        let out = "COMMAND   PID  USER   FD   TYPE DEVICE SIZE/OFF NODE NAME\n\
                   node     4242 me     cwd    DIR    8,1     4096    2 /w/T-1\n\
                   node     4242 me      12r   REG    8,1      100    3 /w/T-1/a.js\n\
                   Code\\x20Helper 17 me  cwd    DIR    8,1     4096    2 /w/T-1/src\n";
        assert_eq!(
            parse_lsof(out),
            [Holder { name: "node".into(), pid: 4242 }, Holder { name: "Code Helper".into(), pid: 17 }]
        );
        assert!(parse_lsof("").is_empty());
        assert!(parse_lsof("lsof: WARNING: can't stat() fuse\n").is_empty());
        assert_eq!(describe(&parse_lsof(out)), "held by node (pid 4242), Code Helper (pid 17)");
        assert_eq!(describe(&[]), "");
    }

    #[cfg(windows)]
    #[test]
    fn names_our_own_process_when_it_holds_a_file_open() {
        let dir = std::env::temp_dir().join(format!("dibber-holders-{}", std::process::id()));
        std::fs::create_dir_all(dir.join("sub")).unwrap();
        let path = dir.join("sub").join("held.txt");
        std::fs::write(&path, "x").unwrap();
        let _open = std::fs::File::open(&path).unwrap();
        let found = holders(&dir);
        let _ = std::fs::remove_dir_all(&dir);
        assert!(found.iter().any(|h| h.pid == std::process::id()), "expected our pid in {found:?}");
        assert!(found.iter().all(|h| !h.name.is_empty()));
    }
}
