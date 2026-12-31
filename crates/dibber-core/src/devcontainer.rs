//! Toolchain containers: the repo's own `devcontainer.json` (an
//! open standard, containers.dev) says what the project's commands run in.
//!
//! This module is the pure part: find the file, read the subset Dibber needs,
//! and build the `docker` command lines. Nothing here starts a process.
//!
//! - **Found** where the spec looks, in its order of precedence:
//!   `.devcontainer/devcontainer.json`, `.devcontainer.json`, then
//!   `.devcontainer/<folder>/devcontainer.json` (the first, alphabetically).
//! - **Read** as JSON with comments (and, leniently, trailing commas).
//!   Supported: `image`, or `build` (`dockerfile`, `context`, `args`,
//!   `target`); `containerEnv`, `remoteEnv`; `containerUser`, `remoteUser`;
//!   `workspaceFolder`; the lifecycle commands `onCreateCommand`,
//!   `updateContentCommand`, `postCreateCommand` and `postStartCommand` (a
//!   string runs in `/bin/sh`, an array runs without a shell, an object runs
//!   its entries in parallel); `forwardPorts`. Paths are relative to the
//!   devcontainer.json. `dockerComposeFile` + `service` (+ `runServices`):
//!   the service is the toolchain container (see `compose_override`).
//!   `features` from ghcr.io are installed by `features.rs`. What it can't run
//!   (other feature registries, features with Compose) is refused with the
//!   reason, and commands run on the host (the caller says so in a health
//!   light).
//! - **One image per project**, tagged by a hash of the definition (the JSON
//!   and its Dockerfile), so it is rebuilt only when they change.
//! - **One container per ticket**: the worktree is mounted at the workspace
//!   folder (default `/work`), nothing else from your machine. The container
//!   sleeps (`overrideCommand`), and each command is a `docker exec`, which
//!   already starts it in its own session and process group, so stopping a
//!   command kills that whole group; stopping the ticket removes the container.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use serde_json::Value;

/// Where the worktree is mounted when `workspaceFolder` isn't set.
pub const DEFAULT_WORKSPACE: &str = "/work";
/// Inside the container: where each command's process-group id is written.
const PID_DIR: &str = "/tmp/dibber";

/// A lifecycle command, in the spec's three forms.
#[derive(Clone, Debug, PartialEq)]
pub enum Lifecycle {
    /// Run by `/bin/sh -c`.
    Shell(String),
    /// Run as is, without a shell.
    Exec(Vec<String>),
    /// Named commands that run in parallel; all must succeed.
    Parallel(BTreeMap<String, Lifecycle>),
}

/// How the image is made.
#[derive(Clone, Debug, PartialEq)]
pub enum Image {
    Pull(String),
    Build {
        /// Absolute path of the Dockerfile.
        dockerfile: PathBuf,
        /// Absolute path of the build context.
        context: PathBuf,
        args: BTreeMap<String, String>,
        target: Option<String>,
    },
    /// Docker Compose: `service` of these files is the toolchain container.
    Compose(Compose),
}

/// `dockerComposeFile` + `service` (+ `runServices`).
#[derive(Clone, Debug, PartialEq)]
pub struct Compose {
    /// Absolute paths, in order.
    pub files: Vec<PathBuf>,
    pub service: String,
    /// Services to start; empty means all of them.
    pub run_services: Vec<String>,
}

/// The subset of devcontainer.json Dibber uses.
#[derive(Clone, Debug, PartialEq)]
pub struct DevContainer {
    /// The file it came from.
    pub path: PathBuf,
    pub image: Image,
    pub container_env: BTreeMap<String, String>,
    pub remote_env: BTreeMap<String, String>,
    pub container_user: Option<String>,
    pub remote_user: Option<String>,
    pub workspace: String,
    /// In order: onCreate, updateContent, postCreate (run once, after creation).
    pub on_create: Vec<(&'static str, Lifecycle)>,
    /// Run every time the container starts.
    pub post_start: Option<Lifecycle>,
    pub forward_ports: Vec<u16>,
    /// `features` as written (id, options), installed on top of the image.
    pub features: Vec<(String, Value)>,
}

/// The devcontainer.json the spec would pick, if any.
pub fn find(repo: &Path) -> Option<PathBuf> {
    let first = repo.join(".devcontainer").join("devcontainer.json");
    if first.is_file() {
        return Some(first);
    }
    let second = repo.join(".devcontainer.json");
    if second.is_file() {
        return Some(second);
    }
    let mut nested: Vec<PathBuf> = std::fs::read_dir(repo.join(".devcontainer"))
        .ok()?
        .filter_map(|e| e.ok())
        .map(|e| e.path().join("devcontainer.json"))
        .filter(|p| p.is_file())
        .collect();
    nested.sort();
    nested.into_iter().next()
}

/// JSON with comments (and trailing commas) to plain JSON. Strings are left
/// alone, so `"http://x"` and `"a,}"` survive.
pub fn strip_jsonc(text: &str) -> String {
    let chars: Vec<char> = text.chars().collect();
    let mut out = String::with_capacity(text.len());
    let mut i = 0;
    while i < chars.len() {
        let c = chars[i];
        match c {
            '"' => {
                out.push(c);
                i += 1;
                while i < chars.len() {
                    out.push(chars[i]);
                    if chars[i] == '\\' && i + 1 < chars.len() {
                        out.push(chars[i + 1]);
                        i += 2;
                        continue;
                    }
                    i += 1;
                    if chars[i - 1] == '"' {
                        break;
                    }
                }
            }
            '/' if chars.get(i + 1) == Some(&'/') => {
                while i < chars.len() && chars[i] != '\n' {
                    i += 1;
                }
            }
            '/' if chars.get(i + 1) == Some(&'*') => {
                i += 2;
                while i < chars.len() && !(chars[i] == '*' && chars.get(i + 1) == Some(&'/')) {
                    i += 1;
                }
                i += 2;
            }
            ',' => {
                // A trailing comma: only whitespace or comments before `}` or `]`.
                if !matches!(next_token(&chars, i + 1), Some('}' | ']')) {
                    out.push(c);
                }
                i += 1;
            }
            _ => {
                out.push(c);
                i += 1;
            }
        }
    }
    out
}

/// The first character from `i` that isn't whitespace or inside a comment.
fn next_token(chars: &[char], mut i: usize) -> Option<char> {
    while i < chars.len() {
        match chars[i] {
            c if c.is_whitespace() => i += 1,
            '/' if chars.get(i + 1) == Some(&'/') => {
                while i < chars.len() && chars[i] != '\n' {
                    i += 1;
                }
            }
            '/' if chars.get(i + 1) == Some(&'*') => {
                i += 2;
                while i < chars.len() && !(chars[i] == '*' && chars.get(i + 1) == Some(&'/')) {
                    i += 1;
                }
                i += 2;
            }
            c => return Some(c),
        }
    }
    None
}

/// `${localEnv:NAME}`, `${localEnv:NAME:default}`, `${localWorkspaceFolder}`,
/// `${containerWorkspaceFolder}` and their `Basename` forms. Others stay as they are.
fn substitute(s: &str, local: &Path, workspace: &str, env: &dyn Fn(&str) -> Option<String>) -> String {
    let base = |p: &str| p.trim_end_matches(['/', '\\']).rsplit(['/', '\\']).next().unwrap_or("").to_string();
    let local = local.to_string_lossy().to_string();
    let mut out = String::new();
    let mut rest = s;
    while let Some(start) = rest.find("${") {
        out.push_str(&rest[..start]);
        let Some(end) = rest[start..].find('}') else {
            out.push_str(&rest[start..]);
            return out;
        };
        let var = &rest[start + 2..start + end];
        let value = match var {
            "localWorkspaceFolder" => Some(local.clone()),
            "localWorkspaceFolderBasename" => Some(base(&local)),
            "containerWorkspaceFolder" => Some(workspace.to_string()),
            "containerWorkspaceFolderBasename" => Some(base(workspace)),
            v if v.starts_with("localEnv:") || v.starts_with("env:") => {
                let mut parts = v.splitn(3, ':').skip(1);
                let name = parts.next().unwrap_or("");
                Some(env(name).unwrap_or_else(|| parts.next().unwrap_or("").to_string()))
            }
            _ => None,
        };
        match value {
            Some(v) => out.push_str(&v),
            None => out.push_str(&rest[start..start + end + 1]),
        }
        rest = &rest[start + end + 1..];
    }
    out.push_str(rest);
    out
}

fn lifecycle(v: &Value, key: &str) -> Result<Lifecycle> {
    Ok(match v {
        Value::String(s) => Lifecycle::Shell(s.clone()),
        Value::Array(a) => Lifecycle::Exec(
            a.iter()
                .map(|x| x.as_str().map(str::to_string).with_context(|| format!("`{key}`: each part must be text")))
                .collect::<Result<_>>()?,
        ),
        Value::Object(o) => {
            let mut all = BTreeMap::new();
            for (name, c) in o {
                if c.is_object() {
                    bail!("`{key}.{name}`: a parallel entry is text or a list of text");
                }
                all.insert(name.clone(), lifecycle(c, key)?);
            }
            Lifecycle::Parallel(all)
        }
        _ => bail!("`{key}` must be text, a list of text, or an object"),
    })
}

fn string_map(v: Option<&Value>, key: &str) -> Result<BTreeMap<String, String>> {
    let Some(v) = v else { return Ok(BTreeMap::new()) };
    let o = v.as_object().with_context(|| format!("`{key}` must be an object of text values"))?;
    o.iter()
        .map(|(k, v)| match v {
            Value::String(s) => Ok((k.clone(), s.clone())),
            Value::Number(n) => Ok((k.clone(), n.to_string())),
            Value::Bool(b) => Ok((k.clone(), b.to_string())),
            _ => bail!("`{key}.{k}` must be text"),
        })
        .collect()
}

/// Read a devcontainer.json for the repo at `repo`. `env` reads your
/// environment (for `${localEnv:...}`). Errors say what isn't supported.
pub fn parse(path: &Path, repo: &Path, env: &dyn Fn(&str) -> Option<String>) -> Result<DevContainer> {
    let text = std::fs::read_to_string(path).with_context(|| format!("reading {}", path.display()))?;
    let json: Value = serde_json::from_str(&strip_jsonc(&text))
        .with_context(|| format!("{} isn't valid JSON (comments are fine)", path.display()))?;
    let o = json.as_object().context("devcontainer.json must be an object")?;
    let mut features = vec![];
    if let Some(f) = o.get("features").and_then(Value::as_object) {
        for (id, options) in f {
            crate::features::FeatureRef::parse(id)?;
            features.push((id.clone(), options.clone()));
        }
    }
    let workspace = o.get("workspaceFolder").and_then(Value::as_str).unwrap_or(DEFAULT_WORKSPACE).to_string();
    let sub = |s: &str| substitute(s, repo, &workspace, env);
    let dir = path.parent().unwrap_or(repo);
    let text_of = |key: &str| -> Result<Option<String>> {
        match o.get(key) {
            None | Some(Value::Null) => Ok(None),
            Some(Value::String(s)) => Ok(Some(sub(s))),
            Some(_) => bail!("`{key}` must be text"),
        }
    };
    let image = match (text_of("image")?, o.get("build")) {
        _ if o.contains_key("dockerComposeFile") => {
            if !features.is_empty() {
                bail!(
                    "`features` together with Docker Compose aren't supported yet: install those tools in the \
                     service's image"
                );
            }
            let files: Vec<PathBuf> = match o.get("dockerComposeFile") {
                Some(Value::String(f)) => vec![dir.join(sub(f))],
                Some(Value::Array(a)) => a
                    .iter()
                    .map(|f| f.as_str().map(|f| dir.join(sub(f))).context("`dockerComposeFile` entries must be text"))
                    .collect::<Result<_>>()?,
                _ => bail!("`dockerComposeFile` must be text or a list of text"),
            };
            let service = text_of("service")?.context("`service` is required with `dockerComposeFile`")?;
            let run_services = match o.get("runServices") {
                None | Some(Value::Null) => vec![],
                Some(Value::Array(a)) => a
                    .iter()
                    .map(|s| s.as_str().map(str::to_string).context("`runServices` must be a list of text"))
                    .collect::<Result<_>>()?,
                Some(_) => bail!("`runServices` must be a list of text"),
            };
            Image::Compose(Compose { files, service, run_services })
        }
        (_, Some(b)) => {
            let b = b.as_object().context("`build` must be an object")?;
            let dockerfile =
                b.get("dockerfile").and_then(Value::as_str).context("`build.dockerfile` is required with `build`")?;
            let context = b.get("context").and_then(Value::as_str).unwrap_or(".");
            Image::Build {
                dockerfile: dir.join(sub(dockerfile)),
                context: dir.join(sub(context)),
                args: string_map(b.get("args"), "build.args")?.into_iter().map(|(k, v)| (k, sub(&v))).collect(),
                target: b.get("target").and_then(Value::as_str).map(sub),
            }
        }
        (Some(image), None) => Image::Pull(image),
        (None, None) => bail!("devcontainer.json needs `image` or `build.dockerfile`"),
    };
    let envs = |key: &str| -> Result<BTreeMap<String, String>> {
        Ok(string_map(o.get(key), key)?.into_iter().map(|(k, v)| (k, sub(&v))).collect())
    };
    let mut on_create = vec![];
    for key in ["onCreateCommand", "updateContentCommand", "postCreateCommand"] {
        if let Some(v) = o.get(key).filter(|v| !v.is_null()) {
            on_create.push((key, lifecycle(v, key)?));
        }
    }
    let post_start = match o.get("postStartCommand").filter(|v| !v.is_null()) {
        Some(v) => Some(lifecycle(v, "postStartCommand")?),
        None => None,
    };
    let forward_ports = match o.get("forwardPorts") {
        None => vec![],
        Some(Value::Array(a)) => a
            .iter()
            .filter_map(|p| match p {
                Value::Number(n) => n.as_u64().and_then(|n| u16::try_from(n).ok()),
                // "host:port" forwards a port of another container (Compose): not ours.
                _ => None,
            })
            .collect(),
        Some(_) => bail!("`forwardPorts` must be a list"),
    };
    Ok(DevContainer {
        path: path.to_path_buf(),
        image,
        container_env: envs("containerEnv")?,
        remote_env: envs("remoteEnv")?,
        container_user: text_of("containerUser")?,
        remote_user: text_of("remoteUser")?,
        workspace,
        on_create,
        post_start,
        forward_ports,
        features,
    })
}

/// FNV-1a, 64 bit: stable across Rust versions (std's hasher isn't).
fn fnv(bytes: &[u8], seed: u64) -> u64 {
    let mut h = seed;
    for b in bytes {
        h ^= u64::from(*b);
        h = h.wrapping_mul(0x0100_0000_01b3);
    }
    h
}

/// `dibber-dev/<project>`: the repository every image built for a project shares.
pub fn image_repo(project: &str) -> String {
    format!("dibber-dev/{}", clean(project))
}

/// The project's image tag: rebuilt only when the definition changes.
/// `definition` is the devcontainer.json text, then the Dockerfile's (if any).
pub fn image_tag(project: &str, definition: &[&str]) -> String {
    let mut h = 0xcbf2_9ce4_8422_2325;
    for part in definition {
        h = fnv(part.as_bytes(), h);
        h = fnv(&[0], h);
    }
    format!("{}:{h:016x}", image_repo(project))
}

/// Lowercase letters, digits, `.`, `_` and `-`: what Docker names allow.
fn clean(s: &str) -> String {
    s.chars()
        .map(
            |c| {
                if c.is_ascii_alphanumeric() || c == '_' || c == '.' || c == '-' { c.to_ascii_lowercase() } else { '-' }
            },
        )
        .collect()
}

/// `dibber-<project>-<owner>-dev`: the toolchain container of a ticket (or `_trunk`, `_walkthrough`...).
pub fn container_name(project: &str, owner: &str) -> String {
    format!("dibber-{}-{}-dev", clean(project), clean(owner))
}

/// `docker build` arguments for an `Image::Build`.
pub fn build_args(dc: &DevContainer, tag: &str) -> Option<Vec<String>> {
    let Image::Build { dockerfile, context, args, target } = &dc.image else { return None };
    let mut a = vec!["build".to_string(), "-t".into(), tag.to_string(), "-f".into(), dockerfile.display().to_string()];
    for (k, v) in args {
        a.push("--build-arg".into());
        a.push(format!("{k}={v}"));
    }
    if let Some(t) = target {
        a.push("--target".into());
        a.push(t.clone());
    }
    a.push(context.display().to_string());
    Some(a)
}

/// What a ticket's toolchain container is made from.
pub struct Create<'a> {
    pub image: &'a str,
    /// The project's slug (`dibber.project` label).
    pub project: &'a str,
    /// The ticket (or `_trunk`, `_walkthrough`...): `dibber.ticket` label.
    pub owner: &'a str,
    pub worktree: &'a Path,
    /// The network the ticket's services are on.
    pub network: Option<&'a str>,
    /// Host ports published 1:1 (on 127.0.0.1), for app servers.
    pub ports: &'a [u16],
    /// Publish `ports` on this container (false when the egress sidecar does).
    pub publish: bool,
    /// The named volume holding the working copy (see `volume.rs`), instead of
    /// a bind mount of `worktree`.
    pub volume: Option<&'a str>,
}

/// `dibber-<project>-<owner>-work`: the volume holding a ticket's working copy.
pub fn volume_name(project: &str, owner: &str) -> String {
    format!("{}-work", container_name(project, owner).trim_end_matches("-dev"))
}

/// `docker volume create`, labelled for the sweep like the container.
pub fn volume_create_args(project: &str, owner: &str) -> Vec<String> {
    let mut a: Vec<String> = vec!["volume".into(), "create".into()];
    for l in [format!("dibber.project={project}"), format!("dibber.ticket={owner}")] {
        a.push("--label".into());
        a.push(l);
    }
    a.push(volume_name(project, owner));
    a
}

/// What a container records as `dibber.image`: the image, and how it mounts
/// the files, so a changed `[toolchain] mount` recreates it.
pub fn image_key(image: &str, volume: bool) -> String {
    if volume { format!("{image}+volume") } else { image.to_string() }
}

/// The label a container records its published ports in (`4001,4002`).
pub const PORTS_LABEL: &str = "dibber.ports";

/// `docker run` arguments for a ticket's container: the worktree mounted at
/// the workspace folder and nothing else, labelled for the sweep, sleeping
/// until removed. Environment per command comes with `exec_args`.
pub fn run_args(dc: &DevContainer, c: &Create) -> Vec<String> {
    let mut a: Vec<String> =
        vec!["run".into(), "-d".into(), "--init".into(), "--name".into(), container_name(c.project, c.owner)];
    let ports = c.ports.iter().map(u16::to_string).collect::<Vec<_>>().join(",");
    for (k, v) in [
        ("dibber.project", c.project),
        ("dibber.ticket", c.owner),
        ("dibber.role", "toolchain"),
        (PORTS_LABEL, ports.as_str()),
        ("dibber.image", image_key(c.image, c.volume.is_some()).as_str()),
    ] {
        a.push("--label".into());
        a.push(format!("{k}={v}"));
    }
    a.push("--mount".into());
    a.push(match c.volume {
        Some(v) => format!("type=volume,source={v},target={}", dc.workspace),
        None => format!("type=bind,source={},target={}", c.worktree.display(), dc.workspace),
    });
    a.push("-w".into());
    a.push(dc.workspace.clone());
    if let Some(net) = c.network {
        a.push("--network".into());
        a.push(net.to_string());
    }
    for p in c.ports.iter().filter(|_| c.publish) {
        a.push("-p".into());
        a.push(format!("127.0.0.1:{p}:{p}"));
    }
    if let Some(u) = &dc.container_user {
        a.push("--user".into());
        a.push(u.clone());
    }
    for (k, v) in &dc.container_env {
        a.push("-e".into());
        a.push(format!("{k}={v}"));
    }
    let image = c.image;
    a.push("--entrypoint".into());
    a.push("/bin/sh".into());
    a.push(image.to_string());
    // overrideCommand: keep the container up whatever its default command does.
    a.extend(["-c".to_string(), "while sleep 1000; do :; done".to_string()]);
    a
}

/// The Compose project of a ticket's toolchain: `dibber-<project>-<owner>`.
pub fn compose_project(project: &str, owner: &str) -> String {
    container_name(project, owner).trim_end_matches("-dev").to_string()
}

/// The override file for a Compose toolchain (JSON, which Compose reads as
/// YAML): the named service gets the container name `exec` uses, the worktree
/// mounted at the workspace folder, the sweep labels and the ticket's network
/// (beside its own default one, so it still reaches its siblings).
pub fn compose_override(dc: &DevContainer, compose: &Compose, c: &Create) -> String {
    let ports = c.ports.iter().map(u16::to_string).collect::<Vec<_>>().join(",");
    let mut service = serde_json::json!({
        "container_name": container_name(c.project, c.owner),
        "labels": {
            "dibber.project": c.project,
            "dibber.ticket": c.owner,
            "dibber.role": "toolchain",
            PORTS_LABEL: ports,
            "dibber.image": image_key(c.image, c.volume.is_some()),
        },
        "volumes": [match c.volume {
            Some(v) => serde_json::json!({"type": "volume", "source": v, "target": dc.workspace}),
            None => serde_json::json!({"type": "bind", "source": c.worktree.display().to_string(), "target": dc.workspace}),
        }],
        "working_dir": dc.workspace,
    });
    if c.network.is_some() {
        service["networks"] = serde_json::json!(["default", "dibber-ticket"]);
    }
    if c.publish && !c.ports.is_empty() {
        service["ports"] = c.ports.iter().map(|p| format!("127.0.0.1:{p}:{p}")).collect::<Vec<_>>().into();
    }
    if let Some(u) = &dc.container_user {
        service["user"] = u.clone().into();
    }
    if !dc.container_env.is_empty() {
        service["environment"] = serde_json::to_value(&dc.container_env).unwrap_or_default();
    }
    let mut doc = serde_json::json!({"services": {compose.service.clone(): service}});
    if let Some(v) = c.volume {
        doc["volumes"] = serde_json::json!({v: {"external": true}});
    }
    if let Some(net) = c.network {
        doc["networks"] = serde_json::json!({"dibber-ticket": {"external": true, "name": net}});
    }
    serde_json::to_string_pretty(&doc).unwrap_or_default()
}

/// `docker compose ... up -d` arguments: the project's files, then the
/// override, starting `runServices` (and always the toolchain service).
pub fn compose_up_args(compose: &Compose, project: &str, override_file: &Path) -> Vec<String> {
    let mut a: Vec<String> = vec!["compose".into(), "-p".into(), project.into()];
    for f in compose.files.iter().map(|f| f.as_path()).chain([override_file]) {
        a.push("-f".into());
        a.push(f.display().to_string());
    }
    a.extend(["up".into(), "-d".into(), "--build".into()]);
    if !compose.run_services.is_empty() {
        a.extend(compose.run_services.iter().cloned());
        if !compose.run_services.contains(&compose.service) {
            a.push(compose.service.clone());
        }
    }
    a
}

/// `docker compose down -v`: the project's containers, networks and volumes.
/// Needs no files: Compose finds the project by its name.
pub fn compose_down_args(project: &str) -> Vec<String> {
    ["compose", "-p", project, "down", "-v", "--remove-orphans"].map(String::from).to_vec()
}

/// `docker exec` arguments that run `command` (a shell line) in the
/// container. `docker exec` makes it a session and group leader, whose pid
/// goes to a pid file, so `kill_args(id)` can stop everything it started.
/// No `setsid`: in a group leader it forks, `docker exec` returns 0 after
/// about 2 s and the command is cut off.
/// `env` is set for the command on top of `remoteEnv` (services, `PORT`).
pub fn exec_args(dc: &DevContainer, container: &str, id: &str, command: &str, env: &[(String, String)]) -> Vec<String> {
    let mut a: Vec<String> = vec!["exec".into(), "-w".into(), dc.workspace.clone()];
    if let Some(u) = dc.remote_user.as_ref().or(dc.container_user.as_ref()) {
        a.push("--user".into());
        a.push(u.clone());
    }
    for (k, v) in dc.remote_env.iter().chain(env.iter().map(|(k, v)| (k, v))) {
        a.push("-e".into());
        a.push(format!("{k}={v}"));
    }
    a.push(container.to_string());
    a.extend(["/bin/sh".to_string(), "-c".into()]);
    // The group leader writes its pid (= the group id), then becomes the command.
    a.push(format!("mkdir -p {PID_DIR} && echo $$ > {PID_DIR}/{}.pid && exec /bin/sh -c \"$1\"", clean(id)));
    a.push("dibber".into()); // $0
    a.push(command.to_string()); // $1
    a
}

/// `docker exec` arguments that stop the process group a command started.
/// `kill -9 -<pgid>` (no `--`: busybox refuses it) works in busybox and dash;
/// checked against alpine and debian images.
pub fn kill_args(container: &str, id: &str) -> Vec<String> {
    let pid = format!("{PID_DIR}/{}.pid", clean(id));
    vec![
        "exec".into(),
        container.to_string(),
        "/bin/sh".into(),
        "-c".into(),
        format!("[ -f {pid} ] && kill -9 -$(cat {pid}); rm -f {pid}"),
    ]
}

/// A lifecycle command as shell lines to `exec_args`: an array is quoted for
/// `sh`; parallel entries run in the background and are all waited for.
pub fn lifecycle_line(cmd: &Lifecycle) -> String {
    fn quote(arg: &str) -> String {
        format!("'{}'", arg.replace('\'', r"'\''"))
    }
    match cmd {
        Lifecycle::Shell(s) => s.clone(),
        Lifecycle::Exec(parts) => parts.iter().map(|p| quote(p)).collect::<Vec<_>>().join(" "),
        Lifecycle::Parallel(all) => {
            let jobs: Vec<String> =
                all.values().map(|c| format!("( {} ) & pids=\"$pids $!\"", lifecycle_line(c))).collect();
            format!("pids=''; {}; ok=0; for p in $pids; do wait $p || ok=1; done; exit $ok", jobs.join("; "))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn dir(tag: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("dibber-devc-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(d.join(".devcontainer")).unwrap();
        d
    }

    fn no_env(_: &str) -> Option<String> {
        None
    }

    #[test]
    fn comments_and_trailing_commas_go_but_strings_stay() {
        let text =
            "{\n  // a comment\n  \"image\": \"http://x/y\", /* block */\n  \"a\": [1, 2,],\n  \"s\": \"a,}//b\",\n}";
        let v: Value = serde_json::from_str(&strip_jsonc(text)).unwrap();
        assert_eq!(v["image"], "http://x/y");
        assert_eq!(v["a"], serde_json::json!([1, 2]));
        assert_eq!(v["s"], "a,}//b");
        let escaped: Value = serde_json::from_str(&strip_jsonc(r#"{"q": "say \"hi\" // not a comment"}"#)).unwrap();
        assert_eq!(escaped["q"], "say \"hi\" // not a comment");
        // Linear: a real-sized file with many commas is instant.
        let big =
            format!("{{\"a\": [{}], /* c */ }}", (0..20_000).map(|n| n.to_string()).collect::<Vec<_>>().join(", "));
        assert_eq!(serde_json::from_str::<Value>(&strip_jsonc(&big)).unwrap()["a"].as_array().unwrap().len(), 20_000);
        let trailing: Value = serde_json::from_str(&strip_jsonc("[1, // last\n ]")).unwrap();
        assert_eq!(trailing, serde_json::json!([1]));
    }

    #[test]
    fn the_spec_order_picks_the_file() {
        let d = dir("find");
        assert_eq!(find(&d), None);
        std::fs::create_dir_all(d.join(".devcontainer/python")).unwrap();
        std::fs::write(d.join(".devcontainer/python/devcontainer.json"), "{}").unwrap();
        assert_eq!(find(&d), Some(d.join(".devcontainer/python/devcontainer.json")));
        std::fs::write(d.join(".devcontainer.json"), "{}").unwrap();
        assert_eq!(find(&d), Some(d.join(".devcontainer.json")));
        std::fs::write(d.join(".devcontainer/devcontainer.json"), "{}").unwrap();
        assert_eq!(find(&d), Some(d.join(".devcontainer/devcontainer.json")));
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn a_dockerfile_definition_is_read_with_paths_from_its_folder() {
        let d = dir("parse");
        let path = d.join(".devcontainer/devcontainer.json");
        std::fs::write(
            &path,
            r#"{
              // the toolchain
              "build": {"dockerfile": "Dockerfile", "context": "..", "args": {"NODE": "${localEnv:NODE_V:22}"}},
              "containerEnv": {"CI": "true", "ROOT": "${containerWorkspaceFolder}"},
              "remoteUser": "node",
              "onCreateCommand": ["npm", "ci"],
              "postCreateCommand": {"a": "make a", "b": ["echo", "it's"]},
              "postStartCommand": "npm run warm",
              "forwardPorts": [3000, "db:5432"],
            }"#,
        )
        .unwrap();
        let dc = parse(&path, &d, &no_env).unwrap();
        let Image::Build { dockerfile, context, args, target } = &dc.image else { panic!("{:?}", dc.image) };
        assert_eq!(dockerfile, &d.join(".devcontainer").join("Dockerfile"));
        assert_eq!(context, &d.join(".devcontainer").join(".."));
        assert_eq!(args["NODE"], "22", "the default when the variable isn't set");
        assert_eq!(target, &None);
        assert_eq!(dc.container_env["ROOT"], "/work");
        assert_eq!(dc.remote_user.as_deref(), Some("node"));
        assert_eq!(dc.on_create.iter().map(|(k, _)| *k).collect::<Vec<_>>(), ["onCreateCommand", "postCreateCommand"]);
        assert_eq!(lifecycle_line(&dc.on_create[0].1), "'npm' 'ci'");
        let par = lifecycle_line(&dc.on_create[1].1);
        assert!(par.contains("( make a ) &") && par.contains("( 'echo' 'it'\\''s' ) &"), "{par}");
        assert_eq!(dc.post_start, Some(Lifecycle::Shell("npm run warm".into())));
        assert_eq!(dc.forward_ports, [3000]);
        let env = |n: &str| (n == "NODE_V").then(|| "20".to_string());
        assert!(matches!(&parse(&path, &d, &env).unwrap().image, Image::Build { args, .. } if args["NODE"] == "20"));
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn what_dibber_cant_run_yet_is_refused_with_the_reason() {
        let d = dir("refuse");
        let path = d.join(".devcontainer/devcontainer.json");
        let err = |json: &str| {
            std::fs::write(&path, json).unwrap();
            format!("{:#}", parse(&path, &d, &no_env).unwrap_err())
        };
        assert!(err(r#"{"dockerComposeFile": "c.yml"}"#).contains("`service` is required"));
        assert!(
            err(r#"{"dockerComposeFile": "c.yml", "service": "a", "features": {"ghcr.io/x/y/z:1": {}}}"#)
                .contains("Compose")
        );
        assert!(err(r#"{"image": "x:1", "features": {"mcr.microsoft.com/x/y:1": {}}}"#).contains("ghcr.io"));
        assert!(err(r#"{"image": "x:1", "features": {"./local": {}}}"#).contains("ghcr.io"));
        assert!(err(r#"{"name": "nothing"}"#).contains("`image` or `build.dockerfile`"));
        assert!(err(r#"{"image": "x:1", "postCreateCommand": 5}"#).contains("postCreateCommand"));
        assert!(err("{ not json").contains("isn't valid JSON"));
        std::fs::write(&path, r#"{"image": "x:1", "features": {}}"#).unwrap();
        assert!(parse(&path, &d, &no_env).is_ok(), "an empty features object is fine");
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn a_compose_definition_names_the_service_and_overrides_only_what_dibber_needs() {
        let d = dir("compose");
        let path = d.join(".devcontainer/devcontainer.json");
        std::fs::write(
            &path,
            r#"{"dockerComposeFile": ["../compose.yml", "extra.yml"], "service": "app", "runServices": ["db"],
                "workspaceFolder": "/workspaces/app", "features": {}, "containerEnv": {"A": "1"}}"#,
        )
        .unwrap();
        let dc = parse(&path, &d, &no_env).unwrap();
        let Image::Compose(compose) = &dc.image else { panic!("{:?}", dc.image) };
        assert_eq!(compose.service, "app");
        assert_eq!(compose.files, [d.join(".devcontainer").join("../compose.yml"), d.join(".devcontainer/extra.yml")]);
        assert_eq!(dc.workspace, "/workspaces/app");
        assert_eq!(build_args(&dc, "t"), None);

        let wt = PathBuf::from("/wt/T-001");
        let create = Create {
            image: "h1",
            project: "My App",
            owner: "T-001",
            worktree: &wt,
            network: Some("dibber-my-app-t-001-net"),
            ports: &[4001],
            publish: true,
            volume: None,
        };
        let over: Value = serde_json::from_str(&compose_override(&dc, compose, &create)).unwrap();
        let app = &over["services"]["app"];
        assert_eq!(over["services"].as_object().unwrap().len(), 1, "only the named service is touched");
        assert_eq!(app["container_name"], "dibber-my-app-t-001-dev");
        assert_eq!(app["labels"]["dibber.ticket"], "T-001");
        assert_eq!(app["labels"]["dibber.image"], "h1");
        assert_eq!(app["volumes"].as_array().unwrap().len(), 1);
        assert_eq!(app["volumes"][0]["source"], "/wt/T-001");
        assert_eq!(app["volumes"][0]["target"], "/workspaces/app");
        assert_eq!(app["networks"], serde_json::json!(["default", "dibber-ticket"]));
        assert_eq!(app["ports"], serde_json::json!(["127.0.0.1:4001:4001"]));
        assert_eq!(app["environment"]["A"], "1");
        assert_eq!(
            over["networks"]["dibber-ticket"],
            serde_json::json!({"external": true, "name": "dibber-my-app-t-001-net"})
        );

        let project = compose_project("My App", "T-001");
        assert_eq!(project, "dibber-my-app-t-001");
        let up = compose_up_args(compose, &project, Path::new("/tmp/o.yml")).join(" ");
        assert!(up.starts_with("compose -p dibber-my-app-t-001 -f "), "{up}");
        assert!(up.contains("extra.yml -f /tmp/o.yml up -d --build db app"), "{up}");
        let all = Compose { files: vec![PathBuf::from("c.yml")], service: "app".into(), run_services: vec![] };
        assert!(compose_up_args(&all, "p", Path::new("o.yml")).join(" ").ends_with("up -d --build"));
        assert_eq!(compose_down_args("p").join(" "), "compose -p p down -v --remove-orphans");
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn features_are_collected_and_validated() {
        let d = dir("features");
        let path = d.join(".devcontainer/devcontainer.json");
        std::fs::write(
            &path,
            r#"{"image": "x:1", "features": {"ghcr.io/devcontainers/features/node:1": {"version": "20"}}}"#,
        )
        .unwrap();
        let dc = parse(&path, &d, &no_env).unwrap();
        assert_eq!(dc.features.len(), 1);
        assert_eq!(dc.features[0].1["version"], "20");
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn command_lines_mount_only_the_worktree_and_stop_whole_process_groups() {
        let d = dir("args");
        let path = d.join(".devcontainer/devcontainer.json");
        std::fs::write(&path, r#"{"image": "node:22", "workspaceFolder": "/src", "containerEnv": {"A": "1"}}"#)
            .unwrap();
        let dc = parse(&path, &d, &no_env).unwrap();
        assert_eq!(build_args(&dc, "t"), None, "a pulled image isn't built");
        let wt = PathBuf::from("/wt/T-001");
        let create = Create {
            image: "node:22",
            project: "My App",
            owner: "T-001",
            worktree: &wt,
            network: Some("dibber-net"),
            publish: true,
            ports: &[4001, 4002],
            volume: None,
        };
        let run = run_args(&dc, &create).join(" ");
        assert!(run.starts_with("run -d --init --name dibber-my-app-t-001-dev"), "{run}");
        assert!(run.contains("--label dibber.ports=4001,4002 --label dibber.image=node:22"), "{run}");
        assert!(run.contains("--mount type=bind,source=/wt/T-001,target=/src -w /src"), "{run}");
        assert_eq!(run.matches("--mount").count(), 1, "nothing else from your machine: {run}");
        assert!(run.contains("--network dibber-net -p 127.0.0.1:4001:4001 -p 127.0.0.1:4002:4002"), "{run}");
        assert!(run.contains("-e A=1"), "{run}");
        assert!(run.ends_with("--entrypoint /bin/sh node:22 -c while sleep 1000; do :; done"), "{run}");

        let vol = volume_name("My App", "T-001");
        let on_volume = run_args(&dc, &Create { volume: Some(&vol), ..create }).join(" ");
        assert!(on_volume.contains("--mount type=volume,source=dibber-my-app-t-001-work,target=/src"), "{on_volume}");
        assert!(on_volume.contains("--label dibber.image=node:22+volume"), "{on_volume}");
        assert!(!on_volume.contains("type=bind"), "{on_volume}");
        assert_eq!(
            volume_create_args("My App", "T-001").join(" "),
            "volume create --label dibber.project=My App --label dibber.ticket=T-001 dibber-my-app-t-001-work"
        );

        let exec = exec_args(&dc, "c1", "T-001/run 3", "npm test", &[("PORT".into(), "4001".into())]);
        assert_eq!(&exec[..6], ["exec", "-w", "/src", "-e", "PORT=4001", "c1"]);
        assert_eq!(&exec[6..8], ["/bin/sh", "-c"]);
        assert!(exec[8].contains("echo $$ > /tmp/dibber/t-001-run-3.pid"), "{}", exec[8]);
        assert_eq!(&exec[9..], ["dibber", "npm test"], "the command is an argument, never spliced into the script");
        let kill = kill_args("c1", "T-001/run 3").join(" ");
        assert!(kill.contains("kill -9 -$(cat /tmp/dibber/t-001-run-3.pid)"), "{kill}");

        let tag = image_tag("My App", &["{}", "FROM x"]);
        assert!(tag.starts_with("dibber-dev/my-app:"));
        assert_eq!(tag, image_tag("My App", &["{}", "FROM x"]), "stable");
        assert_ne!(tag, image_tag("My App", &["{}", "FROM y"]), "a Dockerfile change rebuilds");
        assert_ne!(image_tag("p", &["ab", "c"]), image_tag("p", &["a", "bc"]), "parts are kept apart");
        let _ = std::fs::remove_dir_all(&d);
    }
}
