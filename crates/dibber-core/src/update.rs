//! Updates: is there a newer Dibber on GitHub Releases, and getting it.
//!
//! Nothing here installs on its own: the app checks (if you let it), tells
//! you, and only downloads and swaps when you click Update.
//!
//! - **Check:** one GET to the GitHub Releases API. It carries no identifier,
//!   unless the env var named in `[updates] token_env` is set (needed while
//!   the repo is private).
//! - **Trust:** every release has `SHA256SUMS.txt` signed with minisign. The
//!   public key is compiled in. An asset is used only if the signature is
//!   good and its sha256 matches.
//! - **Identity:** a release candidate is a numbered build of the final
//!   version, as Mozilla numbers its candidates. The binary says `0.1.0`;
//!   the release workflow compiles in the build number and commit. Promoting
//!   a candidate republishes its files unchanged as `v0.1.0`, so the build
//!   people download is the build that was tested.
//! - **Swap:** the running binary (Windows, Linux), the AppImage, or the
//!   macOS app bundle is replaced; the app then restarts itself.
//!
//! Blocking calls only (ureq): the app runs them on a background thread.

use std::io::Read;
use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::{Context, Result, bail};
use semver::Version;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::config::dibber_home;

/// Where releases come from.
pub const REPO: &str = "loam-labs/dibber";

/// The minisign public key release checksums are signed with (base64 line of
/// the `.pub` file). The secret half lives only in the release workflow's
/// `MINISIGN_SECRET_KEY` secret.
pub const PUBLIC_KEY: &str = "RWQEedNwRVhWtEs4sLyHyKF7aNVteJPpM5vYErtJvmy0XWxCFM2CS0t3";

/// The signed checksum list on every release, and its signature.
pub const SUMS: &str = "SHA256SUMS.txt";
pub const SUMS_SIG: &str = "SHA256SUMS.txt.minisig";

/// A download bigger than this isn't a Dibber build.
const MAX_ASSET: u64 = 400 * 1024 * 1024;
const MAX_SMALL: u64 = 1024 * 1024;

/// The candidate number of this build, from the release workflow. None for
/// a build made anywhere else.
pub fn build() -> Option<&'static str> {
    option_env!("DIBBER_BUILD").filter(|b| !b.is_empty())
}

/// The commit this build was made from, from the release workflow.
pub fn commit() -> Option<&'static str> {
    option_env!("DIBBER_COMMIT").filter(|c| !c.is_empty())
}

/// The version this binary is, as people see it: never a candidate number.
pub fn version() -> Version {
    Version::parse(env!("CARGO_PKG_VERSION")).expect("the crate version is semver")
}

/// Where this build sits among releases, for choosing an update: candidate 3
/// of 0.1.0 sits at `0.1.0-rc.3`, a build from elsewhere at its version.
pub fn current() -> Version {
    identity(version(), build())
}

fn identity(mut version: Version, build: Option<&str>) -> Version {
    let n = build.and_then(|b| b.parse::<u64>().ok());
    if let Some(n) = n.filter(|_| version.pre.is_empty()) {
        version.pre = semver::Prerelease::new(&format!("rc.{n}")).expect("rc.N is a valid pre-release");
    }
    version
}

/// The line under the version in Settings: "Build 3, commit abc1234." or
/// "Development build."
pub fn build_line() -> String {
    describe_build(build(), commit())
}

fn describe_build(build: Option<&str>, commit: Option<&str>) -> String {
    let short = commit.map(|c| &c[..c.len().min(7)]);
    match (build, short) {
        (Some(b), Some(c)) => format!("Build {b}, commit {c}."),
        (Some(b), None) => format!("Build {b}."),
        (None, Some(c)) => format!("Commit {c}."),
        (None, None) => "Development build.".into(),
    }
}

/// One release on GitHub.
#[derive(Clone, Debug, PartialEq)]
pub struct Release {
    pub version: Version,
    pub tag: String,
    /// Release notes (markdown, from CHANGELOG.md).
    pub notes: String,
    /// The release page, for "Release notes".
    pub url: String,
    pub prerelease: bool,
    /// The full commit sha it was built from, when GitHub reports one: 40 hex
    /// digits, or 64 in a SHA-256 repository like this one.
    pub commit: Option<String>,
    pub assets: Vec<Asset>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Asset {
    pub name: String,
    /// The API URL: works for private repos with a token, and public ones without.
    pub api_url: String,
    pub size: u64,
}

/// Releases from the API's JSON. Drafts and tags that aren't semver are skipped.
pub fn parse_releases(json: &Value) -> Vec<Release> {
    let Some(list) = json.as_array() else { return vec![] };
    list.iter()
        .filter(|r| !r.get("draft").and_then(Value::as_bool).unwrap_or(false))
        .filter_map(|r| {
            let tag = r.get("tag_name")?.as_str()?.to_string();
            let version = Version::parse(tag.strip_prefix('v').unwrap_or(&tag)).ok()?;
            let assets = r
                .get("assets")
                .and_then(Value::as_array)
                .map(|a| {
                    a.iter()
                        .filter_map(|a| {
                            Some(Asset {
                                name: a.get("name")?.as_str()?.to_string(),
                                api_url: a.get("url")?.as_str()?.to_string(),
                                size: a.get("size").and_then(Value::as_u64).unwrap_or(0),
                            })
                        })
                        .collect()
                })
                .unwrap_or_default();
            Some(Release {
                version,
                tag,
                notes: r.get("body").and_then(Value::as_str).unwrap_or("").replace("\r\n", "\n"),
                url: r.get("html_url").and_then(Value::as_str).unwrap_or("").to_string(),
                prerelease: r.get("prerelease").and_then(Value::as_bool).unwrap_or(false),
                // The release workflow sets target_commitish to the sha; a
                // release made by hand may name a branch instead.
                commit: r
                    .get("target_commitish")
                    .and_then(Value::as_str)
                    .filter(|c| matches!(c.len(), 40 | 64) && c.chars().all(|ch| ch.is_ascii_hexdigit()))
                    .map(str::to_ascii_lowercase),
                assets,
            })
        })
        .collect()
}

/// The newest release above `current`. Pre-releases count only when asked
/// for (or when the release's version itself says so and you opted in). A
/// release built from `commit` is skipped: it's this build, promoted.
pub fn pick(releases: Vec<Release>, current: &Version, commit: Option<&str>, include_pre: bool) -> Option<Release> {
    releases
        .into_iter()
        .filter(|r| &r.version > current)
        .filter(|r| commit.is_none_or(|c| r.commit.as_deref() != Some(&c.to_ascii_lowercase())))
        .filter(|r| include_pre || (!r.prerelease && r.version.pre.is_empty()))
        .max_by(|a, b| a.version.cmp(&b.version))
}

fn agent(timeout: Duration) -> ureq::Agent {
    // ureq drops Authorization on redirects to another host (the asset store).
    ureq::AgentBuilder::new().timeout(timeout).user_agent(concat!("dibber/", env!("CARGO_PKG_VERSION"))).build()
}

fn get(http: &ureq::Agent, url: &str, token: Option<&str>, accept: &str) -> Result<ureq::Response> {
    let call = |token: Option<&str>| {
        let mut req = http.get(url).set("Accept", accept).set("X-GitHub-Api-Version", "2022-11-28");
        if let Some(t) = token {
            req = req.set("Authorization", &format!("Bearer {t}"));
        }
        req.call().map_err(Box::new)
    };
    let result = match call(token) {
        // A stale token shouldn't stop a public check.
        Err(e) if token.is_some() && matches!(*e, ureq::Error::Status(401, _)) => call(None),
        r => r,
    };
    result
        .map_err(|e| match *e {
            ureq::Error::Status(404, _) => anyhow::anyhow!(
                "GitHub says not found. While the repo is private, Dibber needs a GitHub token with access to it in the \
                 env var named by [updates] token_env (GITHUB_TOKEN unless you changed it)"
            ),
            e => anyhow::Error::new(e),
        })
        .with_context(|| format!("fetching {url}"))
}

fn read_capped(r: ureq::Response, max: u64) -> Result<Vec<u8>> {
    let mut bytes = vec![];
    r.into_reader().take(max + 1).read_to_end(&mut bytes)?;
    if bytes.len() as u64 > max {
        bail!("response larger than {max} bytes");
    }
    Ok(bytes)
}

/// Ask GitHub for the newest release above this binary's version.
pub fn check(token: Option<&str>, include_pre: bool) -> Result<Option<Release>> {
    let http = agent(Duration::from_secs(15));
    let url = format!("https://api.github.com/repos/{REPO}/releases?per_page=100");
    let body = read_capped(get(&http, &url, token, "application/vnd.github+json")?, 4 * MAX_SMALL)?;
    let json: Value = serde_json::from_slice(&body).context("GitHub's answer isn't JSON")?;
    Ok(pick(parse_releases(&json), &current(), commit(), include_pre))
}

// ---------------------------------------------------------------------------
// Which build this is
// ---------------------------------------------------------------------------

/// The kind of build running, which decides the asset and how it's swapped.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Platform {
    Windows,
    MacArm,
    MacIntel,
    /// The plain binary from the tar.gz.
    Linux,
    /// Running from an AppImage (`$APPIMAGE` is set).
    AppImage,
}

impl Platform {
    /// This build, or None where no release build exists.
    pub fn current() -> Option<Self> {
        if cfg!(all(windows, target_arch = "x86_64")) {
            Some(Self::Windows)
        } else if cfg!(all(target_os = "macos", target_arch = "aarch64")) {
            Some(Self::MacArm)
        } else if cfg!(all(target_os = "macos", target_arch = "x86_64")) {
            Some(Self::MacIntel)
        } else if cfg!(all(target_os = "linux", target_arch = "x86_64")) {
            Some(if std::env::var_os("APPIMAGE").is_some() { Self::AppImage } else { Self::Linux })
        } else {
            None
        }
    }

    fn target(self) -> &'static str {
        match self {
            Self::Windows => "x86_64-pc-windows-msvc",
            Self::MacArm => "aarch64-apple-darwin",
            Self::MacIntel => "x86_64-apple-darwin",
            Self::Linux | Self::AppImage => "x86_64-unknown-linux-gnu",
        }
    }

    /// The release asset this build updates from (see `script/package.sh`).
    pub fn asset_name(self, v: &Version) -> String {
        let base = format!("dibber-{v}-{}", self.target());
        match self {
            Self::Windows => format!("{base}.exe"),
            Self::MacArm | Self::MacIntel => format!("{base}.app.tar.gz"),
            Self::Linux => base,
            Self::AppImage => format!("{base}.AppImage"),
        }
    }
}

// ---------------------------------------------------------------------------
// Download and verify
// ---------------------------------------------------------------------------

/// A downloaded, verified update waiting for a restart.
#[derive(Clone, Debug, PartialEq)]
pub struct Staged {
    pub version: Version,
    pub file: PathBuf,
    pub platform: Platform,
}

/// The sha256 that `sums` (sha256sum output) lists for `name`.
pub fn sums_lookup(sums: &str, name: &str) -> Option<String> {
    sums.lines().find_map(|l| {
        let (hash, file) = l.trim().split_once(char::is_whitespace)?;
        let file = file.trim_start().trim_start_matches('*');
        (file == name && hash.len() == 64 && hash.chars().all(|c| c.is_ascii_hexdigit()))
            .then(|| hash.to_ascii_lowercase())
    })
}

/// Refuse `sums` unless `sig` is a good minisign signature of it by `key`.
pub fn verify_sums(sums: &[u8], sig: &str, key: &str) -> Result<()> {
    let key = minisign_verify::PublicKey::from_base64(key).map_err(|e| anyhow::anyhow!("bad public key: {e}"))?;
    let sig = minisign_verify::Signature::decode(sig).map_err(|e| anyhow::anyhow!("unreadable signature: {e}"))?;
    key.verify(sums, &sig, false).map_err(|e| anyhow::anyhow!("the checksums aren't signed by Dibber's key ({e})"))
}

/// Where updates are downloaded to.
pub fn updates_dir() -> PathBuf {
    dibber_home().join("updates")
}

/// Download this build's asset of `release`, check it, and stage it.
/// `progress(done, total)` is called as bytes arrive.
pub fn download(release: &Release, token: Option<&str>, mut progress: impl FnMut(u64, u64)) -> Result<Staged> {
    let platform = Platform::current().context("there is no release build for this system")?;
    let name = platform.asset_name(&release.version);
    let find = |n: &str| {
        release.assets.iter().find(|a| a.name == n).with_context(|| format!("release {} has no {n}", release.tag))
    };
    let (asset, sums_asset, sig_asset) = (find(&name)?, find(SUMS)?, find(SUMS_SIG)?);
    let http = agent(Duration::from_secs(30));
    let octet = "application/octet-stream";
    let sums = read_capped(get(&http, &sums_asset.api_url, token, octet)?, MAX_SMALL)?;
    let sig = read_capped(get(&http, &sig_asset.api_url, token, octet)?, MAX_SMALL)?;
    verify_sums(&sums, &String::from_utf8_lossy(&sig), PUBLIC_KEY)?;
    let want =
        sums_lookup(&String::from_utf8_lossy(&sums), &name).with_context(|| format!("{SUMS} doesn't list {name}"))?;

    let dir = updates_dir().join(release.version.to_string());
    std::fs::create_dir_all(&dir).with_context(|| format!("creating {}", dir.display()))?;
    let file = dir.join(&name);
    let part = dir.join(format!("{name}.part"));
    let http = agent(Duration::from_secs(600));
    let mut reader = get(&http, &asset.api_url, token, octet)?.into_reader().take(MAX_ASSET + 1);
    let mut out = std::fs::File::create(&part).with_context(|| format!("creating {}", part.display()))?;
    let mut hasher = <sha2::Sha256 as sha2::Digest>::new();
    let (mut done, mut buf) = (0u64, vec![0u8; 64 * 1024]);
    loop {
        let n = reader.read(&mut buf)?;
        if n == 0 {
            break;
        }
        sha2::Digest::update(&mut hasher, &buf[..n]);
        std::io::Write::write_all(&mut out, &buf[..n])?;
        done += n as u64;
        if done > MAX_ASSET {
            bail!("{name} is larger than any Dibber build; refusing it");
        }
        progress(done, asset.size.max(done));
    }
    drop(out);
    let got: String = sha2::Digest::finalize(hasher).iter().map(|b| format!("{b:02x}")).collect();
    if got != want {
        let _ = std::fs::remove_file(&part);
        bail!("{name} doesn't match its signed checksum; refusing it");
    }
    std::fs::rename(&part, &file)?;
    Ok(Staged { version: release.version.clone(), file, platform })
}

// ---------------------------------------------------------------------------
// Swap and restart
// ---------------------------------------------------------------------------

/// What gets replaced: a file (binary or AppImage) or a macOS app bundle.
#[derive(Clone, Debug, PartialEq)]
pub enum InstallTarget {
    File(PathBuf),
    Bundle(PathBuf),
}

impl InstallTarget {
    /// The running install, for `platform`.
    pub fn find(platform: Platform) -> Result<Self> {
        let exe = std::env::current_exe().context("can't tell where Dibber is installed")?;
        Ok(match platform {
            Platform::AppImage => {
                Self::File(std::env::var_os("APPIMAGE").map(PathBuf::from).context("APPIMAGE unset")?)
            }
            Platform::MacArm | Platform::MacIntel => Self::Bundle(
                exe.ancestors()
                    .find(|p| p.extension().is_some_and(|e| e == "app"))
                    .context("Dibber isn't running from an .app bundle")?
                    .to_path_buf(),
            ),
            Platform::Windows | Platform::Linux => Self::File(exe),
        })
    }

    fn path(&self) -> &Path {
        match self {
            Self::File(p) | Self::Bundle(p) => p,
        }
    }

    /// Can we replace it? (Not in Program Files or /usr/bin without admin.)
    pub fn writable(&self) -> Result<()> {
        let dir = self.path().parent().context("install has no folder")?;
        let probe = dir.join(".dibber-update-probe");
        std::fs::write(&probe, b"").with_context(|| {
            format!("{} isn't writable: download the new version from the release page instead", dir.display())
        })?;
        let _ = std::fs::remove_file(probe);
        Ok(())
    }

    /// What to launch after the swap.
    pub fn launcher(&self) -> PathBuf {
        match self {
            Self::File(p) => p.clone(),
            Self::Bundle(b) => b.join("Contents/MacOS/dibber"),
        }
    }
}

/// Replace the running install with `staged`. Returns what to launch next.
pub fn apply(staged: &Staged) -> Result<PathBuf> {
    let target = InstallTarget::find(staged.platform)?;
    target.writable()?;
    match (&target, staged.platform) {
        (InstallTarget::File(_), Platform::Windows | Platform::Linux) => {
            set_executable(&staged.file)?;
            self_replace::self_replace(&staged.file).context("replacing the running binary")?;
        }
        (InstallTarget::File(path), _) => {
            // An AppImage: copy next to it, then rename over (atomic on one disk).
            let tmp = path.with_extension("AppImage.new");
            std::fs::copy(&staged.file, &tmp)?;
            set_executable(&tmp)?;
            std::fs::rename(&tmp, path).context("replacing the AppImage")?;
        }
        (InstallTarget::Bundle(bundle), _) => {
            let parent = bundle.parent().context("bundle has no folder")?;
            let unpack = parent.join(format!(".dibber-update-{}", staged.version));
            let _ = std::fs::remove_dir_all(&unpack);
            std::fs::create_dir_all(&unpack)?;
            let ok = crate::proc::command("tar")
                .arg("-xzf")
                .arg(&staged.file)
                .arg("-C")
                .arg(&unpack)
                .status()
                .context("running tar")?
                .success();
            let new = unpack.join("Dibber.app");
            if !ok || !new.is_dir() {
                let _ = std::fs::remove_dir_all(&unpack);
                bail!("the update archive has no Dibber.app");
            }
            let old = parent.join(format!(".dibber-old-{}.app", current()));
            let _ = std::fs::remove_dir_all(&old);
            std::fs::rename(bundle, &old).context("moving the old app aside")?;
            if let Err(e) = std::fs::rename(&new, bundle) {
                let _ = std::fs::rename(&old, bundle);
                return Err(e).context("moving the new app in");
            }
            let _ = std::fs::remove_dir_all(&old);
            let _ = std::fs::remove_dir_all(&unpack);
        }
    }
    let _ = std::fs::remove_dir_all(updates_dir());
    Ok(target.launcher())
}

#[cfg(unix)]
fn set_executable(path: &Path) -> Result<()> {
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755))?;
    Ok(())
}

#[cfg(not(unix))]
fn set_executable(_: &Path) -> Result<()> {
    Ok(())
}

/// Env var a relaunched app sees: wait for the old one to exit, don't hand over to it.
pub const RELAUNCH_ENV: &str = "DIBBER_RELAUNCH";

/// Start the new version. The caller quits right after.
pub fn relaunch(exe: &Path) -> Result<()> {
    crate::proc::command(exe).env(RELAUNCH_ENV, "1").spawn().with_context(|| format!("starting {}", exe.display()))?;
    Ok(())
}

// ---------------------------------------------------------------------------
// Notes preview and remembered state
// ---------------------------------------------------------------------------

/// The first `n` bullets of the release notes (markdown), for the toast.
/// Wrapped bullet lines are joined; with no bullets, the first `n` lines.
pub fn preview(notes: &str, n: usize) -> String {
    let mut bullets: Vec<String> = vec![];
    for line in notes.lines() {
        let t = line.trim();
        if let Some(b) = t.strip_prefix("- ").or_else(|| t.strip_prefix("* ")) {
            bullets.push(format!("- {b}"));
        } else if !t.is_empty() && line.starts_with(' ') && !bullets.is_empty() {
            let last = bullets.last_mut().expect("non-empty");
            last.push(' ');
            last.push_str(t);
        }
    }
    if bullets.is_empty() {
        bullets =
            notes.lines().map(str::trim).filter(|l| !l.is_empty() && !l.starts_with('#')).map(String::from).collect();
    }
    let more = bullets.len() > n;
    let mut out = bullets.into_iter().take(n).collect::<Vec<_>>().join("\n");
    if more {
        out.push_str("\n\n…and more in the release notes.");
    }
    out
}

/// What the app remembers between runs (`~/.dibber/update-state.json`).
#[derive(Serialize, Deserialize, Clone, Debug, Default, PartialEq)]
#[serde(default)]
pub struct UpdateState {
    pub last_check: Option<chrono::DateTime<chrono::Utc>>,
    /// The version whose toast you dismissed: not shown again (Settings still shows it).
    pub dismissed: Option<String>,
}

impl UpdateState {
    fn path() -> PathBuf {
        dibber_home().join("update-state.json")
    }

    pub fn load() -> Self {
        std::fs::read(Self::path()).ok().and_then(|b| serde_json::from_slice(&b).ok()).unwrap_or_default()
    }

    pub fn save(&self) -> Result<()> {
        let path = Self::path();
        std::fs::create_dir_all(path.parent().expect("has a parent"))?;
        std::fs::write(path, serde_json::to_vec_pretty(self)?)?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn rel(v: &str, pre: bool) -> Release {
        Release {
            version: Version::parse(v).unwrap(),
            tag: format!("v{v}"),
            notes: String::new(),
            url: String::new(),
            prerelease: pre,
            commit: None,
            assets: vec![],
        }
    }

    fn built(v: &str, pre: bool, commit: &str) -> Release {
        Release { commit: Some(commit.repeat(64)), ..rel(v, pre) }
    }

    #[test]
    fn pick_newest_above_current() {
        let cur = Version::parse("1.0.0").unwrap();
        let all = vec![rel("0.9.0", false), rel("1.0.2", false), rel("1.0.1", false), rel("1.1.0-rc.1", true)];
        assert_eq!(pick(all.clone(), &cur, None, false).unwrap().tag, "v1.0.2");
        assert_eq!(pick(all, &cur, None, true).unwrap().tag, "v1.1.0-rc.1");
        assert_eq!(pick(vec![rel("1.0.0", false)], &cur, None, true), None);
    }

    #[test]
    fn prerelease_by_flag_or_version() {
        let cur = Version::parse("1.0.0-rc.1").unwrap();
        // rc.2 isn't offered unless you opt in; the final 1.0.0 is.
        assert_eq!(pick(vec![rel("1.0.0-rc.2", false)], &cur, None, false), None);
        assert_eq!(pick(vec![rel("1.0.0-rc.2", true)], &cur, None, true).unwrap().tag, "v1.0.0-rc.2");
        assert_eq!(pick(vec![rel("1.0.0", false), rel("1.0.0-rc.2", true)], &cur, None, false).unwrap().tag, "v1.0.0");
        assert_eq!(pick(vec![rel("1.0.1", true)], &Version::parse("1.0.0").unwrap(), None, false), None);
    }

    /// Candidates go rc.2, rc.3, final, and a promoted build is never offered
    /// the bytes it already is.
    #[test]
    fn promoted_build_is_not_offered_to_itself() {
        let v = Version::parse("0.1.0").unwrap();
        let (rc2, rc3) = (identity(v.clone(), Some("2")), identity(v.clone(), Some("3")));
        assert_eq!(rc3.to_string(), "0.1.0-rc.3");
        // The final 0.1.0 is candidate 3's files, republished.
        let releases = || vec![built("0.1.0-rc.3", true, "c"), built("0.1.0", false, "c")];
        // Candidate 3 already is 0.1.0.
        assert_eq!(pick(releases(), &rc3, Some(&"c".repeat(64)), true), None);
        assert_eq!(pick(releases(), &rc3, Some(&"C".repeat(64)), false), None);
        // Candidate 2 gets it, on either channel.
        assert_eq!(pick(releases(), &rc2, Some(&"b".repeat(64)), false).unwrap().tag, "v0.1.0");
        assert_eq!(pick(releases(), &rc2, Some(&"b".repeat(64)), true).unwrap().tag, "v0.1.0");
        assert_eq!(
            pick(vec![built("0.1.0-rc.3", true, "c")], &rc2, Some(&"b".repeat(64)), true).unwrap().tag,
            "v0.1.0-rc.3"
        );
        // The next version is offered to the promoted build.
        assert_eq!(pick(vec![built("0.1.1", false, "d")], &rc3, Some(&"c".repeat(64)), false).unwrap().tag, "v0.1.1");
        // A build from anywhere else has no build number or commit, as before.
        assert_eq!(identity(v.clone(), None), v);
        assert_eq!(pick(releases(), &v, None, true), None);
        // A version that already has a pre-release keeps it.
        assert_eq!(identity(Version::parse("0.1.0-alpha").unwrap(), Some("3")).to_string(), "0.1.0-alpha");
    }

    #[test]
    fn build_line_says_where_a_build_came_from() {
        let sha = "abc1234def5678abc1234def5678abc1234def56";
        assert_eq!(describe_build(Some("3"), Some(sha)), "Build 3, commit abc1234.");
        assert_eq!(describe_build(None, None), "Development build.");
    }

    #[test]
    fn parses_api_json() {
        let j = json!([
            {"tag_name": "v1.0.1", "draft": false, "prerelease": false, "body": "### Fixed\r\n\r\n- A bug",
             "target_commitish": "ABC1234DEF5678ABC1234DEF5678ABC1234DEF56",
             "html_url": "https://github.com/x/y/releases/tag/v1.0.1",
             "assets": [{"name": "SHA256SUMS.txt", "url": "https://api.github.com/a/1", "size": 10}]},
            {"tag_name": "v2.0.0", "draft": true},
            {"tag_name": "v0.9.0", "draft": false, "target_commitish": "main"},
            {"tag_name": "v0.8.0", "draft": false, "target_commitish": "766432b02fc00889de417745abfc80f9f461f61e626764e21631f6a08681a483"},
            {"tag_name": "nightly", "draft": false}
        ]);
        let r = parse_releases(&j);
        assert_eq!(r.len(), 3);
        assert_eq!(r[0].version, Version::parse("1.0.1").unwrap());
        assert_eq!(r[0].commit.as_deref(), Some("abc1234def5678abc1234def5678abc1234def56"));
        assert_eq!(r[1].commit, None, "a branch name is not a commit");
        assert_eq!(r[2].commit.as_deref().map(str::len), Some(64), "a SHA-256 commit");
        assert_eq!(r[0].notes, "### Fixed\n\n- A bug");
        assert_eq!(r[0].assets[0].api_url, "https://api.github.com/a/1");
    }

    #[test]
    fn asset_names_match_package_sh() {
        let v = Version::parse("1.0.0-rc.1").unwrap();
        assert_eq!(Platform::Windows.asset_name(&v), "dibber-1.0.0-rc.1-x86_64-pc-windows-msvc.exe");
        assert_eq!(Platform::MacArm.asset_name(&v), "dibber-1.0.0-rc.1-aarch64-apple-darwin.app.tar.gz");
        assert_eq!(Platform::Linux.asset_name(&v), "dibber-1.0.0-rc.1-x86_64-unknown-linux-gnu");
        assert_eq!(Platform::AppImage.asset_name(&v), "dibber-1.0.0-rc.1-x86_64-unknown-linux-gnu.AppImage");
    }

    #[test]
    fn sums_lookup_reads_sha256sum_output() {
        let h = "a".repeat(64);
        let sums = format!("{h}  dibber.exe\n{}  *other.zip\n", "B".repeat(64));
        assert_eq!(sums_lookup(&sums, "dibber.exe"), Some(h));
        assert_eq!(sums_lookup(&sums, "other.zip"), Some("b".repeat(64)));
        assert_eq!(sums_lookup(&sums, "dibber"), None);
        assert_eq!(sums_lookup("xyz  dibber.exe", "dibber.exe"), None);
    }

    #[test]
    fn signature_checks() {
        let kp = minisign::KeyPair::generate_unencrypted_keypair().unwrap();
        let key = kp.pk.to_base64();
        let sums = b"abc  dibber.exe\n";
        let sig = minisign::sign(Some(&kp.pk), &kp.sk, &sums[..], None, None).unwrap().into_string();
        verify_sums(sums, &sig, &key).unwrap();
        assert!(verify_sums(b"abd  dibber.exe\n", &sig, &key).is_err(), "tampered checksums");
        let other = minisign::KeyPair::generate_unencrypted_keypair().unwrap().pk.to_base64();
        assert!(verify_sums(sums, &sig, &other).is_err(), "someone else's key");
        assert!(verify_sums(sums, "garbage", &key).is_err());
    }

    /// A release built into dist/ is signed with the key the app trusts, and
    /// every file in it is listed.
    #[test]
    #[ignore = "needs a release built into dist/"]
    fn dist_is_signed() {
        let dist = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../dist");
        let sums = std::fs::read(dist.join(SUMS)).unwrap();
        let sig = std::fs::read_to_string(dist.join(SUMS_SIG)).unwrap();
        verify_sums(&sums, &sig, PUBLIC_KEY).expect("dist/SHA256SUMS.txt isn't signed by update::PUBLIC_KEY");
        let sums = String::from_utf8(sums).unwrap();
        for entry in std::fs::read_dir(&dist).unwrap() {
            let name = entry.unwrap().file_name().into_string().unwrap();
            if name != SUMS && name != SUMS_SIG {
                let want = sums_lookup(&sums, &name).unwrap_or_else(|| panic!("{SUMS} doesn't list {name}"));
                crate::features::verify(&std::fs::read(dist.join(&name)).unwrap(), &format!("sha256:{want}")).unwrap();
            }
        }
    }

    /// The real API (set GITHUB_TOKEN for a private repo).
    #[test]
    #[ignore = "live: GitHub API"]
    fn live_check() {
        let token = std::env::var("GITHUB_TOKEN").ok();
        let found = check(token.as_deref(), true).unwrap();
        eprintln!("newest above {}: {:?}", current(), found.map(|r| r.tag));
    }

    #[test]
    fn built_in_key_parses() {
        minisign_verify::PublicKey::from_base64(PUBLIC_KEY).unwrap();
    }

    #[test]
    fn preview_takes_bullets() {
        let notes = "## Added\n\n- One\n- Two that\n  wraps\n\n### Fixed\n\n- Three\n- Four\n";
        assert_eq!(preview(notes, 2), "- One\n- Two that wraps\n\n…and more in the release notes.");
        assert_eq!(preview(notes, 9), "- One\n- Two that wraps\n- Three\n- Four");
        assert_eq!(preview("# T\nJust text.", 3), "Just text.");
    }
}
