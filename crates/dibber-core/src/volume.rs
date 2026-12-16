//! A ticket's working copy in a named Docker volume (the fallback when bind mounts are slow).
//!
//! Docker Desktop on Windows serves a bind mount of an NTFS folder slowly and
//! without file-change events. So there (or with `[toolchain] mount =
//! "volume"`) the container works on a volume, and Dibber copies files
//! between the two. The host worktree stays the source of truth: Dibber's git,
//! the diff and review views never look at the volume.
//!
//! Around every command:
//! 1. `push`: files that changed on the host since the last sync go into the
//!    volume (a tar piped to `docker exec ... tar x`), files gone from the
//!    host are removed there, then a marker file is touched in the container;
//! 2. the command runs;
//! 3. `pull`: `find -newer <marker>` in the container lists what it changed
//!    (and a full listing says what it deleted). Anything `git check-ignore`
//!    calls ignored on the host (dependencies, build output) stays in the
//!    volume; the rest is copied back (`tar c -T -`).
//!
//! The host's file list is `git ls-files` (tracked, plus untracked and not
//! ignored), so `.gitignore` decides what travels. `.git` is not copied:
//! the container has the files, not the history.
//!
//! The planning and the tar format are plain functions, tested below; the
//! `docker exec` plumbing is exercised by the real-Docker test in
//! `toolchain.rs`.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::sync::Mutex;

use anyhow::{Context, Result, bail};

use crate::git::git;
use crate::setup::GENERATED_DIRS;

/// A file as the host last showed it: size and modified time (ns).
type Stamp = (u64, u128);

/// Where the container keeps the "before the command" marker.
const MARK: &str = "/tmp/dibber/sync.mark";
/// In the container's file listing: what follows is the changed list / the end.
const CHANGED: &str = "::changed::";
const END: &str = "::end::";

/// One ticket's volume, as seen from its container.
#[derive(Debug)]
pub struct Volume {
    container: String,
    /// Where the volume is mounted in the container.
    workspace: String,
    /// The user commands run as (files in the volume are theirs).
    user: Option<String>,
    /// The ticket's worktree on this machine.
    host: PathBuf,
    /// What each host file looked like when it was last synced either way.
    known: Mutex<HashMap<String, Stamp>>,
}

impl Volume {
    pub fn new(container: &str, workspace: &str, user: Option<&str>, host: &Path) -> Self {
        Self {
            container: container.into(),
            workspace: workspace.into(),
            user: user.map(String::from),
            host: host.into(),
            known: Mutex::new(HashMap::new()),
        }
    }

    /// Make the (empty, root-owned) volume root usable by the command user.
    pub fn claim(&self) -> Result<()> {
        if let Some(user) = &self.user {
            let out = self.exec("root", &format!("chown '{user}' '{}'", self.workspace), &[])?;
            ok(&out, "taking over the volume")?;
        }
        Ok(())
    }

    /// Host to volume, before a command.
    pub fn push(&self) -> Result<()> {
        let mut known = self.known.lock().unwrap_or_else(|e| e.into_inner());
        let files = host_files(&self.host)?;
        let stamps: BTreeMap<String, Stamp> = files.iter().map(|(p, f)| (p.clone(), f.stamp)).collect();
        let plan = plan_push(&known, &stamps);
        if !plan.delete.is_empty() {
            let list = plan.delete.iter().map(|p| format!("./{p}\0")).collect::<String>();
            let script = format!("cd '{}' && xargs -0 rm -f", self.workspace);
            ok(&self.exec("", &script, list.as_bytes())?, "removing files from the volume")?;
        }
        let mut entries = vec![];
        for path in &plan.send {
            let f = &files[path];
            let data = std::fs::read(self.host.join(path)).with_context(|| format!("reading {path}"))?;
            entries.push(Entry { path: path.clone(), data, exec: f.exec, mtime: f.stamp.1 as u64 / 1_000_000_000 });
        }
        let extract = if entries.is_empty() { "" } else { "tar x -f - && " };
        let script = format!(
            "mkdir -p '{ws}' /tmp/dibber && cd '{ws}' && {extract}touch -d @$(($(date +%s)-1)) {MARK}",
            ws = self.workspace
        );
        ok(&self.exec("", &script, &tar_pack(&entries)?)?, "copying files into the volume")?;
        for path in plan.delete {
            known.remove(&path);
        }
        known.extend(plan.send.into_iter().map(|p| (p.clone(), stamps[&p])));
        Ok(())
    }

    /// Volume to host, after a command.
    pub fn pull(&self) -> Result<()> {
        let mut known = self.known.lock().unwrap_or_else(|e| e.into_inner());
        let pruned = ignored_generated(&self.host)?;
        let out = self.exec("", &listing_script(&self.workspace, &pruned), &[])?;
        ok(&out, "listing the volume's files")?;
        let listing = parse_listing(&out.stdout);
        let ignored = ignored_by_git(&self.host, &listing.changed)?;
        let plan = plan_pull(&known, &listing, &ignored, &pruned);
        if !plan.fetch.is_empty() {
            let names = plan.fetch.iter().map(|p| format!("./{p}")).collect::<Vec<_>>().join("\n");
            let script = format!("cd '{}' && tar c -f - -T -", self.workspace);
            let out = self.exec("", &script, names.as_bytes())?;
            ok(&out, "copying files out of the volume")?;
            for file in tar_unpack(&out.stdout) {
                let path = file.path.strip_prefix("./").unwrap_or(&file.path);
                if !safe(path) {
                    continue;
                }
                let to = self.host.join(path);
                if let Some(dir) = to.parent() {
                    std::fs::create_dir_all(dir)?;
                }
                std::fs::write(&to, &file.data).with_context(|| format!("writing {path}"))?;
                #[cfg(unix)]
                if file.exec {
                    use std::os::unix::fs::PermissionsExt;
                    std::fs::set_permissions(&to, std::fs::Permissions::from_mode(0o755))?;
                }
                if let Some(stamp) = stamp_of(&to) {
                    known.insert(path.to_string(), stamp);
                }
            }
        }
        for path in plan.delete {
            let _ = std::fs::remove_file(self.host.join(&path));
            known.remove(&path);
        }
        Ok(())
    }

    /// `docker exec -i` a shell script, feeding it `input`. `user`: "root", or
    /// "" for the command user.
    fn exec(&self, user: &str, script: &str, input: &[u8]) -> Result<Output> {
        let mut cmd = crate::proc::command("docker");
        cmd.args(["exec", "-i"]);
        let user = if user.is_empty() { self.user.as_deref() } else { Some(user) };
        if let Some(u) = user {
            cmd.args(["--user", u]);
        }
        cmd.arg(&self.container).args(["sh", "-c", script]);
        pipe(&mut cmd, input)
    }
}

fn ok(out: &Output, what: &str) -> Result<()> {
    if !out.status.success() {
        bail!("{what} failed: {}", String::from_utf8_lossy(&out.stderr).trim());
    }
    Ok(())
}

/// Run `cmd` with `input` on its stdin, collecting its output (written from a
/// thread so a big input and a big output can't deadlock).
fn pipe(cmd: &mut Command, input: &[u8]) -> Result<Output> {
    let mut child = cmd.stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::piped()).spawn()?;
    let mut stdin = child.stdin.take().context("no stdin")?;
    Ok(std::thread::scope(|s| {
        s.spawn(move || {
            let _ = stdin.write_all(input);
        });
        child.wait_with_output()
    })?)
}

// ---------------------------------------------------------------------------
// The host's files and what to send
// ---------------------------------------------------------------------------

struct HostFile {
    stamp: Stamp,
    exec: bool,
}

fn stamp_of(path: &Path) -> Option<Stamp> {
    let meta = std::fs::symlink_metadata(path).ok().filter(|m| m.is_file())?;
    let ns = meta.modified().ok()?.duration_since(std::time::UNIX_EPOCH).ok()?.as_nanos();
    Some((meta.len(), ns))
}

/// A path that stays inside the worktree and out of `.git`.
fn safe(path: &str) -> bool {
    !path.is_empty()
        && !path.starts_with('/')
        && !path.contains(['\n', '\\', '\0'])
        && path.split('/').all(|c| !matches!(c, "" | "." | ".." | ".git"))
}

/// The files git would keep (tracked, or untracked and not ignored) that exist
/// on the host as plain files, with their stamp and executable bit.
fn host_files(host: &Path) -> Result<BTreeMap<String, HostFile>> {
    // A base export for "before" screenshots has no `.git`: all of it is wanted.
    if !host.join(".git").exists() {
        let mut out = BTreeMap::new();
        walk_files(host, "", &mut out);
        return Ok(out);
    }
    // `100755 <sha> 0\t<path>`: the mode says what is executable.
    let tracked = git(host, &["ls-files", "-z", "-s"])?;
    let others = git(host, &["ls-files", "-z", "--others", "--exclude-standard"])?;
    let listed = tracked
        .split('\0')
        .filter_map(|e| e.split_once('\t'))
        .map(|(meta, path)| (path, meta.starts_with("100755")))
        .chain(others.split('\0').filter(|p| !p.is_empty()).map(|p| (p, false)));
    let mut out = BTreeMap::new();
    for (path, exec) in listed {
        if let (true, Some(stamp)) = (safe(path), stamp_of(&host.join(path))) {
            out.insert(path.to_string(), HostFile { stamp, exec });
        }
    }
    Ok(out)
}

/// Every plain file under `dir`, for a folder that isn't a git checkout.
fn walk_files(dir: &Path, prefix: &str, out: &mut BTreeMap<String, HostFile>) {
    let Ok(entries) = std::fs::read_dir(dir) else { return };
    for e in entries.flatten() {
        let Some(name) = e.file_name().to_str().map(str::to_string) else { continue };
        let rel = if prefix.is_empty() { name } else { format!("{prefix}/{name}") };
        let Ok(kind) = e.file_type() else { continue };
        if kind.is_dir() && safe(&rel) {
            walk_files(&e.path(), &rel, out);
        } else if let (true, Some(stamp)) = (safe(&rel), stamp_of(&e.path())) {
            out.insert(rel, HostFile { stamp, exec: executable(&e.path()) });
        }
    }
}

#[cfg(unix)]
fn executable(path: &Path) -> bool {
    use std::os::unix::fs::PermissionsExt;
    std::fs::metadata(path).is_ok_and(|m| m.permissions().mode() & 0o111 != 0)
}

#[cfg(not(unix))]
fn executable(_: &Path) -> bool {
    false
}

/// What a push does.
#[derive(Debug, PartialEq)]
struct Push {
    /// Changed or new on the host since the last sync.
    send: Vec<String>,
    /// Gone from the host.
    delete: Vec<String>,
}

fn plan_push(known: &HashMap<String, Stamp>, now: &BTreeMap<String, Stamp>) -> Push {
    let send = now.iter().filter(|(p, s)| known.get(*p) != Some(s)).map(|(p, _)| p.clone()).collect();
    let mut delete: Vec<String> = known.keys().filter(|p| !now.contains_key(*p)).cloned().collect();
    delete.sort();
    Push { send, delete }
}

// ---------------------------------------------------------------------------
// The container's files and what to bring back
// ---------------------------------------------------------------------------

/// Dependency and build folders that the host's `.gitignore` ignores: the
/// volume's listing skips them (`GENERATED_DIRS` is the list `setup.rs` uses
/// for the same purpose; a repo that doesn't ignore one keeps it synced).
fn ignored_generated(host: &Path) -> Result<Vec<String>> {
    let probes: Vec<String> = GENERATED_DIRS.iter().map(|d| format!("{d}/x")).collect();
    let ignored = ignored_by_git(host, &probes)?;
    Ok(GENERATED_DIRS.iter().filter(|d| ignored.contains(&format!("{d}/x"))).map(|d| d.to_string()).collect())
}

/// Which of `paths` the host's git ignores (and doesn't track).
fn ignored_by_git(host: &Path, paths: &[String]) -> Result<HashSet<String>> {
    if paths.is_empty() {
        return Ok(HashSet::new());
    }
    // Not a checkout, like a base export: the usual generated folders count as ignored.
    if !host.join(".git").exists() {
        let generated = |p: &&String| p.split('/').next().is_some_and(|top| GENERATED_DIRS.contains(&top));
        return Ok(paths.iter().filter(generated).cloned().collect());
    }
    let input = paths.iter().map(|p| format!("{p}\0")).collect::<String>();
    let out =
        pipe(crate::proc::command("git").args(["check-ignore", "-z", "--stdin"]).current_dir(host), input.as_bytes())
            .context("running git check-ignore")?;
    // 0: some are ignored, 1: none are.
    if !matches!(out.status.code(), Some(0 | 1)) {
        bail!("git check-ignore failed: {}", String::from_utf8_lossy(&out.stderr).trim());
    }
    Ok(String::from_utf8_lossy(&out.stdout).split('\0').filter(|p| !p.is_empty()).map(String::from).collect())
}

/// A shell script that prints every file in the volume (NUL separated, as
/// `./path`), then `::changed::`, the ones newer than the marker, and `::end::`.
fn listing_script(workspace: &str, pruned: &[String]) -> String {
    let names = std::iter::once(".git").chain(pruned.iter().map(String::as_str));
    let prune = names.map(|n| format!("-name '{n}'")).collect::<Vec<_>>().join(" -o ");
    let find = format!("find . \\( {prune} \\) -prune -o -type f");
    format!(
        "cd '{workspace}' && {{ {find} -print0; printf '{CHANGED}\\0'; {find} -newer {MARK} -print0; \
         printf '{END}\\0'; }}"
    )
}

#[derive(Debug, Default, PartialEq)]
struct Listing {
    all: HashSet<String>,
    changed: Vec<String>,
    /// It ended with `::end::`: nothing was cut off, so absence means deleted.
    complete: bool,
}

fn parse_listing(out: &[u8]) -> Listing {
    let mut l = Listing::default();
    let mut changed = false;
    for entry in String::from_utf8_lossy(out).split('\0') {
        match entry {
            "" => {}
            CHANGED => changed = true,
            END => l.complete = true,
            _ => {
                let Some(path) = entry.strip_prefix("./").filter(|p| safe(p)) else { continue };
                if changed {
                    l.changed.push(path.to_string());
                } else {
                    l.all.insert(path.to_string());
                }
            }
        }
    }
    l
}

/// What a pull does.
#[derive(Debug, PartialEq)]
struct Pull {
    /// Changed in the volume, and git doesn't ignore them.
    fetch: Vec<String>,
    /// Known on the host, gone from the volume.
    delete: Vec<String>,
}

fn plan_pull(known: &HashMap<String, Stamp>, listing: &Listing, ignored: &HashSet<String>, pruned: &[String]) -> Pull {
    let fetch = listing.changed.iter().filter(|p| !ignored.contains(*p)).cloned().collect();
    // Not listed because the listing skipped that folder is not the same as deleted.
    let skipped = |p: &str| p.split('/').any(|c| pruned.iter().any(|d| d == c));
    let mut delete: Vec<String> = if listing.complete {
        known.keys().filter(|p| !listing.all.contains(*p) && !skipped(p)).cloned().collect()
    } else {
        vec![]
    };
    delete.sort();
    Pull { fetch, delete }
}

// ---------------------------------------------------------------------------
// tar (ustar), just enough to move regular files
// ---------------------------------------------------------------------------

struct Entry {
    path: String,
    data: Vec<u8>,
    exec: bool,
    /// Seconds since the epoch.
    mtime: u64,
}

fn octal(field: &mut [u8], value: u64) {
    let text = format!("{value:0width$o}", width = field.len() - 1);
    field[..text.len()].copy_from_slice(text.as_bytes());
}

/// A ustar archive of `entries` (paths up to 255 bytes).
fn tar_pack(entries: &[Entry]) -> Result<Vec<u8>> {
    let mut out = vec![];
    for e in entries {
        // A long path goes in the `prefix` field, split at a `/`.
        let (prefix, name) = if e.path.len() <= 100 {
            ("", e.path.as_str())
        } else {
            let cut = e.path.match_indices('/').map(|(i, _)| i).find(|&i| i <= 155 && e.path.len() - i - 1 <= 100);
            let cut = cut.with_context(|| format!("the path is too long to sync: {}", e.path))?;
            (&e.path[..cut], &e.path[cut + 1..])
        };
        let mut h = [0u8; 512];
        h[..name.len()].copy_from_slice(name.as_bytes());
        octal(&mut h[100..108], if e.exec { 0o755 } else { 0o644 });
        octal(&mut h[108..116], 0);
        octal(&mut h[116..124], 0);
        octal(&mut h[124..136], e.data.len() as u64);
        octal(&mut h[136..148], e.mtime);
        h[156] = b'0';
        h[257..263].copy_from_slice(b"ustar\0");
        h[263..265].copy_from_slice(b"00");
        h[345..345 + prefix.len()].copy_from_slice(prefix.as_bytes());
        h[148..156].fill(b' ');
        let sum: u32 = h.iter().map(|b| *b as u32).sum();
        h[148..155].copy_from_slice(format!("{sum:06o}\0").as_bytes());
        h[155] = b' ';
        out.extend_from_slice(&h);
        out.extend_from_slice(&e.data);
        out.resize(out.len().div_ceil(512) * 512, 0);
    }
    out.extend_from_slice(&[0u8; 1024]);
    Ok(out)
}

struct Unpacked {
    path: String,
    data: Vec<u8>,
    /// Only used where the host has an executable bit.
    #[cfg_attr(not(unix), allow(dead_code))]
    exec: bool,
}

/// The regular files in a tar from busybox or GNU `tar c` (long names come as
/// a GNU `L` entry or a pax `path=` record). Directories and links are skipped.
fn tar_unpack(tar: &[u8]) -> Vec<Unpacked> {
    let text = |b: &[u8]| String::from_utf8_lossy(&b[..b.iter().position(|c| *c == 0).unwrap_or(b.len())]).into_owned();
    let number = |b: &[u8]| u64::from_str_radix(text(b).trim(), 8).unwrap_or(0);
    let mut out = vec![];
    let mut long: Option<String> = None;
    let mut at = 0;
    while at + 512 <= tar.len() && tar[at..at + 512].iter().any(|b| *b != 0) {
        let h = &tar[at..at + 512];
        let size = number(&h[124..136]) as usize;
        let body = tar.get(at + 512..at + 512 + size).unwrap_or_default();
        at += 512 + size.div_ceil(512) * 512;
        match h[156] {
            b'0' | 0 => {
                let prefix = if &h[257..262] == b"ustar" { text(&h[345..500]) } else { String::new() };
                let name = long.take().unwrap_or_else(|| match prefix.is_empty() {
                    true => text(&h[..100]),
                    false => format!("{prefix}/{}", text(&h[..100])),
                });
                out.push(Unpacked { path: name, data: body.to_vec(), exec: number(&h[100..108]) & 0o100 != 0 });
            }
            b'L' => long = Some(text(body)),
            b'x' => {
                // `<len> path=<name>\n` records.
                long = String::from_utf8_lossy(body)
                    .lines()
                    .find_map(|l| l.split_once(' ').and_then(|(_, kv)| kv.strip_prefix("path=")))
                    .map(String::from);
            }
            _ => {}
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn stamps(files: &[(&str, u64)]) -> BTreeMap<String, Stamp> {
        files.iter().map(|(p, n)| (p.to_string(), (*n, *n as u128))).collect()
    }

    #[test]
    fn a_push_sends_what_changed_and_removes_what_went() {
        let mut known: HashMap<String, Stamp> =
            stamps(&[("a.rs", 1), ("b.rs", 2), ("gone.rs", 3)]).into_iter().collect();
        let now = stamps(&[("a.rs", 1), ("b.rs", 9), ("new/c.rs", 4)]);
        let plan = plan_push(&known, &now);
        assert_eq!(plan, Push { send: vec!["b.rs".into(), "new/c.rs".into()], delete: vec!["gone.rs".into()] });
        known = now.into_iter().collect();
        let again = plan_push(&known, &stamps(&[("a.rs", 1), ("b.rs", 9), ("new/c.rs", 4)]));
        assert_eq!(again, Push { send: vec![], delete: vec![] }, "nothing changed, nothing sent");
        assert_eq!(plan_push(&HashMap::new(), &stamps(&[("x", 1)])).send, ["x"], "the first push sends everything");
    }

    #[test]
    fn a_pull_brings_back_changed_files_git_does_not_ignore() {
        let known: HashMap<String, Stamp> =
            stamps(&[("src/a.rs", 1), ("old.txt", 2), ("build/keep.js", 3)]).into_iter().collect();
        let all: HashSet<String> = ["src/a.rs", "src/new.rs", "node_modules/x/i.js"].map(String::from).into();
        let listing = Listing {
            all,
            changed: ["src/new.rs", "node_modules/x/i.js", "target/debug/app"].map(String::from).to_vec(),
            complete: true,
        };
        let ignored: HashSet<String> = ["node_modules/x/i.js", "target/debug/app"].map(String::from).into();
        let pull = plan_pull(&known, &listing, &ignored, &["build".to_string()]);
        assert_eq!(pull.fetch, ["src/new.rs"], "dependencies and build output stay in the volume");
        assert_eq!(pull.delete, ["old.txt"], "deleted in the volume; a skipped folder's files are not judged");
        let cut = Listing { complete: false, ..listing };
        assert!(plan_pull(&known, &cut, &ignored, &[]).delete.is_empty(), "a cut-off listing deletes nothing");
    }

    #[test]
    fn the_listing_script_skips_git_and_ignored_generated_folders() {
        let script = listing_script("/work", &["node_modules".into(), "target".into()]);
        assert!(script.contains("-name '.git' -o -name 'node_modules' -o -name 'target' \\) -prune"), "{script}");
        assert!(script.contains(&format!("-newer {MARK}")), "{script}");
        let out = b"./a.rs\0./sub/b.rs\0::changed::\0./sub/b.rs\0../escape\0./.git/x\0::end::\0";
        let l = parse_listing(out);
        assert_eq!(l.changed, ["sub/b.rs"], "paths that leave the tree or enter .git are dropped");
        assert_eq!(l.all.len(), 2);
        assert!(l.complete);
        assert!(!parse_listing(b"./a.rs\0").complete);
    }

    #[test]
    fn a_folder_without_git_lists_every_file() {
        let dir = std::env::temp_dir().join(format!("dibber-export-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("app/games")).unwrap();
        std::fs::write(dir.join("package.json"), "{}").unwrap();
        std::fs::write(dir.join("app/games/page.tsx"), "x").unwrap();
        let files = host_files(&dir).unwrap();
        assert_eq!(files.keys().collect::<Vec<_>>(), ["app/games/page.tsx", "package.json"]);
        let probes = vec!["node_modules/x".to_string(), "app/games/page.tsx".to_string()];
        assert_eq!(ignored_by_git(&dir, &probes).unwrap(), HashSet::from(["node_modules/x".to_string()]));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn paths_stay_inside_the_worktree() {
        assert!(safe("src/a.rs") && safe("a b/c.rs"));
        for bad in ["", "/etc/passwd", "../x", "a/../x", ".git/config", "a/.git/x", "a\\b", "a\nb", "a//b"] {
            assert!(!safe(bad), "{bad:?}");
        }
    }

    #[test]
    fn tar_round_trips_files_long_paths_and_the_executable_bit() {
        let long = format!("{}/deep/file.txt", "d".repeat(120));
        let entries = vec![
            Entry { path: "a.txt".into(), data: b"hello".to_vec(), exec: false, mtime: 1_700_000_000 },
            Entry { path: "bin/run.sh".into(), data: vec![b'x'; 1000], exec: true, mtime: 1 },
            Entry { path: long.clone(), data: vec![], exec: false, mtime: 1 },
        ];
        let tar = tar_pack(&entries).unwrap();
        assert_eq!(tar.len() % 512, 0);
        let got = tar_unpack(&tar);
        assert_eq!(got.len(), 3);
        assert_eq!((got[0].path.as_str(), got[0].data.as_slice(), got[0].exec), ("a.txt", &b"hello"[..], false));
        assert_eq!((got[1].path.as_str(), got[1].data.len(), got[1].exec), ("bin/run.sh", 1000, true));
        assert_eq!(got[2].path, long);
        let too_long = Entry { path: "x".repeat(300), data: vec![], exec: false, mtime: 0 };
        assert!(tar_pack(&[too_long]).is_err());
    }
}
