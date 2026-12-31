//! A ticket's toolchain container: where its commands run when the
//! repo has a `devcontainer.json` and Docker is there.
//!
//! `up` makes it ready, on the worker thread that is about to run:
//! 1. the image: pulled, or built and tagged by a hash of its definition, so
//!    it is rebuilt only when `devcontainer.json` or its Dockerfile changes;
//! 2. a network of the ticket's own, which its service containers join, so
//!    `DATABASE_URL=...127.0.0.1:<host port>` is rewritten to the service
//!    container's name and port inside (`rewrites`);
//! 3. the container: reused when it is there with the same image (its
//!    `postStartCommand` runs if it had stopped); otherwise created with the
//!    worktree mounted, a few host ports published 1:1 for app servers, and
//!    its `onCreate`/`updateContent`/`postCreate` commands run once.
//!
//! Every command then goes through `Toolchain::command` (`docker exec`, in
//! its own process group) and `stop` kills that group inside. The container
//! is removed with the ticket's services (they share the `dibber.ticket`
//! label, see `services::down`); `down` removes the network too.
//!
//! With `[egress] enabled`, the network is `--internal` and an allowlist proxy
//! sidecar sits on it (see `egress.rs`); commands get `HTTP(S)_PROXY` and the
//! hosts it refused are appended to their output.
//!
//! On Windows (or `[toolchain] mount = "volume"`) the worktree is not bind
//! mounted: the container works on a named volume that `Toolchain::before` and
//! `after` sync with the worktree around each command (see `volume.rs`). The
//! volume goes with the container and is swept by its label.
//!
//! No devcontainer.json: `up` returns `None` and commands run on this
//! machine, as before. A definition Dibber can't run, or no Docker, is an
//! error the caller turns into "running on your machine, not isolated".

use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

use anyhow::{Context, Result, bail};

use crate::devcontainer::{self, Create, DevContainer, Image, PORTS_LABEL};
use crate::egress;
use crate::features;
use crate::services::{self, docker_cli};
use crate::volume::Volume;

/// Host ports published per container, for app servers (`[preview]`, Run).
const PORTS: usize = 3;

/// What to bring up, as owned data for a worker thread.
#[derive(Clone, Debug)]
pub struct Plan {
    pub repo: PathBuf,
    /// The project's slug (labels and names).
    pub project: String,
    /// The ticket, or `_trunk`, `_walkthrough`, `_onboard`, `run`.
    pub owner: String,
    /// The folder mounted at the workspace folder.
    pub worktree: PathBuf,
    /// `[egress]` when enabled: the project's extra allowed hosts. None = open network.
    pub egress: Option<Vec<String>>,
    /// Work on a synced named volume instead of a bind mount (`[toolchain] mount`).
    pub volume: bool,
}

/// A container that is up, ready for commands.
#[derive(Debug)]
pub struct Toolchain {
    pub container: String,
    pub dc: DevContainer,
    /// Host ports published 1:1.
    pub ports: Vec<u16>,
    next_port: AtomicUsize,
    /// The ticket's network: its services, and containers `beside` it.
    network: String,
    /// (as your machine sees it, as the container sees it), for service addresses.
    rewrites: Vec<(String, String)>,
    /// The egress allowlist in force and its sidecar, when `[egress]` is on.
    egress: Option<(Vec<String>, String)>,
    /// Hosts already reported to the coder.
    reported: Mutex<Vec<String>>,
    /// The synced volume the container works on, when it isn't a bind mount.
    sync: Option<Volume>,
}

/// Numbers exec ids, so each command's pid file is its own.
static NEXT_EXEC: AtomicUsize = AtomicUsize::new(1);

/// A fresh id for one command in a container.
pub fn exec_id() -> String {
    format!("x{}", NEXT_EXEC.fetch_add(1, Ordering::Relaxed))
}

impl Toolchain {
    /// `docker exec` for one shell line, with `env` (services, `PORT`) as the
    /// container sees it. Spawn it like any command; `stop(id)` ends it.
    pub fn command(&self, id: &str, line: &str, env: &[(String, String)]) -> Command {
        let mut env = rewrite(env, &self.rewrites);
        if let Some((_, sidecar)) = &self.egress {
            // Services are reached directly; everything else goes through the proxy.
            let services: Vec<String> =
                self.rewrites.iter().filter_map(|(_, to)| Some(to.split(':').next()?.to_string())).collect();
            env.splice(0..0, egress::proxy_env(sidecar, &services));
        }
        let mut cmd = crate::proc::command("docker");
        cmd.args(devcontainer::exec_args(&self.dc, &self.container, id, line, &env));
        cmd
    }

    /// Call before a command: puts the worktree's changes into the volume
    /// (nothing to do with a bind mount).
    pub fn before(&self) -> Result<()> {
        self.sync.as_ref().map_or(Ok(()), |v| v.push())
    }

    /// Call after a command: brings what it changed back to the worktree.
    /// An error says what didn't come back, for the command's output.
    pub fn after(&self) -> Result<()> {
        self.sync.as_ref().map_or(Ok(()), |v| v.pull())
    }

    /// Kill the process group command `id` started, inside the container.
    pub fn stop(&self, id: &str) {
        let _ = crate::proc::command("docker")
            .args(devcontainer::kill_args(&self.container, id))
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status();
    }

    /// Hosts the egress proxy refused since this was last asked (each reported once).
    pub fn new_blocked(&self) -> Vec<String> {
        let Some((_, sidecar)) = &self.egress else { return vec![] };
        let Ok(logs) = docker_cli(&["logs", sidecar], false) else { return vec![] };
        let mut reported = self.reported.lock().unwrap_or_else(|e| e.into_inner());
        let fresh: Vec<String> = egress::blocked_hosts(&logs).into_iter().filter(|h| !reported.contains(h)).collect();
        reported.extend(fresh.iter().cloned());
        fresh
    }

    /// A published port for an app server (taken in turn).
    pub fn port(&self) -> Option<u16> {
        (!self.ports.is_empty()).then(|| self.ports[self.next_port.fetch_add(1, Ordering::Relaxed) % self.ports.len()])
    }

    /// "node:22 (from .devcontainer/devcontainer.json)", for logs and lights.
    pub fn describe(&self) -> String {
        let image = match &self.dc.image {
            Image::Pull(i) => i.clone(),
            Image::Build { dockerfile, .. } => format!("built from {}", dockerfile.display()),
            Image::Compose(c) => format!("Compose service {}", c.service),
        };
        let files = if self.sync.is_some() { " (files in a synced volume)" } else { "" };
        format!("{image}, in container {}{files}", self.container)
    }
}

/// Service addresses as published on your machine, and as a container on
/// the ticket's network reaches them.
pub fn rewrites(up: &[services::Running]) -> Vec<(String, String)> {
    let mut out = vec![];
    for s in up {
        if let (Some(host), Some(port)) = (s.host_port, s.port) {
            for local in ["127.0.0.1", "localhost"] {
                out.push((format!("{local}:{host}"), format!("{}:{port}", s.container)));
            }
        }
    }
    out
}

/// `env` with every service address rewritten.
pub fn rewrite(env: &[(String, String)], rewrites: &[(String, String)]) -> Vec<(String, String)> {
    env.iter()
        .map(|(k, v)| {
            let v = rewrites.iter().fold(v.clone(), |v, (from, to)| v.replace(from, to));
            (k.clone(), v)
        })
        .collect()
}

/// The ticket's network name.
pub fn network_name(project: &str, owner: &str) -> String {
    format!("{}-net", devcontainer::container_name(project, owner).trim_end_matches("-dev"))
}

/// Read the definition for `repo`, if it has one.
pub fn definition(repo: &Path) -> Result<Option<DevContainer>> {
    let Some(path) = devcontainer::find(repo) else { return Ok(None) };
    let env = |name: &str| std::env::var(name).ok();
    devcontainer::parse(&path, repo, &env).map(Some)
}

/// Make the image exist; returns the tag to run.
/// For Compose it is only an id of the definition (the images are Compose's).
fn ensure_image(project: &str, dc: &DevContainer) -> Result<String> {
    let json = std::fs::read_to_string(&dc.path).unwrap_or_default();
    let mut parts = vec![json];
    let base = match &dc.image {
        Image::Pull(image) => image.clone(),
        Image::Build { dockerfile, .. } => {
            let file = std::fs::read_to_string(dockerfile)
                .with_context(|| format!("reading the Dockerfile {}", dockerfile.display()))?;
            parts.push(file);
            let parts: Vec<&str> = parts.iter().map(String::as_str).collect();
            devcontainer::image_tag(project, &parts)
        }
        Image::Compose(c) => {
            for f in &c.files {
                parts.push(
                    std::fs::read_to_string(f).with_context(|| format!("reading the Compose file {}", f.display()))?,
                );
            }
            let parts: Vec<&str> = parts.iter().map(String::as_str).collect();
            return Ok(devcontainer::image_tag(project, &parts));
        }
    };
    let tag = if dc.features.is_empty() {
        base.clone()
    } else {
        let mut all: Vec<&str> = parts.iter().map(String::as_str).collect();
        all.push("+features");
        devcontainer::image_tag(project, &all)
    };
    if docker_cli(&["image", "inspect", "--format", "{{.Id}}", &tag], false).is_ok() {
        return Ok(tag);
    }
    if docker_cli(&["image", "inspect", "--format", "{{.Id}}", &base], false).is_err() {
        match devcontainer::build_args(dc, &base) {
            Some(mut args) => {
                label_build(&mut args, project);
                let args: Vec<&str> = args.iter().map(String::as_str).collect();
                docker_cli(&args, true).context("building the dev container image")?;
            }
            None => {
                docker_cli(&["pull", &base], true).with_context(|| format!("pulling {base}"))?;
            }
        }
    }
    if !dc.features.is_empty() {
        layer_features(project, dc, &base, &tag)?;
    }
    Ok(tag)
}

/// Mark an image Dibber builds with its project, so the image sweep knows it is ours.
fn label_build(args: &mut Vec<String>, project: &str) {
    args.insert(1, "--label".into());
    args.insert(2, format!("dibber.project={project}"));
}

/// The tags `ensure_image` would run or build on for this definition: the
/// image to keep when sweeping, without building anything. `None` for a
/// definition that can't be read (keep everything then).
fn current_tags(project: &str, dc: &DevContainer) -> Option<Vec<String>> {
    let mut parts = vec![std::fs::read_to_string(&dc.path).ok()?];
    match &dc.image {
        Image::Compose(_) => Some(vec![]), // Compose owns its images
        Image::Pull(image) => {
            let mut tags = vec![image.clone()];
            if !dc.features.is_empty() {
                let mut all: Vec<&str> = parts.iter().map(String::as_str).collect();
                all.push("+features");
                tags.push(devcontainer::image_tag(project, &all));
            }
            Some(tags)
        }
        Image::Build { dockerfile, .. } => {
            parts.push(std::fs::read_to_string(dockerfile).ok()?);
            let refs: Vec<&str> = parts.iter().map(String::as_str).collect();
            let base = devcontainer::image_tag(project, &refs);
            let mut tags = vec![base];
            if !dc.features.is_empty() {
                let mut all = refs;
                all.push("+features");
                tags.push(devcontainer::image_tag(project, &all));
            }
            Some(tags)
        }
    }
}

/// Remove the images Dibber built for `project` other than the ones `keep`
/// names (old definitions, older feature layers). Images in use by a running
/// container aren't removed, and that's fine: the next sweep gets them. Images
/// Dibber only pulled (a `postgres:16`) are never touched: they aren't named
/// `dibber-dev/<project>`.
pub fn sweep_images(project: &str, keep: &[String]) {
    let reference = format!("reference={}", devcontainer::image_repo(project));
    let Ok(out) = docker_cli(&["image", "ls", "--filter", &reference, "--format", "{{.Repository}}:{{.Tag}}"], false)
    else {
        return;
    };
    for tag in stale(&out, keep) {
        let _ = docker_cli(&["image", "rm", &tag], false);
    }
}

/// The listed tags (one per line) that are not in `keep` and are not dangling.
fn stale(listing: &str, keep: &[String]) -> Vec<String> {
    listing
        .lines()
        .map(str::trim)
        .filter(|t| !t.is_empty() && !t.contains("<none>") && !keep.iter().any(|k| k == t))
        .map(String::from)
        .collect()
}

/// Remove egress proxy images other than the one this release builds.
pub fn sweep_egress_images() {
    let Ok(out) = docker_cli(
        &["image", "ls", "--filter", "reference=dibber-egress/egress", "--format", "{{.Repository}}:{{.Tag}}"],
        false,
    ) else {
        return;
    };
    for tag in stale(&out, &[egress::image()]) {
        let _ = docker_cli(&["image", "rm", &tag], false);
    }
}

/// Docker's build cache from our builds only grows. Drop what has gone unused
/// for a week (at most once a day per run of Dibber, whatever the project count).
pub fn prune_build_cache() {
    static LAST: std::sync::Mutex<Option<std::time::Instant>> = std::sync::Mutex::new(None);
    let mut last = LAST.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    if last.is_some_and(|t| t.elapsed() < std::time::Duration::from_secs(24 * 3600)) {
        return;
    }
    *last = Some(std::time::Instant::now());
    let _ = docker_cli(&["builder", "prune", "-f", "--filter", "until=168h"], true);
}

/// A project's periodic cleanup: images of old definitions, stale egress
/// images and the build cache. Containers, networks and volumes are
/// `sweep_services`' job.
pub fn sweep_unused_images(project: &str, repo: &Path) {
    // An unreadable definition keeps all images: better a few extra than a rebuild.
    let keep = match definition(repo) {
        Ok(Some(dc)) => current_tags(project, &dc),
        Ok(None) => Some(vec![]),
        Err(_) => None,
    };
    if let Some(keep) = keep {
        sweep_images(project, &keep);
    }
    sweep_egress_images();
    prune_build_cache();
}

/// A project removed from Dibber: everything of it left in Docker goes (its
/// containers, networks, volumes and images). Its files stay where they are.
pub fn purge_project(project: &str) {
    if services::docker_status().is_err() {
        return;
    }
    let _ = services::sweep(project, |_| false);
    sweep_networks(project, |_| false);
    sweep_volumes(project, |_| false);
    sweep_images(project, &[]);
}

/// Install the definition's `features` on `base`, as image `tag` (see `features.rs`).
fn layer_features(project: &str, dc: &DevContainer, base: &str, tag: &str) -> Result<()> {
    let mut all = vec![];
    for (id, options) in &dc.features {
        all.push(features::resolve(id, options)?);
    }
    let all = features::order(all);
    let user = docker_cli(&["image", "inspect", "--format", "{{.Config.User}}", base], false)?;
    let who = features::user_env(dc.remote_user.as_deref(), dc.container_user.as_deref());
    static NEXT: AtomicUsize = AtomicUsize::new(0);
    let dir = std::env::temp_dir().join(format!(
        "dibber-features-{}-{}",
        std::process::id(),
        NEXT.fetch_add(1, Ordering::Relaxed)
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir)?;
    let built = (|| -> Result<()> {
        std::fs::write(dir.join("Dockerfile"), features::dockerfile(base, &all, &who, user.trim()))?;
        for (i, f) in all.iter().enumerate() {
            std::fs::write(dir.join(features::tar_name(i)), &f.tar)?;
        }
        let dir_text = dir.display().to_string();
        let label = format!("dibber.project={project}");
        docker_cli(&["build", "--label", &label, "-t", tag, &dir_text], true)
            .context("installing the dev container features")?;
        Ok(())
    })();
    let _ = std::fs::remove_dir_all(&dir);
    built
}

/// Start (or update) a Compose toolchain: the project's services plus our override.
fn compose_up(plan: &Plan, dc: &DevContainer, compose: &devcontainer::Compose, create: &Create) -> Result<()> {
    let dir = std::env::temp_dir().join("dibber-compose");
    std::fs::create_dir_all(&dir)?;
    let file = dir.join(format!("{}.yml", devcontainer::compose_project(&plan.project, &plan.owner)));
    std::fs::write(&file, devcontainer::compose_override(dc, compose, create))?;
    let args =
        devcontainer::compose_up_args(compose, &devcontainer::compose_project(&plan.project, &plan.owner), &file);
    let args: Vec<&str> = args.iter().map(String::as_str).collect();
    docker_cli(&args, true).context("starting the Compose dev container")?;
    Ok(())
}

/// What `docker inspect` says about an existing container: running?, its image label, its ports.
fn existing(name: &str) -> Option<(bool, String, Vec<u16>)> {
    let fmt = format!(
        "{{{{.State.Running}}}}\t{{{{index .Config.Labels \"dibber.image\"}}}}\t{{{{index .Config.Labels \"{PORTS_LABEL}\"}}}}"
    );
    let out = docker_cli(&["inspect", "--format", &fmt, name], false).ok()?;
    parse_inspect(&out)
}

fn parse_inspect(out: &str) -> Option<(bool, String, Vec<u16>)> {
    let mut parts = out.trim().split('\t');
    let running = parts.next()? == "true";
    let image = parts.next().unwrap_or("").to_string();
    let ports = parts.next().unwrap_or("").split(',').filter_map(|p| p.trim().parse().ok()).collect();
    Some((running, image, ports))
}

fn free_ports(n: usize) -> Result<Vec<u16>> {
    // Hold every listener until all are picked, so the same port isn't handed out twice.
    let held: Vec<std::net::TcpListener> =
        (0..n).map(|_| std::net::TcpListener::bind("127.0.0.1:0")).collect::<std::io::Result<_>>()?;
    held.iter().map(|l| Ok(l.local_addr()?.port())).collect()
}

/// Run one lifecycle command to the end, failing with its output.
fn lifecycle(
    dc: &DevContainer,
    container: &str,
    key: &str,
    cmd: &devcontainer::Lifecycle,
    env: &[(String, String)],
) -> Result<()> {
    let line = devcontainer::lifecycle_line(cmd);
    let args = devcontainer::exec_args(dc, container, &exec_id(), &line, env);
    let args: Vec<&str> = args.iter().map(String::as_str).collect();
    docker_cli(&args, true).with_context(|| format!("the dev container's `{key}` failed"))?;
    Ok(())
}

/// Bring the ticket's toolchain container up (see the module docs). `None`:
/// the repo has no devcontainer.json, so commands run on this machine.
pub fn up(plan: &Plan, services: &[services::Running], cancel: &AtomicBool) -> Result<Option<Toolchain>> {
    let network = network_name(&plan.project, &plan.owner);
    let hosts = plan.egress.as_ref().map(|extra| egress::allowlist(&plan.worktree, extra));
    let Some(mut tc) = up_on(plan, &network, hosts, cancel)? else { return Ok(None) };
    for s in services {
        // Already on it is fine; anything else shows up as a connection error later.
        let _ = docker_cli(&["network", "connect", "--alias", &s.name, &network, &s.container], false);
    }
    tc.rewrites = rewrites(services);
    Ok(Some(tc))
}

impl Toolchain {
    /// Another container on this one's network, for another folder (the base
    /// branch's export for before/after screenshots): it reaches the same
    /// services the same way. Remove it with `down(project, &plan.owner)`.
    pub fn beside(&self, plan: &Plan, cancel: &AtomicBool) -> Result<Option<Toolchain>> {
        let hosts = self.egress.as_ref().map(|(hosts, _)| hosts.clone());
        let plan = Plan { volume: self.sync.is_some(), ..plan.clone() };
        let Some(mut tc) = up_on(&plan, &self.network, hosts, cancel)? else { return Ok(None) };
        tc.rewrites = self.rewrites.clone();
        Ok(Some(tc))
    }
}

/// The egress sidecar for `hosts`, on the ticket's network (reused when it is
/// running with the same list). Returns its name.
fn ensure_sidecar(plan: &Plan, network: &str, hosts: &[String], want: &[egress::Forward]) -> Result<String> {
    let name = egress::sidecar_name(network);
    let fmt = format!(
        "{{{{.State.Running}}}}\t{{{{index .Config.Labels \"{}\"}}}}\t{{{{index .Config.Labels \"{}\"}}}}",
        egress::ALLOW_LABEL,
        egress::FORWARDS_LABEL
    );
    // Forwards of containers beside this one (before/after screenshots) are kept.
    let mut forwards = vec![];
    if let Ok(out) = docker_cli(&["inspect", "--format", &fmt, &name], false) {
        let mut parts = out.trim().split('\t');
        let (running, allow, old) =
            (parts.next() == Some("true"), parts.next().unwrap_or(""), parts.next().unwrap_or(""));
        forwards = egress::parse_forwards(old);
        let merged = egress::merge_forwards(forwards.clone(), want);
        if running && allow == hosts.join(",") && merged == forwards {
            return Ok(name);
        }
        forwards = merged;
        docker_cli(&["rm", "-f", &name], false)?; // stopped, or another list: start over
    }
    forwards = egress::merge_forwards(forwards, want);
    let image = egress::ensure_image()?;
    let args = egress::run_args(&name, &image, &plan.project, &plan.owner, hosts, &forwards);
    let args: Vec<&str> = args.iter().map(String::as_str).collect();
    docker_cli(&args, false).context("starting the egress proxy")?;
    let join = egress::network_connect_args(network, &name);
    let join: Vec<&str> = join.iter().map(String::as_str).collect();
    docker_cli(&join, false).context("putting the egress proxy on the ticket's network")?;
    Ok(name)
}

/// `plan`'s container, on `network` (made if missing). No services connected.
/// `hosts` is the egress allowlist when `[egress]` is on.
fn up_on(plan: &Plan, network: &str, hosts: Option<Vec<String>>, cancel: &AtomicBool) -> Result<Option<Toolchain>> {
    let Some(dc) = definition(&plan.repo)? else { return Ok(None) };
    services::docker_status().map_err(|i| anyhow::anyhow!("{}", i.problem()))?;
    let image = ensure_image(&plan.project, &dc)?;
    if cancel.load(Ordering::Relaxed) {
        bail!("cancelled");
    }
    if docker_cli(&["network", "inspect", "--format", "{{.Id}}", network], false).is_err() {
        let project = format!("dibber.project={}", plan.project);
        let owner = format!("dibber.ticket={}", plan.owner);
        let mut args = vec!["network", "create", "--label", &project, "--label", &owner];
        if hosts.is_some() {
            args.push("--internal");
        }
        args.push(network);
        docker_cli(&args, false)?;
    }
    // A network made under the other setting would leave the fence open (or the container cut off).
    let internal = docker_cli(&["network", "inspect", "--format", "{{.Internal}}", network], false)?;
    if (internal.trim() == "true") != hosts.is_some() {
        let was = if hosts.is_some() { "off" } else { "on" };
        bail!("the ticket's network {network} was made with [egress] {was}; remove it and retry");
    }
    let container = devcontainer::container_name(&plan.project, &plan.owner);
    let volume = plan.volume.then(|| devcontainer::volume_name(&plan.project, &plan.owner));
    let key = devcontainer::image_key(&image, plan.volume);
    let found = existing(&container);
    let ports = match &found {
        Some((_, label, ports)) if *label == key => ports.clone(),
        _ => free_ports(PORTS)?,
    };
    let egress = match hosts {
        Some(hosts) => {
            // The container's ports can't be published from an internal network:
            // the sidecar publishes them and forwards to the container.
            let forwards: Vec<egress::Forward> = ports
                .iter()
                .map(|p| egress::Forward { host_port: *p, container: container.clone(), port: *p })
                .collect();
            let sidecar = ensure_sidecar(plan, network, &hosts, &forwards)?;
            Some((hosts, sidecar))
        }
        None => None,
    };
    let proxy = egress.as_ref().map(|(_, s)| egress::proxy_env(s, &[])).unwrap_or_default();
    let create = Create {
        image: &image,
        project: &plan.project,
        owner: &plan.owner,
        worktree: &plan.worktree,
        network: Some(network),
        ports: &ports,
        publish: egress.is_none(),
        volume: volume.as_deref(),
    };
    let compose = match &dc.image {
        Image::Compose(c) => Some(c.clone()),
        _ => None,
    };
    let sync = volume.as_ref().map(|_| {
        let user = dc.remote_user.as_deref().or(dc.container_user.as_deref());
        Volume::new(&container, &dc.workspace, user, &plan.worktree)
    });
    let ports = match found {
        Some((running, label, _)) if label == key => {
            if !running {
                match &compose {
                    // Its sibling services stopped with it: bring them all back.
                    Some(c) => compose_up(plan, &dc, c, &create)?,
                    None => {
                        docker_cli(&["start", &container], false)?;
                    }
                }
                if let Some(cmd) = &dc.post_start {
                    lifecycle(&dc, &container, "postStartCommand", cmd, &proxy)?;
                }
            }
            ports
        }
        found => {
            if found.is_some() {
                docker_cli(&["rm", "-f", &container], false)?; // an older image: start over
            }
            if let Some(v) = &volume {
                // Kept if it is there: its files are the worktree's, synced.
                if docker_cli(&["volume", "inspect", v], false).is_err() {
                    let args = devcontainer::volume_create_args(&plan.project, &plan.owner);
                    let args: Vec<&str> = args.iter().map(String::as_str).collect();
                    docker_cli(&args, false).context("creating the working copy's volume")?;
                }
            }
            match &compose {
                Some(c) => compose_up(plan, &dc, c, &create)?,
                None => {
                    let args = devcontainer::run_args(&dc, &create);
                    let args: Vec<&str> = args.iter().map(String::as_str).collect();
                    docker_cli(&args, false).context("starting the dev container")?;
                }
            }
            if let Some(v) = &sync {
                v.claim()?;
                v.push()?; // the lifecycle commands need the files
            }
            for (key, cmd) in &dc.on_create {
                if cancel.load(Ordering::Relaxed) {
                    bail!("cancelled");
                }
                lifecycle(&dc, &container, key, cmd, &proxy)?;
            }
            if let Some(v) = &sync {
                v.pull()?;
            }
            if let Some(cmd) = &dc.post_start {
                lifecycle(&dc, &container, "postStartCommand", cmd, &proxy)?;
            }
            ports
        }
    };
    Ok(Some(Toolchain {
        container,
        dc,
        ports,
        next_port: AtomicUsize::new(0),
        network: network.to_string(),
        rewrites: vec![],
        egress,
        reported: Mutex::new(vec![]),
        sync,
    }))
}

/// Remove the ticket's network (its container goes with its services).
pub fn down(project: &str, owner: &str) {
    // A Compose toolchain: its services and volumes go too (`down -v`), found by project name.
    let compose = devcontainer::compose_project(project, owner);
    let filter = format!("label=com.docker.compose.project={compose}");
    if docker_cli(&["ps", "-aq", "--filter", &filter], false).is_ok_and(|ids| !ids.trim().is_empty()) {
        let args = devcontainer::compose_down_args(&compose);
        let args: Vec<&str> = args.iter().map(String::as_str).collect();
        let _ = docker_cli(&args, true);
    }
    let _ = docker_cli(&["rm", "-f", &devcontainer::container_name(project, owner)], false);
    let _ = docker_cli(&["volume", "rm", "-f", &devcontainer::volume_name(project, owner)], false);
    let _ = docker_cli(&["rm", "-f", &egress::sidecar_name(&network_name(project, owner))], false);
    let _ = docker_cli(&["network", "rm", &network_name(project, owner)], false);
}

/// Remove the project's ticket networks that `keep` says no to (after their
/// containers are gone: a network in use isn't removed, and that's fine).
pub fn sweep_networks(project: &str, keep: impl Fn(&str) -> bool) {
    let filter = format!("label=dibber.project={project}");
    let Ok(out) = docker_cli(
        &["network", "ls", "--filter", &filter, "--format", "{{.Name}}\t{{.Label \"dibber.ticket\"}}"],
        false,
    ) else {
        return;
    };
    for line in out.lines() {
        if let Some((name, ticket)) = line.split_once('\t')
            && !keep(ticket.trim())
        {
            let _ = docker_cli(&["network", "rm", name.trim()], false);
        }
    }
}

/// Remove the project's working-copy volumes that `keep` says no to (the
/// containers are gone by now; one still in use isn't removed, and that's fine).
pub fn sweep_volumes(project: &str, keep: impl Fn(&str) -> bool) {
    let filter = format!("label=dibber.project={project}");
    let Ok(out) = docker_cli(
        &["volume", "ls", "--filter", &filter, "--format", "{{.Name}}\t{{.Label \"dibber.ticket\"}}"],
        false,
    ) else {
        return;
    };
    for line in out.lines() {
        if let Some((name, ticket)) = line.split_once('\t')
            && !keep(ticket.trim())
        {
            let _ = docker_cli(&["volume", "rm", name.trim()], false);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_sweep_keeps_current_and_dangling_images() {
        let listing = "dibber-dev/app:aaa\ndibber-dev/app:bbb\n<none>:<none>\n\n";
        assert_eq!(stale(listing, &["dibber-dev/app:bbb".to_string()]), vec!["dibber-dev/app:aaa".to_string()]);
        assert_eq!(stale(listing, &[]).len(), 2);
    }

    #[test]
    fn builds_are_labelled_with_the_project() {
        let mut a = vec!["build".to_string(), "-t".into(), "x".into()];
        label_build(&mut a, "app");
        assert_eq!(a[..3], ["build", "--label", "dibber.project=app"]);
    }

    #[test]
    fn service_addresses_are_rewritten_for_the_container() {
        let up = vec![services::Running {
            name: "db".into(),
            container: "dibber-app-t-001-db".into(),
            host_port: Some(54321),
            port: Some(5432),
            env: vec![],
        }];
        let r = rewrites(&up);
        let env = vec![
            ("DATABASE_URL".to_string(), "postgres://u:p@127.0.0.1:54321/app".to_string()),
            ("OTHER".to_string(), "http://localhost:54321/x and 127.0.0.1:9999".to_string()),
        ];
        let got = rewrite(&env, &r);
        assert_eq!(got[0].1, "postgres://u:p@dibber-app-t-001-db:5432/app");
        assert_eq!(got[1].1, "http://dibber-app-t-001-db:5432/x and 127.0.0.1:9999", "only service ports change");
    }

    #[test]
    fn inspect_output_and_names() {
        assert_eq!(parse_inspect("true\tnode:22\t4001,4002\n"), Some((true, "node:22".into(), vec![4001, 4002])));
        assert_eq!(parse_inspect("false\t\t"), Some((false, String::new(), vec![])));
        assert_eq!(network_name("My App", "T-001"), "dibber-my-app-t-001-net");
        let ports = free_ports(3).unwrap();
        assert_eq!(ports.len(), 3);
        assert!(ports[0] != ports[1] && ports[1] != ports[2] && ports[0] != ports[2]);
        assert_ne!(exec_id(), exec_id());
    }

    /// Real Docker: `DIBBER_DOCKER_TESTS=1 cargo test -p dibber-core -- --ignored toolchain`.
    #[test]
    #[ignore]
    fn a_command_runs_in_the_container_and_stop_ends_its_children() {
        if std::env::var("DIBBER_DOCKER_TESTS").is_err() {
            return;
        }
        let repo = std::env::temp_dir().join(format!("dibber-toolchain-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&repo);
        std::fs::create_dir_all(repo.join(".devcontainer")).unwrap();
        std::fs::write(
            repo.join(".devcontainer/devcontainer.json"),
            r#"{"image": "alpine:3.21", "onCreateCommand": "echo created > /tmp/created"}"#,
        )
        .unwrap();
        std::fs::write(repo.join("hello.txt"), "hi from the worktree\n").unwrap();
        let plan = Plan {
            repo: repo.clone(),
            project: "dibber-test".into(),
            owner: format!("t{}", std::process::id()),
            worktree: repo.clone(),
            egress: None,
            volume: false,
        };
        let tc = up(&plan, &[], &AtomicBool::new(false)).unwrap().unwrap();
        let out = tc
            .command(&exec_id(), "cat hello.txt; cat /tmp/created; echo $PORT", &[("PORT".into(), "4001".into())])
            .output()
            .unwrap();
        let text = String::from_utf8_lossy(&out.stdout);
        assert!(text.contains("hi from the worktree") && text.contains("created") && text.contains("4001"), "{text}");

        // Reused, not recreated: onCreate doesn't run again.
        let again = up(&plan, &[], &AtomicBool::new(false)).unwrap().unwrap();
        assert_eq!(again.ports, tc.ports);

        // A command longer than docker's 2 s output drain keeps its output
        // and exit code (setsid used to fork it away: exit 0 at 2.1 s).
        let long = tc.command(&exec_id(), "sleep 3; echo done; exit 3", &[]).output().unwrap();
        assert_eq!(long.status.code(), Some(3));
        assert_eq!(String::from_utf8_lossy(&long.stdout).trim(), "done");

        let id = exec_id();
        let mut child = tc.command(&id, "sleep 300 & sleep 301", &[]).spawn().unwrap();
        std::thread::sleep(std::time::Duration::from_secs(2));
        tc.stop(&id);
        let _ = child.wait();
        let left = tc.command(&exec_id(), "ps -o args | grep -c 'sleep 30[01]' || true", &[]).output().unwrap();
        assert_eq!(String::from_utf8_lossy(&left.stdout).trim(), "0", "the background child is gone too");
        down(&plan.project, &plan.owner);
        let _ = std::fs::remove_dir_all(&repo);
    }

    /// Compose: the named service is the toolchain (worktree mounted, a
    /// sibling service reachable by name), and `down` removes the lot.
    #[test]
    #[ignore]
    fn a_compose_service_is_the_toolchain_and_down_removes_the_project() {
        if std::env::var("DIBBER_DOCKER_TESTS").is_err() {
            return;
        }
        let repo = std::env::temp_dir().join(format!("dibber-toolchain-compose-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&repo);
        std::fs::create_dir_all(repo.join(".devcontainer")).unwrap();
        std::fs::write(
            repo.join(".devcontainer/compose.yml"),
            "services:\n  app:\n    image: alpine:3.21\n    command: sleep infinity\n  side:\n    image: alpine:3.21\n    \
             command: sleep infinity\nvolumes:\n  cache: {}\n",
        )
        .unwrap();
        std::fs::write(
            repo.join(".devcontainer/devcontainer.json"),
            r#"{"dockerComposeFile": "compose.yml", "service": "app", "runServices": ["side"], "workspaceFolder": "/work"}"#,
        )
        .unwrap();
        std::fs::write(repo.join("hello.txt"), "hi from compose\n").unwrap();
        let plan = Plan {
            repo: repo.clone(),
            project: "dibber-test".into(),
            owner: format!("k{}", std::process::id()),
            worktree: repo.clone(),
            egress: None,
            volume: false,
        };
        let tc = up(&plan, &[], &AtomicBool::new(false)).unwrap().unwrap();
        let out =
            tc.command(&exec_id(), "cat hello.txt && ping -c1 side >/dev/null && echo reached", &[]).output().unwrap();
        let text = String::from_utf8_lossy(&out.stdout);
        assert!(
            text.contains("hi from compose") && text.contains("reached"),
            "{text} {}",
            String::from_utf8_lossy(&out.stderr)
        );
        let labels =
            docker_cli(&["inspect", "--format", "{{index .Config.Labels \"dibber.ticket\"}}", &tc.container], false)
                .unwrap();
        assert_eq!(labels.trim(), plan.owner);
        let filter =
            format!("label=com.docker.compose.project={}", devcontainer::compose_project(&plan.project, &plan.owner));
        assert_eq!(docker_cli(&["ps", "-aq", "--filter", &filter], false).unwrap().lines().count(), 2);
        down(&plan.project, &plan.owner);
        assert_eq!(docker_cli(&["ps", "-aq", "--filter", &filter], false).unwrap().trim(), "");
        let _ = std::fs::remove_dir_all(&repo);
    }

    /// Features: fetched from ghcr.io and installed as a layer (needs the network).
    #[test]
    #[ignore]
    fn a_feature_from_ghcr_is_installed_in_the_image() {
        if std::env::var("DIBBER_DOCKER_TESTS").is_err() {
            return;
        }
        let repo = std::env::temp_dir().join(format!("dibber-toolchain-feat-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&repo);
        std::fs::create_dir_all(&repo).unwrap();
        std::fs::write(
            repo.join(".devcontainer.json"),
            r#"{"image": "debian:12-slim", "features": {"ghcr.io/devcontainers/features/node:1": {"version": "20"}}}"#,
        )
        .unwrap();
        let plan = Plan {
            repo: repo.clone(),
            project: "dibber-test".into(),
            owner: format!("f{}", std::process::id()),
            worktree: repo.clone(),
            egress: None,
            volume: false,
        };
        let tc = up(&plan, &[], &AtomicBool::new(false)).unwrap().unwrap();
        let out = tc.command(&exec_id(), "node --version", &[]).output().unwrap();
        let text = String::from_utf8_lossy(&out.stdout);
        assert!(text.starts_with("v20."), "{text} {}", String::from_utf8_lossy(&out.stderr));
        down(&plan.project, &plan.owner);
        let _ = std::fs::remove_dir_all(&repo);
    }

    /// A git repo with an alpine dev container, for the volume tests.
    fn volume_repo(name: &str) -> PathBuf {
        let repo = std::env::temp_dir().join(format!("dibber-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&repo);
        std::fs::create_dir_all(&repo).unwrap();
        std::fs::write(repo.join(".devcontainer.json"), r#"{"image": "alpine:3.21"}"#).unwrap();
        std::fs::write(repo.join(".gitignore"), "ignored/\n").unwrap();
        crate::git::git(&repo, &["init", "-q"]).unwrap();
        repo
    }

    /// Volume mode: files written in the container reach the worktree, host
    /// edits reach the container, deletions go both ways, ignored files stay
    /// in the volume, and `down` removes the volume.
    #[test]
    #[ignore]
    fn a_volume_checkout_is_synced_with_the_worktree_around_each_command() {
        if std::env::var("DIBBER_DOCKER_TESTS").is_err() {
            return;
        }
        let repo = volume_repo("volume");
        std::fs::write(repo.join("hello.txt"), "hi from the host\n").unwrap();
        let mut ctx = crate::tools::ToolCtx::new(&repo, crate::config::ProjectConfig::default().shell_prefix());
        ctx.volume = true;
        let owner = format!("v{}", std::process::id());
        ctx.find_toolchain("dibber-test", &owner);
        ctx.start_services().unwrap();
        assert!(ctx.toolchain.is_some(), "{:?}", ctx.not_isolated);
        let run = |line: &str| crate::tools::shell::run_shell(line, &ctx, std::time::Duration::from_secs(60)).unwrap();

        let out =
            run("cat hello.txt; echo from-container > made.txt; mkdir -p sub ignored; echo deep > sub/deep.txt; \
                       echo dep > ignored/dep.txt");
        assert!(out.contains("hi from the host"), "{out}");
        assert_eq!(std::fs::read_to_string(repo.join("made.txt")).unwrap().trim(), "from-container");
        assert_eq!(std::fs::read_to_string(repo.join("sub/deep.txt")).unwrap().trim(), "deep");
        assert!(!repo.join("ignored").exists(), "git-ignored files stay in the volume");

        std::fs::write(repo.join("hello.txt"), "edited on the host\n").unwrap();
        std::fs::write(repo.join("new.txt"), "new on the host\n").unwrap();
        let out = run("cat hello.txt new.txt; cat ignored/dep.txt");
        assert!(out.contains("edited on the host") && out.contains("new on the host") && out.contains("dep"), "{out}");

        run("rm made.txt");
        assert!(!repo.join("made.txt").exists(), "deleted in the container, gone on the host");
        std::fs::remove_file(repo.join("new.txt")).unwrap();
        let out = run("ls");
        assert!(!out.contains("new.txt") && out.contains("hello.txt"), "{out}");
        assert!(repo.join("hello.txt").exists(), "a command that changes nothing leaves the worktree alone");

        down("dibber-test", &owner);
        let volume = devcontainer::volume_name("dibber-test", &owner);
        assert!(docker_cli(&["volume", "inspect", &volume], false).is_err(), "the volume goes with the ticket");
        let _ = std::fs::remove_dir_all(&repo);
    }

    /// A merge conflict in volume mode: the host leaves the merge open, the
    /// container sees the markers and has no git, the coder resolves by editing
    /// files, and the host finishes the merge.
    #[test]
    #[ignore]
    fn a_conflict_is_resolved_through_the_volume_without_git_in_the_container() {
        if std::env::var("DIBBER_DOCKER_TESTS").is_err() {
            return;
        }
        use crate::git::{commit_all, commit_work, ensure_worktree, git, merge_in_progress, merge_into_worktree};
        let repo = volume_repo("conflict");
        git(&repo, &["config", "user.email", "dibber@example.invalid"]).unwrap();
        git(&repo, &["config", "user.name", "Dibber Test"]).unwrap();
        git(&repo, &["checkout", "-q", "-b", "main"]).unwrap();
        std::fs::write(repo.join("same.txt"), "start\n").unwrap();
        commit_all(&repo, "init").unwrap();
        let wt = repo.with_extension("wt");
        let _ = std::fs::remove_dir_all(&wt);
        ensure_worktree(&repo, &wt, "dibber/T-1", "main").unwrap();
        std::fs::write(wt.join("same.txt"), "branch\n").unwrap();
        commit_all(&wt, "T-1: branch").unwrap();
        std::fs::write(repo.join("same.txt"), "main\n").unwrap();
        commit_all(&repo, "main").unwrap();

        assert_eq!(merge_into_worktree(&wt, "main").unwrap(), Err(vec!["same.txt".to_string()]));
        assert!(merge_in_progress(&wt));

        let mut ctx = crate::tools::ToolCtx::new(&wt, crate::config::ProjectConfig::default().shell_prefix());
        ctx.volume = true;
        let owner = format!("c{}", std::process::id());
        ctx.find_toolchain("dibber-test", &owner);
        ctx.start_services().unwrap();
        assert!(ctx.toolchain.is_some(), "{:?}", ctx.not_isolated);
        let run = |line: &str| crate::tools::shell::run_shell(line, &ctx, std::time::Duration::from_secs(60)).unwrap();

        // The markers reach the container; the history does not.
        let out = run("grep -c '^<<<<<<<' same.txt; ls -d .git 2>&1");
        assert!(out.contains('1') && out.contains("No such file"), "{out}");
        // The coder resolves it by editing the file, with no git.
        run("printf 'branch\\nmain\\n' > same.txt");
        assert_eq!(std::fs::read_to_string(wt.join("same.txt")).unwrap(), "branch\nmain\n");
        assert_eq!(crate::git::unfinished_operation(&wt).unwrap(), None);

        assert!(commit_work(&wt, "T-1: resolved").unwrap());
        assert!(!merge_in_progress(&wt));
        assert_eq!(git(&wt, &["rev-list", "--parents", "-n1", "HEAD"]).unwrap().split_whitespace().count(), 3);

        down("dibber-test", &owner);
        let _ = crate::git::remove_worktree(&repo, &wt, "dibber/T-1");
        let _ = std::fs::remove_dir_all(&repo);
    }

    /// Timing, bind mount against volume: `DIBBER_DOCKER_TESTS=1 cargo test -p
    /// dibber-core -- --ignored --nocapture timing`. Reads a few thousand files.
    #[test]
    #[ignore]
    fn timing_bind_mount_against_volume() {
        if std::env::var("DIBBER_DOCKER_TESTS").is_err() {
            return;
        }
        use std::time::Instant;
        let repo = volume_repo("timing");
        for d in 0..60 {
            let dir = repo.join(format!("src/d{d}"));
            std::fs::create_dir_all(&dir).unwrap();
            for f in 0..50 {
                std::fs::write(dir.join(format!("f{f}.txt")), format!("file {d} {f}\n").repeat(20)).unwrap();
            }
        }
        let owner = |kind: &str| format!("{kind}{}", std::process::id());
        let plan = |volume: bool, kind: &str| Plan {
            repo: repo.clone(),
            project: "dibber-test".into(),
            owner: owner(kind),
            worktree: repo.clone(),
            egress: None,
            volume,
        };
        let time = |tc: &Toolchain, line: &str| {
            let t = Instant::now();
            let out = tc.command(&exec_id(), line, &[]).output().unwrap();
            assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
            t.elapsed().as_secs_f64()
        };
        let list = "find . -type f | wc -l";
        let read = "find . -type f -exec cat {} + | wc -c";

        let bind = up(&plan(false, "tb"), &[], &AtomicBool::new(false)).unwrap().unwrap();
        eprintln!("bind:   exec overhead {:.2}s", time(&bind, "true"));
        eprintln!("bind:   list 3000 files {:.2}s, read them {:.2}s", time(&bind, list), time(&bind, read));

        let t = Instant::now();
        let vol = up(&plan(true, "tv"), &[], &AtomicBool::new(false)).unwrap().unwrap();
        eprintln!("volume: up with the first push of 3000 files {:.2}s", t.elapsed().as_secs_f64());
        eprintln!("volume: exec overhead {:.2}s", time(&vol, "true"));
        eprintln!("volume: list 3000 files {:.2}s, read them {:.2}s", time(&vol, list), time(&vol, read));
        let t = Instant::now();
        vol.before().unwrap();
        eprintln!("volume: push, nothing changed {:.2}s", t.elapsed().as_secs_f64());
        std::fs::write(repo.join("src/d0/f0.txt"), "edited\n").unwrap();
        let t = Instant::now();
        vol.before().unwrap();
        eprintln!("volume: push, one file changed {:.2}s", t.elapsed().as_secs_f64());
        let t = Instant::now();
        vol.after().unwrap();
        eprintln!("volume: pull, nothing changed {:.2}s", t.elapsed().as_secs_f64());
        let _ = time(&vol, "echo x > src/d1/f1.txt");
        let t = Instant::now();
        vol.after().unwrap();
        eprintln!("volume: pull, one file changed {:.2}s", t.elapsed().as_secs_f64());
        assert_eq!(std::fs::read_to_string(repo.join("src/d1/f1.txt")).unwrap().trim(), "x");

        down("dibber-test", &owner("tb"));
        down("dibber-test", &owner("tv"));
        let _ = std::fs::remove_dir_all(&repo);
    }

    /// The path every check and `run_command` takes: `ToolCtx` finds the
    /// definition, `start_services` brings it up, `run_shell` runs inside.
    #[test]
    #[ignore]
    fn checks_run_in_the_container_through_the_tool_context() {
        if std::env::var("DIBBER_DOCKER_TESTS").is_err() {
            return;
        }
        let repo = std::env::temp_dir().join(format!("dibber-toolchain-ctx-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&repo);
        std::fs::create_dir_all(&repo).unwrap();
        std::fs::write(repo.join(".devcontainer.json"), r#"{"image": "alpine:3.21"}"#).unwrap();
        let mut ctx = crate::tools::ToolCtx::new(&repo, crate::config::ProjectConfig::default().shell_prefix());
        let owner = format!("c{}", std::process::id());
        ctx.find_toolchain("dibber-test", &owner);
        ctx.start_services().unwrap();
        assert!(ctx.toolchain.is_some(), "{:?}", ctx.not_isolated);
        let out =
            crate::tools::shell::run_shell("cat /etc/alpine-release && pwd", &ctx, std::time::Duration::from_secs(60))
                .unwrap();
        assert!(out.contains("3.21") && out.contains("/work"), "{out}");

        // A second folder in a container beside it, on the same network.
        let other = repo.with_extension("base");
        let _ = std::fs::remove_dir_all(&other);
        std::fs::create_dir_all(&other).unwrap();
        std::fs::write(other.join(".devcontainer.json"), r#"{"image": "alpine:3.21"}"#).unwrap();
        std::fs::write(other.join("marker"), "base side").unwrap();
        let tc = ctx.toolchain.as_ref().unwrap();
        let base = Plan {
            repo: other.clone(),
            project: "dibber-test".into(),
            owner: format!("{owner}-base"),
            worktree: other.clone(),
            egress: None,
            volume: false,
        };
        let beside = tc.beside(&base, &AtomicBool::new(false)).unwrap().unwrap();
        let net = docker_cli(&["inspect", "--format", "{{json .NetworkSettings.Networks}}", &beside.container], false)
            .unwrap();
        assert!(net.contains(&tc.network), "{net}");
        let out = beside.command(&exec_id(), "cat marker", &[]).output().unwrap();
        assert_eq!(String::from_utf8_lossy(&out.stdout).trim(), "base side");
        down("dibber-test", &base.owner);
        let _ = std::fs::remove_dir_all(&other);

        down("dibber-test", &owner);
        let _ = std::fs::remove_dir_all(&repo);
    }
}
