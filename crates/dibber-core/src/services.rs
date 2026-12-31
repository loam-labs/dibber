//! Backing services (databases, caches, queues…) run in Docker, declared in
//! `[services.<name>]` of `.dibber/project.toml`.
//!
//! - Each ticket gets its own copy of a `scope = "ticket"` service, so parallel
//!   agents never share data; `scope = "project"` services are one shared copy.
//! - Everything goes through the `docker` CLI, synchronously: no daemon
//!   library, no async runtime. Docker Desktop is only needed by projects
//!   that declare services.
//! - Containers carry `dibber.project` / `dibber.ticket` / `dibber.service`
//!   labels, so cleanup is a label query, not bookkeeping: the orchestrator
//!   removes a ticket's containers when its worktree goes, and sweeps
//!   leftovers at startup.
//! - Starting is idempotent (an existing container is reused, data and all),
//!   so a worker can call `Plan::up` before every run.

use std::collections::BTreeMap;
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::process::Stdio;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};

use crate::config::{ServiceConfig, ServiceScope, read_env};

/// The `dibber.ticket` label of `scope = "project"` services.
pub const PROJECT_SCOPE: &str = "project";

/// Quick Docker calls (inspect, port, rm…).
const QUICK: Duration = Duration::from_secs(60);
/// `docker run` may pull the image first.
const PULL: Duration = Duration::from_secs(15 * 60);

/// Why Docker can't be used, with what to do about it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DockerIssue {
    NotInstalled,
    NotRunning(String),
}

impl DockerIssue {
    /// What is wrong with Docker, in a sentence.
    pub fn problem(&self) -> String {
        match self {
            Self::NotInstalled => "This project runs services in Docker, but Docker isn't installed.".into(),
            Self::NotRunning(why) => format!("This project runs services in Docker, but Docker isn't running ({why})."),
        }
    }

    /// What to do about it, step by step.
    pub fn steps(&self) -> Vec<String> {
        let mut steps = vec![];
        if *self == Self::NotInstalled {
            steps.push(if cfg!(windows) {
                "Install Docker Desktop: `winget install Docker.DockerDesktop` (or from docker.com), then sign out and in."
                    .into()
            } else {
                "Install Docker (Docker Desktop, or the Docker engine) from docker.com.".into()
            });
        }
        steps.push("Start Docker Desktop and wait until it says the engine is running.".into());
        steps
    }
}

/// Is the Docker engine there and answering?
pub fn docker_status() -> Result<(), DockerIssue> {
    docker_status_within(Duration::from_secs(20))
}

/// `docker_status`, with your own patience for a Docker that hangs.
pub fn docker_status_within(timeout: Duration) -> Result<(), DockerIssue> {
    match docker(&["version", "--format", "{{.Server.Version}}"], timeout) {
        Ok(_) => Ok(()),
        Err(DockerError::Missing) => Err(DockerIssue::NotInstalled),
        Err(e) => Err(DockerIssue::NotRunning(first_line(&e.to_string()))),
    }
}

/// A service that is up: where it answers and what it gives commands.
#[derive(Clone, Debug, PartialEq)]
pub struct Running {
    pub name: String,
    pub container: String,
    pub host_port: Option<u16>,
    /// The port it listens on inside its container (what a toolchain
    /// container on the same network connects to).
    pub port: Option<u16>,
    /// `expose` with `{port}` filled in.
    pub env: Vec<(String, String)>,
}

impl Running {
    /// "db (postgres:17) on 127.0.0.1:54321"
    pub fn describe(&self, image: &str) -> String {
        match self.host_port {
            Some(p) => format!("{} ({image}) on 127.0.0.1:{p}", self.name),
            None => format!("{} ({image})", self.name),
        }
    }
}

/// One ticket's services, as owned data for a worker thread.
#[derive(Clone, Debug)]
pub struct Plan {
    /// The project's slug (container names and the `dibber.project` label).
    pub project: String,
    pub ticket: String,
    pub services: BTreeMap<String, ServiceConfig>,
}

impl Plan {
    /// `None` when the project declares no services.
    pub fn new(project: &str, ticket: &str, services: &BTreeMap<String, ServiceConfig>) -> Option<Self> {
        (!services.is_empty()).then(|| Self {
            project: project.to_string(),
            ticket: ticket.to_string(),
            services: services.clone(),
        })
    }

    fn spec(&self, name: &str) -> Result<&ServiceConfig> {
        self.services
            .get(name)
            .with_context(|| format!("no service named '{name}' (this project has: {})", self.names().join(", ")))
    }

    /// The names of the services.
    pub fn names(&self) -> Vec<String> {
        self.services.keys().cloned().collect()
    }

    /// The `dibber.ticket` label (and name part) a service runs under.
    fn owner(&self, spec: &ServiceConfig) -> &str {
        match spec.scope {
            ServiceScope::Ticket => &self.ticket,
            ServiceScope::Project => PROJECT_SCOPE,
        }
    }

    /// The Docker container name for a service.
    pub fn container(&self, name: &str) -> Result<String> {
        Ok(container_name(&self.project, self.owner(self.spec(name)?), name))
    }

    /// Start (or reuse) every service and wait until each is ready.
    pub fn up(&self, cancel: &AtomicBool) -> Result<Vec<Running>> {
        docker_status().map_err(|i| anyhow::anyhow!("{} {}", i.problem(), i.steps().join(" ")))?;
        self.services.keys().map(|n| self.up_one(n, cancel)).collect()
    }

    /// Start (or reuse) one service and wait until it's ready.
    pub fn up_one(&self, name: &str, cancel: &AtomicBool) -> Result<Running> {
        let spec = self.spec(name)?;
        let container = self.container(name)?;
        match inspect_running(&container)? {
            Some(true) => {}
            Some(false) => {
                docker(&["start", &container], QUICK).map_err(anyhow::Error::from)?;
            }
            None => self.create(name, spec, None)?,
        }
        let host_port = match spec.port {
            Some(p) => Some(host_port(&container, p)?),
            None => None,
        };
        wait_ready(&container, spec, host_port, cancel)?;
        Ok(Running { name: name.to_string(), container, host_port, port: spec.port, env: expose_env(spec, host_port) })
    }

    /// `docker run` the service, publishing its port on `port` (or a free one).
    fn create(&self, name: &str, spec: &ServiceConfig, port: Option<u16>) -> Result<()> {
        if spec.image.trim().is_empty() {
            bail!("service '{name}' has no image");
        }
        let env = resolve_env(spec)?;
        let host = match (spec.port, port) {
            (Some(_), Some(p)) => Some(p),
            (Some(_), None) => Some(free_port()?),
            (None, _) => None,
        };
        let args = run_args(&self.project, self.owner(spec), name, spec, &env, host);
        let args: Vec<&str> = args.iter().map(String::as_str).collect();
        docker(&args, PULL).with_context(|| format!("starting service '{name}' ({})", spec.image))?;
        Ok(())
    }

    /// Restart the container (data kept).
    pub fn restart(&self, name: &str, cancel: &AtomicBool) -> Result<Running> {
        let container = self.container(name)?;
        if inspect_running(&container)?.is_some() {
            docker(&["restart", &container], QUICK)?;
        }
        self.up_one(name, cancel)
    }

    /// Throw the container away and start a fresh one (all data gone), on the
    /// same host port so connection strings stay valid.
    pub fn reset(&self, name: &str, cancel: &AtomicBool) -> Result<Running> {
        let spec = self.spec(name)?;
        let container = self.container(name)?;
        let old_port = match (spec.port, inspect_running(&container)?) {
            (Some(p), Some(_)) => host_port(&container, p).ok(),
            _ => None,
        };
        let _ = docker(&["rm", "-f", "-v", &container], QUICK);
        self.create(name, spec, old_port)?;
        self.up_one(name, cancel)
    }

    /// The last `tail` lines the service printed.
    pub fn logs(&self, name: &str, tail: usize) -> Result<String> {
        let container = self.container(name)?;
        let out = docker_all(&["logs", "--tail", &tail.to_string(), &container], QUICK)?;
        Ok(out)
    }

    /// One line per service: running or not, and where.
    pub fn status(&self) -> String {
        let mut out = vec![];
        for (name, spec) in &self.services {
            let line = match self.container(name).and_then(|c| Ok((inspect_running(&c)?, c))) {
                Ok((Some(true), c)) => {
                    let port = spec.port.and_then(|p| host_port(&c, p).ok());
                    format!(
                        "- {name} ({}): running{}",
                        spec.image,
                        port.map(|p| format!(" on 127.0.0.1:{p}")).unwrap_or_default()
                    )
                }
                Ok((Some(false), _)) => format!("- {name} ({}): stopped", spec.image),
                Ok((None, _)) => format!("- {name} ({}): not created", spec.image),
                Err(e) => format!("- {name}: {e:#}"),
            };
            out.push(line);
        }
        out.join("\n")
    }
}

/// `dibber-<project>-<ticket>-<service>`, in the characters Docker allows.
pub fn container_name(project: &str, ticket: &str, service: &str) -> String {
    let clean = |s: &str| -> String {
        s.chars()
            .map(|c| {
                if c.is_ascii_alphanumeric() || c == '_' || c == '.' || c == '-' { c.to_ascii_lowercase() } else { '-' }
            })
            .collect()
    };
    format!("dibber-{}-{}-{}", clean(project), clean(ticket), clean(service))
}

/// The `docker run` arguments for a service.
pub fn run_args(
    project: &str,
    owner: &str,
    name: &str,
    spec: &ServiceConfig,
    env: &[(String, String)],
    host_port: Option<u16>,
) -> Vec<String> {
    let mut a: Vec<String> = vec!["run".into(), "-d".into(), "--name".into(), container_name(project, owner, name)];
    for (k, v) in [("dibber.project", project), ("dibber.ticket", owner), ("dibber.service", name)] {
        a.push("--label".into());
        a.push(format!("{k}={v}"));
    }
    if let (Some(container_port), Some(host)) = (spec.port, host_port) {
        a.push("-p".into());
        a.push(format!("127.0.0.1:{host}:{container_port}"));
    }
    for (k, v) in env {
        a.push("-e".into());
        a.push(format!("{k}={v}"));
    }
    a.extend(spec.args.iter().cloned());
    a.push(spec.image.clone());
    a.extend(spec.command.iter().cloned());
    a
}

/// The container's environment, with `$NAME` values read from yours.
fn resolve_env(spec: &ServiceConfig) -> Result<Vec<(String, String)>> {
    spec.env
        .iter()
        .map(|(k, v)| match v.strip_prefix('$') {
            Some(var) if !var.is_empty() => read_env(var)
                .map(|val| (k.clone(), val))
                .with_context(|| format!("service env {k} reads ${var}, which isn't set")),
            _ => Ok((k.clone(), v.clone())),
        })
        .collect()
}

/// `expose` with `{port}` filled in. `$NAME` values aren't expanded here:
/// they'd put secrets into every command's environment *and* the transcript
/// of anything that prints it, so expose what the app needs explicitly.
pub fn expose_env(spec: &ServiceConfig, host_port: Option<u16>) -> Vec<(String, String)> {
    let port = host_port.map(|p| p.to_string()).unwrap_or_default();
    spec.expose.iter().map(|(k, v)| (k.clone(), v.replace("{port}", &port))).collect()
}

/// The host port from `docker port` output, e.g. `127.0.0.1:54321`.
pub fn parse_port(out: &str) -> Option<u16> {
    out.lines().find_map(|l| l.trim().rsplit(':').next()?.parse().ok())
}

fn host_port(container: &str, port: u16) -> Result<u16> {
    let out = docker(&["port", container, &format!("{port}/tcp")], QUICK)?;
    parse_port(&out).with_context(|| format!("{container} publishes no host port for {port}"))
}

/// `Some(running?)`, or `None` when there's no such container.
fn inspect_running(container: &str) -> Result<Option<bool>> {
    match docker(&["inspect", "-f", "{{.State.Running}}", container], QUICK) {
        Ok(out) => Ok(Some(out.trim() == "true")),
        Err(DockerError::Failed(msg)) if msg.to_lowercase().contains("no such") => Ok(None),
        Err(e) => Err(e.into()),
    }
}

/// Poll until the service answers: its `ready` command succeeds inside the
/// container, or (without one) its port accepts a connection.
fn wait_ready(container: &str, spec: &ServiceConfig, port: Option<u16>, cancel: &AtomicBool) -> Result<()> {
    let start = Instant::now();
    let timeout = Duration::from_secs(spec.ready_timeout_secs.max(1));
    loop {
        let ready = if !spec.ready.trim().is_empty() {
            docker(&["exec", container, "sh", "-c", &spec.ready], QUICK).is_ok()
        } else if let Some(p) = port {
            TcpStream::connect_timeout(&SocketAddr::from(([127, 0, 0, 1], p)), Duration::from_secs(1)).is_ok()
        } else {
            true
        };
        if ready {
            return Ok(());
        }
        if inspect_running(container)? != Some(true) {
            let logs = docker_all(&["logs", "--tail", "30", container], QUICK).unwrap_or_default();
            bail!("service container {container} stopped while starting:\n{logs}");
        }
        if cancel.load(Ordering::Relaxed) {
            bail!("cancelled");
        }
        if start.elapsed() > timeout {
            let logs = docker_all(&["logs", "--tail", "30", container], QUICK).unwrap_or_default();
            bail!("service container {container} wasn't ready within {}s:\n{logs}", timeout.as_secs());
        }
        std::thread::sleep(Duration::from_millis(500));
    }
}

fn free_port() -> Result<u16> {
    Ok(TcpListener::bind("127.0.0.1:0")?.local_addr()?.port())
}

// ---------------------------------------------------------------------------
// Cleanup by label
// ---------------------------------------------------------------------------

/// A Dibber container of this project.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Labelled {
    pub container: String,
    pub ticket: String,
    pub service: String,
}

/// `docker ps` lines: `name<TAB>ticket<TAB>service`.
pub fn parse_list(out: &str) -> Vec<Labelled> {
    out.lines()
        .filter_map(|l| {
            let mut p = l.trim().split('\t');
            Some(Labelled {
                container: p.next().filter(|s| !s.is_empty())?.to_string(),
                ticket: p.next()?.to_string(),
                service: p.next().unwrap_or_default().to_string(),
            })
        })
        .collect()
}

/// Every Dibber container of `project`, running or not.
pub fn list(project: &str) -> Result<Vec<Labelled>> {
    let out = docker(
        &[
            "ps",
            "-a",
            "--filter",
            &format!("label=dibber.project={project}"),
            "--format",
            "{{.Names}}\t{{.Label \"dibber.ticket\"}}\t{{.Label \"dibber.service\"}}",
        ],
        QUICK,
    )?;
    Ok(parse_list(&out))
}

/// Remove the containers (and their anonymous volumes) of one ticket, or of
/// the project-wide services with `PROJECT_SCOPE`. Returns what was removed.
pub fn down(project: &str, ticket: &str) -> Result<Vec<String>> {
    sweep(project, |t| t != ticket)
}

/// Remove every container of `project` whose ticket `keep` says no to.
pub fn sweep(project: &str, keep: impl Fn(&str) -> bool) -> Result<Vec<String>> {
    let gone: Vec<String> = list(project)?.into_iter().filter(|c| !keep(&c.ticket)).map(|c| c.container).collect();
    if !gone.is_empty() {
        let mut args = vec!["rm", "-f", "-v"];
        args.extend(gone.iter().map(String::as_str));
        docker(&args, QUICK)?;
    }
    Ok(gone)
}

// ---------------------------------------------------------------------------
// The docker CLI
// ---------------------------------------------------------------------------

#[derive(Debug)]
enum DockerError {
    /// No `docker` on PATH.
    Missing,
    /// It ran and failed (stderr).
    Failed(String),
    TimedOut(Duration),
    Io(String),
}

impl std::fmt::Display for DockerError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Missing => write!(f, "docker isn't installed (not on PATH)"),
            Self::Failed(e) => write!(f, "{}", e.trim()),
            Self::TimedOut(d) => write!(f, "docker didn't answer within {}s", d.as_secs()),
            Self::Io(e) => write!(f, "{e}"),
        }
    }
}

impl std::error::Error for DockerError {}

/// `docker <args>` for the rest of the crate (the toolchain containers):
/// stdout on success, the reason otherwise. `long` allows pulls and builds.
pub(crate) fn docker_cli(args: &[&str], long: bool) -> Result<String> {
    let timeout = if long { BUILD } else { QUICK };
    docker(args, timeout).map_err(|e| anyhow::anyhow!("docker {}: {e}", args.first().unwrap_or(&"")))
}

/// Building a project's toolchain image can take a while (compilers, SDKs).
const BUILD: Duration = Duration::from_secs(30 * 60);

/// Run `docker <args>`; stdout on success.
fn docker(args: &[&str], timeout: Duration) -> std::result::Result<String, DockerError> {
    docker_output(args, timeout).map(|(out, _)| out)
}

/// stdout and stderr together (`docker logs` writes the service's stderr there).
fn docker_all(args: &[&str], timeout: Duration) -> std::result::Result<String, DockerError> {
    docker_output(args, timeout).map(|(out, err)| format!("{out}{err}"))
}

fn docker_output(args: &[&str], timeout: Duration) -> std::result::Result<(String, String), DockerError> {
    let child = crate::proc::command("docker")
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| {
            if e.kind() == std::io::ErrorKind::NotFound { DockerError::Missing } else { DockerError::Io(e.to_string()) }
        })?;
    // `wait_with_output` drains both pipes; a thread lets us give up on a hung daemon.
    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || {
        let _ = tx.send(child.wait_with_output());
    });
    let out = rx
        .recv_timeout(timeout)
        .map_err(|_| DockerError::TimedOut(timeout))?
        .map_err(|e| DockerError::Io(e.to_string()))?;
    let stdout = String::from_utf8_lossy(&out.stdout).into_owned();
    let stderr = String::from_utf8_lossy(&out.stderr).into_owned();
    if out.status.success() {
        Ok((stdout, stderr))
    } else {
        Err(DockerError::Failed(if stderr.trim().is_empty() { stdout } else { stderr }))
    }
}

fn first_line(s: &str) -> String {
    s.lines().find(|l| !l.trim().is_empty()).unwrap_or_default().trim().to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pg() -> ServiceConfig {
        ServiceConfig {
            image: "postgres:17".into(),
            port: Some(5432),
            env: [("POSTGRES_PASSWORD".to_string(), "pw".to_string())].into_iter().collect(),
            ready: "pg_isready -U postgres".into(),
            expose: [("DATABASE_URL".to_string(), "postgres://postgres:pw@127.0.0.1:{port}/postgres".to_string())]
                .into_iter()
                .collect(),
            ..ServiceConfig::default()
        }
    }

    #[test]
    fn config_parses_with_defaults() {
        let cfg: crate::config::ProjectConfig = toml::from_str(
            r#"
            [services.db]
            image = "postgres:17"
            port = 5432
            expose = { DATABASE_URL = "postgres://x@127.0.0.1:{port}/app" }
            "#,
        )
        .unwrap();
        let db = &cfg.services["db"];
        assert_eq!(db.port, Some(5432));
        assert_eq!(db.scope, ServiceScope::Ticket);
        assert_eq!(db.ready_timeout_secs, 90);
        assert!(crate::config::ProjectConfig::default().services.is_empty(), "no services unless declared");
    }

    #[test]
    fn container_names_are_docker_safe() {
        assert_eq!(container_name("My App", "T-012", "db"), "dibber-my-app-t-012-db");
    }

    #[test]
    fn run_args_label_publish_and_env() {
        let args = run_args("app", "T-1", "db", &pg(), &[("POSTGRES_PASSWORD".into(), "pw".into())], Some(54321));
        let s = args.join(" ");
        assert!(s.starts_with("run -d --name dibber-app-t-1-db"));
        assert!(s.contains("--label dibber.project=app --label dibber.ticket=T-1 --label dibber.service=db"));
        assert!(s.contains("-p 127.0.0.1:54321:5432"), "published on localhost only");
        assert!(s.contains("-e POSTGRES_PASSWORD=pw"));
        assert_eq!(args.last().unwrap(), "postgres:17");
    }

    #[test]
    fn expose_fills_the_port() {
        assert_eq!(
            expose_env(&pg(), Some(54321)),
            vec![("DATABASE_URL".to_string(), "postgres://postgres:pw@127.0.0.1:54321/postgres".to_string())]
        );
    }

    #[test]
    fn env_reads_dollar_names() {
        let mut spec = pg();
        spec.env.insert("SECRET".into(), "$DIBBER_TEST_SURELY_UNSET_VAR".into());
        assert!(resolve_env(&spec).unwrap_err().to_string().contains("isn't set"));
    }

    #[test]
    fn parses_docker_port_and_ps() {
        assert_eq!(parse_port("127.0.0.1:54321\n"), Some(54321));
        assert_eq!(parse_port("0.0.0.0:5000\n[::]:5000\n"), Some(5000));
        assert_eq!(parse_port(""), None);
        let l = parse_list("dibber-a-t-1-db\tT-1\tdb\ndibber-a-project-redis\tproject\tredis\n\n");
        assert_eq!(l.len(), 2);
        assert_eq!(
            l[1],
            Labelled { container: "dibber-a-project-redis".into(), ticket: "project".into(), service: "redis".into() }
        );
    }

    #[test]
    fn plan_scopes() {
        let mut services = BTreeMap::new();
        services.insert("db".to_string(), pg());
        services.insert("cache".to_string(), ServiceConfig { scope: ServiceScope::Project, ..pg() });
        let plan = Plan::new("app", "T-7", &services).unwrap();
        assert_eq!(plan.container("db").unwrap(), "dibber-app-t-7-db");
        assert_eq!(plan.container("cache").unwrap(), "dibber-app-project-cache");
        assert!(plan.container("nope").is_err());
        assert!(Plan::new("app", "T-7", &BTreeMap::new()).is_none());
    }

    /// Real Docker: `DIBBER_DOCKER_TESTS=1 cargo test -p dibber-core services -- --ignored`.
    #[test]
    #[ignore]
    fn real_postgres_up_and_down() {
        if std::env::var("DIBBER_DOCKER_TESTS").is_err() {
            return;
        }
        let mut services = BTreeMap::new();
        services.insert("db".to_string(), ServiceConfig { image: "postgres:alpine".into(), ..pg() });
        let project = format!("test{}", std::process::id());
        let plan = Plan::new(&project, "T-1", &services).unwrap();
        let cancel = AtomicBool::new(false);
        let up = plan.up(&cancel).unwrap();
        assert!(up[0].env[0].1.contains("127.0.0.1:"));
        assert_eq!(plan.up(&cancel).unwrap(), up, "reused, same port");
        assert_eq!(plan.reset("db", &cancel).unwrap().host_port, up[0].host_port, "reset keeps the port");
        assert_eq!(down(&project, "T-1").unwrap().len(), 1);
        assert!(list(&project).unwrap().is_empty());
    }
}
