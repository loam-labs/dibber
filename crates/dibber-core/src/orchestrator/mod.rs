//! The orchestrator: one thread that owns a project's board.
//!
//! ```text
//!   UI ──Command──▶ ┌──────────────┐ ──Event──▶ UI
//!                   │ orchestrator │
//!  workers ─result─▶│ (owns Board, │──spawn──▶ worker threads (agent::run)
//!                   │  git, files) │
//!                   └──────────────┘
//! ```
//!
//! Rules that keep parallel work safe:
//! - Only this thread writes tickets, metrics, and git (single writer).
//! - Workers get owned copies of everything they need and send back an
//!   `Outcome`; they never touch the board.
//! - A ticket is claimed (status flipped to a "running" state and saved)
//!   *before* its worker starts, so it can never be picked up twice.
//! - Each code ticket gets its own git worktree and branch.
//!
//! `max_parallel` in project.toml (Settings > This project) sets how many
//! agents run at once. Merges stay one at a time on this thread. In local
//! mode, a branch whose base gained code since it forked is first brought up
//! to date in its worktree and re-checked (on a helper thread, `Input::Checked`):
//! two changes can merge cleanly and still break each other. A branch that
//! doesn't merge goes back to the coder as open item `M1`, and to the human
//! after `max_merge_attempts`.
//!
//! Ceremonies (`ceremonies.rs`) are worker runs too, keyed `ceremony:<name>`
//! in `running`. They only get slots no ticket wanted, and they only ever
//! create backlog proposals.
//!
//! A request whose last ticket is done goes to `acceptance`, and the scheduler
//! starts a walkthrough for it (keyed by the request's id in `running`, one at a
//! time, in the detached `_walkthrough` worktree of the merged base): it walks the
//! request's scenarios and writes the Walkthrough card; you accept or reply.
//!
//! Merging is either local (`git merge --no-ff` into the base branch) or a
//! GitHub pull request: the branch is pushed, a PR is opened, and the ticket
//! waits in `merging` while this thread checks the PR every
//! `[github] poll_secs` (or when the UI asks for a refresh). Which one, and
//! whether code work can run at all yet, is decided by `setup::detect`.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{Receiver, RecvTimeoutError, Sender, channel};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use chrono::Utc;

use crate::agent::{self, AgentEvent, RunInput};
use crate::assumptions;
use crate::autonomy::{self, Gate};
use crate::board::{Board, slug};
use crate::ceremonies::{self, Ceremony, CeremonyInfo, LastRun};
use crate::command_times::CommandTimes;
use crate::config::{DIBBER_DIR, GlobalConfig, MergeMode, ProjectConfig, dibber_home, init_project};
use crate::decisions;
use crate::digest;
use crate::docs;
use crate::escalation::{Choice, Escalation};
use crate::events::{AppState, AppStatus, Command, Event, ModelDown, TrunkRed};
use crate::forecast::{self, Record};
use crate::git;
use crate::github::{Checks, CodeHost, GhCli, NewPr, PrState};
use crate::llm::openai::OpenAiCompat;
use crate::llm::{ModelError, ModelErrorKind, ModelServer, Provider, Usage};
use crate::metrics::{self, Transition};
use crate::onboarding;
use crate::priority;
use crate::product;
use crate::retro;
use crate::roles;
use crate::services;
use crate::setup::{self, GitSetup};
use crate::shots;
use crate::skillsmith;
use crate::tdd;
use crate::ticket::{Approval, Kind, LeadKind, LeadStatus, Priority, PriorityClass, Status, Ticket, sections};
use crate::tools::ToolCtx;
use crate::trust;
use crate::walkthrough;
use crate::workflow::{self, Effect, HumanAction, Outcome, Role, Rules, TicketDraft};

mod acceptance;
mod approvals;
mod archiving;
mod art;
mod ceremony_runs;
mod chat;
mod commands;
mod effects;
mod helpers;
mod landing;
mod lifecycle;
mod merging;
mod model_health;
mod run_fix;
mod setup_card;
mod shared_board;
#[cfg(test)]
mod tests;
mod trunk;
mod workers;

pub use self::art::AssetSource;
use self::helpers::*;
use self::workers::{Job, Transcript};

/// What a run asks the provider factory for.
#[derive(Clone, Debug, PartialEq)]
pub enum ModelPick {
    /// An explicit tier (e.g. a ceremony's own tier).
    Tier(String),
    /// Whatever this role runs on; `ticket_tier` is the ticket's own tier, if set.
    Role { role: Role, ticket_tier: Option<String> },
}

/// Builds a model client. Swappable so tests can use scripted models.
pub type ProviderFactory = Arc<dyn Fn(&ModelPick) -> Result<Box<dyn Provider>> + Send + Sync>;

/// Everything an orchestrator needs to start: the repo, settings, model factory and code host.
pub struct OrchestratorConfig {
    pub repo: PathBuf,
    pub project: ProjectConfig,
    /// Where ticket worktrees live (outside the repo so tools don't see copies).
    pub worktrees_dir: PathBuf,
    pub providers: ProviderFactory,
    /// Where pull requests are opened (`merge = "github_pr"`). Swappable for tests.
    pub code_host: Arc<dyn CodeHost>,
    /// True when built by `from_disk`, so `ReloadConfig` can rebuild it.
    pub reloadable: bool,
    /// Env var names holding API keys (the providers' `api_key_env`): removed
    /// from the environment of agents' commands, see `envscrub.rs`.
    pub secret_vars: std::collections::BTreeSet<String>,
    /// Start the one-time setup run by itself in a project nobody has set up
    /// (see `onboarding.rs`). True when built by `from_disk`; tests that
    /// script the model turn it off so the run doesn't take their replies.
    pub onboard: bool,
    /// Who makes images (`[assets]` in the global config). None = nobody:
    /// no images are planned.
    pub assets: Option<AssetSource>,
}

impl OrchestratorConfig {
    /// Real config: `~/.dibber/config.toml` + `<repo>/.dibber/project.toml`.
    /// A folder that no longer exists is an error, never recreated: the
    /// user deleted or moved the project.
    pub fn from_disk(repo: &Path) -> Result<Self> {
        ensure_exists(repo)?;
        if !ProjectConfig::path(repo).exists() {
            init_project(repo)?;
        }
        let project = ProjectConfig::load(repo)?;
        let global = GlobalConfig::load_or_init()?;
        let name = repo.file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_default();
        let p = project.clone();
        let secret_vars = global.secret_env_names();
        Ok(Self {
            secret_vars,
            onboard: true,
            assets: AssetSource::from_config(&global),
            repo: repo.to_path_buf(),
            worktrees_dir: dibber_home().join("worktrees").join(slug(&name)),
            providers: Arc::new(move |pick| {
                let model = match pick {
                    ModelPick::Tier(tier) => global.resolve_tier(tier, Some(&p))?,
                    ModelPick::Role { role, ticket_tier } => {
                        global.resolve_for_role(*role, ticket_tier.as_deref(), Some(&p))?
                    }
                };
                Ok(Box::new(OpenAiCompat::new(model)) as Box<dyn Provider>)
            }),
            code_host: Arc::new(GhCli),
            project,
            reloadable: true,
        })
    }
}

/// The project's folder must exist: opening a project never creates it.
pub fn ensure_exists(repo: &Path) -> Result<()> {
    if !repo.is_dir() {
        anyhow::bail!(ProjectMissing(repo.to_path_buf()));
    }
    Ok(())
}

/// The project's folder is gone (deleted or moved).
#[derive(Debug)]
pub struct ProjectMissing(pub PathBuf);

impl std::fmt::Display for ProjectMissing {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "the folder {} no longer exists", self.0.display())
    }
}

impl std::error::Error for ProjectMissing {}

/// Marker file: present while the project is paused (so pausing survives restarts).
fn paused_marker(repo: &Path) -> PathBuf {
    repo.join(DIBBER_DIR).join("paused")
}

/// The UI's side of the channel.
#[derive(Clone)]
pub struct Handle {
    tx: Sender<Input>,
}

impl Handle {
    /// Send a command to the orchestrator; it is dropped if the orchestrator has stopped.
    pub fn send(&self, c: Command) {
        let _ = self.tx.send(Input::Command(c));
    }
}

/// Start the orchestrator thread for one project.
///
/// Fails if another Dibber already has this project open: two orchestrators
/// on one board would break the single-writer rule. The lock is an OS file
/// lock, so it is released automatically even if the app crashes.
pub fn spawn(cfg: OrchestratorConfig) -> Result<(Handle, Receiver<Event>, JoinHandle<()>)> {
    ensure_exists(&cfg.repo)?;
    let lock_path = cfg.repo.join(DIBBER_DIR).join("lock");
    std::fs::create_dir_all(lock_path.parent().unwrap())?;
    let lock = std::fs::File::create(&lock_path)?;
    if lock.try_lock().is_err() {
        anyhow::bail!("this project is already open in another Dibber window");
    }
    crate::config::ensure_ignored(
        &cfg.repo,
        &["runs/", "paused", "lock", "ceremonies-state.json", "shots/", "digests/", "assets/"],
    )?;
    let board = Board::load(&cfg.repo)?;
    let ceremony_defs = ceremonies::load(&cfg.repo)?;
    let ceremony_runs = ceremonies::load_state(&cfg.repo);
    let (tx, inbox) = channel();
    let (events, events_rx) = channel();
    let handle = Handle { tx: tx.clone() };
    let repo_for_pause = cfg.repo.clone();
    let thread = std::thread::Builder::new().name("dibber-orchestrator".into()).spawn(move || {
        let mut o = Orchestrator {
            rules: cfg.project.rules(),
            cfg,
            board,
            events,
            tx,
            running: HashMap::new(),
            paused: paused_marker(&repo_for_pause).exists(),
            warned_branch: false,
            board_pending: vec![],
            board_dirty_since: None,
            next_pr_poll: Instant::now(),
            stuck_worktrees: vec![],
            next_stuck_retry: None,
            next_sweep: Instant::now() + SWEEP_EVERY,
            pr_poll_failing: false,
            next_run: 0,
            forecast_dirty: true,
            digest_day: None,
            ceremonies: ceremony_defs,
            ceremony_runs,
            updated: HashSet::new(),
            checking: HashSet::new(),
            guide_formatted: HashSet::new(),
            command_times: Arc::new(CommandTimes::default()),
            app: None,
            app_state: AppState::Stopped,
            model_down: None,
            model_server: None,
            next_model_check: Instant::now(),
            probing: false,
            trunk_running: false,
            trunk_next: None,
            trunk_verifying: None,
            trunk_banner: None,
            trunk_retry: false,
            held: HashSet::new(),
            blocked: BTreeMap::new(),
            next_blocked_retry: None,
            blocked_banner: None,
            ci_reported: HashMap::new(),
            onboarding_busy: false,
            setup_fp: None,
            onboard_run: None,
            onboard_failures: vec![],
            onboard_next: None,
            next_setup_check: None,
            asking: None,
            queued_ask: None,
            queued_chats: vec![],
            not_isolated: None,
            foreign_tickets: 0,
            walkthrough_base: HashMap::new(),
            images_hold: None,
            pass_thread: None,
            setup: GitSetup {
                code_ready: false,
                merge: MergeMode::Local,
                summary: "Checking git...".into(),
                issues: vec![],
            },
        };
        o.run(inbox);
        drop(lock); // released when the orchestrator stops
    })?;
    Ok((handle, events_rx, thread))
}

// ---------------------------------------------------------------------------

enum Input {
    Command(Command),
    /// From the worker thread of run number `run` (see `Running::run`).
    Worker {
        ticket: String,
        run: u64,
        msg: WorkerMsg,
    },
    /// The checks ran on a branch Dibber brought up to date with the base
    /// (see `update_branch`): all passed, and the report.
    Checked {
        ticket: String,
        passed: bool,
        report: String,
    },
    /// The project's formatter ran on a branch with an art guide Dibber wrote.
    Formatted {
        ticket: String,
    },
    /// The checks ran on the base branch at `commit`, after `after` merged.
    TrunkChecked {
        after: String,
        commit: String,
        passed: bool,
        report: String,
    },
    /// A helper thread's problem, shown to the human as an error.
    Notice(String),
    /// A pass stopped because another program uses the chat model: why.
    ImagesLater(String),
    /// The project chat's run ended (`ask.rs`).
    Answered(crate::ask::Reply),
    /// The project chat's run is reading something.
    Asking(String),
    /// A run whose tree has a dev container: why it ran on this machine
    /// instead (`Some`), or that it ran in the container (`None`).
    Isolation(Option<String>),
    /// The Run button's app thread: how it's doing.
    App(AppState),
    /// Run on the base branch couldn't start the app, or found it at another
    /// address than configured: work for the agents (`run_fix.rs`).
    RunBroke(String),
    /// A run ended because the model server is in trouble (sent just before its `Done`).
    ModelDown {
        down: ModelDown,
        server: Option<ModelServer>,
    },
    /// A helper thread probed the model server: `Err` says why it still isn't usable.
    ModelChecked {
        result: Result<(), String>,
        manual: bool,
    },
    /// A helper thread ran the commands the setup run proposed (see `onboarding.rs`).
    SetupVerified {
        draft: Box<onboarding::SetupDraft>,
        ran: Vec<onboarding::Ran>,
        model: String,
        usage: Usage,
    },
}

enum WorkerMsg {
    Event(AgentEvent),
    Done { outcome: Box<Outcome>, usage: Usage, model: String },
}

struct Running {
    role: Role,
    cancel: Arc<AtomicBool>,
    /// The human pressed stop (vs. app shutdown).
    by_user: bool,
    /// Numbers runs, so a late message from an abandoned worker is ignored.
    run: u64,
    /// When the worker last said anything (an event of any kind).
    last_seen: Instant,
    /// When it started.
    started: Instant,
    /// What it was doing then, for the human if it stalls.
    doing: String,
    /// Set by the watchdog: why it stopped this run, and when.
    stalled: Option<(String, Instant)>,
    /// An escalation chat reply (the ticket stays in Needs human), not ticket work.
    chat: bool,
    /// The run got its wrap-up or last-turn note: an escalation now is
    /// usually "I ran out of turns", not a question for you.
    near_budget: bool,
}

impl Running {
    fn new(role: Role, cancel: Arc<AtomicBool>, run: u64) -> Self {
        Self {
            role,
            cancel,
            by_user: false,
            run,
            last_seen: Instant::now(),
            started: Instant::now(),
            doing: "starting".into(),
            stalled: None,
            chat: false,
            near_budget: false,
        }
    }

    /// A sign of life from the worker.
    fn saw(&mut self, e: &AgentEvent) {
        self.last_seen = Instant::now();
        match e {
            AgentEvent::ToolCall { name, arguments } => {
                let args: String = arguments.chars().take(120).collect();
                self.doing = format!("running {name} {args}");
            }
            AgentEvent::Turn { .. } | AgentEvent::ToolOutput { .. } => self.doing = "waiting for the model".into(),
            AgentEvent::Harness { kind: agent::Harness::Budget, note } => {
                // "turn 57 of 60"
                let mut nums = note.split(|c: char| !c.is_ascii_digit()).filter_map(|n| n.parse::<u32>().ok());
                if let (Some(turn), Some(max)) = (nums.next(), nums.next()) {
                    self.near_budget |= turn + agent::WRAP_UP_TURNS >= max;
                }
            }
            _ => {}
        }
    }
}

struct Orchestrator {
    cfg: OrchestratorConfig,
    rules: Rules,
    board: Board,
    events: Sender<Event>,
    /// For handing to workers.
    tx: Sender<Input>,
    running: HashMap<String, Running>,
    paused: bool,
    warned_branch: bool,
    /// Routine board changes saved but not committed yet, one line each
    /// (`T-004 todo -> in_progress`). The next board commit lists them.
    board_pending: Vec<String>,
    /// When the oldest of those was saved.
    board_dirty_since: Option<Instant>,
    /// When to next check open pull requests.
    next_pr_poll: Instant,
    /// Merged tickets whose worktree is still locked (id, branch), retried at `next_stuck_retry`.
    stuck_worktrees: Vec<(String, String)>,
    next_stuck_retry: Option<Instant>,
    /// When `sweep_services` runs again (startup runs it too).
    next_sweep: Instant,
    /// The last PR check failed (offline, gh logged out); said so once already.
    pr_poll_failing: bool,
    /// Number for the next run (see `Running::run`).
    next_run: u64,
    /// Is git usable, and do merges go local or to PRs (see `setup.rs`).
    setup: GitSetup,
    /// A ticket moved since the last forecast.
    forecast_dirty: bool,
    /// The local day whose previous day's digest has been written.
    digest_day: Option<chrono::NaiveDate>,
    /// Ceremony definitions (`.dibber/ceremonies.toml`) and their last runs.
    ceremonies: std::collections::BTreeMap<String, Ceremony>,
    ceremony_runs: std::collections::BTreeMap<String, LastRun>,
    /// Merging tickets whose branch Dibber already brought up to date with
    /// the base this attempt: another conflict goes to the coder.
    updated: HashSet<String>,
    /// Merging tickets whose checks run on a helper thread right now.
    checking: HashSet<String>,
    /// Image tickets whose art guide went through the project's formatter.
    guide_formatted: HashSet<String>,
    /// How long commands usually take here; re-read when a run ends.
    command_times: Arc<CommandTimes>,
    /// The Run button's app: set this to stop it (its thread owns the server).
    app: Option<Arc<AtomicBool>>,
    app_state: AppState,
    /// Set while the model server is down: no new runs start, and it is
    /// rechecked every `MODEL_RECHECK` (or on `CheckModel`).
    model_down: Option<ModelDown>,
    /// How to probe it (None for models that can't be: nothing to wait for).
    model_server: Option<ModelServer>,
    next_model_check: Instant,
    /// A probe is running on a helper thread.
    probing: bool,
    /// The checks run on the base branch on a helper thread right now.
    trunk_running: bool,
    /// Another merge landed meanwhile: check again afterwards (once, at the newest base).
    trunk_next: Option<String>,
    /// The trunk-fix ticket that just merged; its check hasn't answered yet,
    /// so merges keep waiting (the ticket itself is already done).
    trunk_verifying: Option<String>,
    /// What the app was last told about the hold.
    trunk_banner: Option<TrunkRed>,
    /// The hold just lifted: merges that waited for it try again.
    trunk_retry: bool,
    /// Merging tickets already told they wait for the trunk.
    held: HashSet<String>,
    /// Local merges waiting for your checkout, and why (`MergeStep::Blocked`).
    /// Tried again every `BLOCKED_RETRY` until the way is clear.
    blocked: BTreeMap<String, String>,
    next_blocked_retry: Option<Instant>,
    /// What the app was last told about them.
    blocked_banner: Option<String>,
    /// PR mode: the failed checks (their links) last sent to the coder, per
    /// ticket, so the same failure isn't sent twice.
    ci_reported: HashMap<String, String>,
    /// The setup run proposed something and its commands are being run on a
    /// helper thread: the card comes when they are done.
    onboarding_busy: bool,
    /// The base branch's setup fingerprint, and when it was read (re-read
    /// every few minutes, and right after a merge).
    setup_fp: Option<(Instant, onboarding::Fingerprint)>,
    /// The running setup run: why it started and the base it looked at
    /// (recorded when it ends, so a base that changed meanwhile runs again).
    onboard_run: Option<(onboarding::Why, onboarding::Fingerprint)>,
    /// How the setup runs in a row failed; cleared when one succeeds.
    onboard_failures: Vec<String>,
    /// A failed setup run is retried no earlier than this.
    onboard_next: Option<Instant>,
    /// Git setup has something to fix: look again at this time.
    next_setup_check: Option<Instant>,
    /// The project chat's run, while one is going: stop it with this.
    asking: Option<Arc<AtomicBool>>,
    /// A project-chat question asked while the model server was down; it is
    /// answered when the server is back.
    queued_ask: Option<(String, Vec<crate::ask::Turn>)>,
    /// Tickets whose escalation chat got a message while the server was down.
    queued_chats: Vec<String>,
    /// The last run that should have used the dev container ran here instead: why.
    not_isolated: Option<String>,
    /// Tickets on the remote's board that aren't on ours, last we looked
    /// (`shared_board.rs`): say so when the number grows.
    foreign_tickets: usize,
    /// Running walkthroughs: the base branch and commit each one walks (for its card).
    walkthrough_base: HashMap<String, (String, String)>,
    /// No pass before this: another program uses the chat model (`art.rs`).
    images_hold: Option<Instant>,
    /// The last pass. It outlives its tickets: it still brings the chat model back.
    pass_thread: Option<JoinHandle<()>>,
}

/// How a chat message sent while the model server is down is shown.
const QUEUED: &str = "queued until the model server is back";

/// How often to look at a model server that is down.
const MODEL_RECHECK: Duration = Duration::from_secs(60);

/// Folder name (under the worktrees dir) and services id of the base branch's check.
const TRUNK: &str = "_trunk";

/// Folder (under the worktrees dir) and services id of the walkthrough's checkout
/// of the merged base. One walkthrough at a time shares it.
const WALKTHROUGH: &str = "_walkthrough";

/// `running` key of a ceremony run.
const CEREMONY: &str = "ceremony:";

/// `running` key of the setup run, and the folder (under the worktrees dir)
/// where Dibber verifies what it proposes.
const ONBOARD: &str = "onboarding";
const ONBOARD_TREE: &str = "_onboard";
/// How often git setup with something to fix is looked at again.
const SETUP_RECHECK: Duration = Duration::from_secs(60);
/// How long the base branch's setup fingerprint is trusted before it is read again.
const SETUP_FP_TTL: Duration = Duration::from_secs(5 * 60);

/// The `dibber.ticket` label of the services the Run button starts for the base branch.
const APP_OWNER: &str = "run";
/// Folder (under the worktrees dir) where the Run button runs the base branch.
const RUN_TREE: &str = "_run";

/// How often to look at clock-triggered ceremonies (daily, weekly, interval).
const CLOCK_TICK: Duration = Duration::from_secs(60);
/// How often a merged ticket's locked worktree is removed again.
const STUCK_RETRY: Duration = Duration::from_secs(30);
/// How often a merge waiting for your checkout looks again.
const BLOCKED_RETRY: Duration = Duration::from_secs(10);
/// How often leftover Docker resources (containers, networks, volumes, images) are swept
/// besides at startup, for a machine that never restarts Dibber.
const SWEEP_EVERY: Duration = Duration::from_secs(6 * 3600);

/// Routine board changes wait at most this long for a milestone to commit them.
const BOARD_FLUSH_AFTER: Duration = Duration::from_secs(10 * 60);

/// Turn budget of an escalation chat reply: a few looks, then an answer.
const CHAT_TURNS: u32 = 10;

/// After the watchdog stops a silent run, how long to wait for it to report
/// back before giving up on its thread.
const ABANDON_AFTER: Duration = Duration::from_secs(60);

/// What bringing the base into a conflicting branch did.
enum Update {
    /// Merged cleanly and there are no checks: try merging again now.
    Retry,
    /// Merged cleanly; the checks run on a helper thread.
    Checking,
    /// Back to the coder with this note.
    Conflict(String),
}

/// Where a ticket in `merging` stands after one merge attempt or PR check.
enum MergeStep {
    Merged(String),
    /// Back to the coder with this note.
    Conflict(String),
    /// PR mode: CI failed. Back to the coder like a conflict, but Dibber can't fix it by merging the base.
    CiFailed(String),
    /// A PR is open; check again later.
    Waiting,
    /// The PR was closed without merging; the human decides.
    Closed(String),
    /// Local mode: your checkout is in the way (edits the merge would
    /// overwrite, another branch). The ticket waits in `merging` and Dibber
    /// tries again by itself; nothing for an agent or a click to do.
    Blocked(String),
}

impl Orchestrator {
    /// Tools' context for a run (or checks) in `root`, with this project's
    /// shell, preview and command timings.
    /// With `ticket`, commands also get that ticket's Docker services
    /// (started by the worker, see `ToolCtx::start_services`).
    fn tool_ctx(&self, root: PathBuf, ticket: Option<&str>) -> ToolCtx {
        let project = &self.cfg.project;
        let mut ctx = ToolCtx::new(root, project.shell_prefix());
        ctx.base_env = self.base_env();
        ctx.services =
            ticket.and_then(|id| services::Plan::new(&self.project_slug(), id, &project.services)).map(Arc::new);
        ctx.preview = project.preview.clone();
        ctx.egress = project.egress.enabled.then(|| project.egress.allow.clone());
        ctx.volume = project.toolchain.volume();
        // The tree's own devcontainer.json (its branch may add or change one):
        // `start_services` brings the container up. Named after the ticket,
        // or the tree (`_trunk`, `_walkthrough`, `_onboard`), or `main` for your checkout.
        let owner = match ticket {
            Some(id) => id.to_string(),
            None if ctx.root == self.cfg.repo => "main".to_string(),
            None => ctx.root.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_else(|| "main".into()),
        };
        ctx.find_toolchain(&self.project_slug(), &owner);
        ctx.command_check_in = Duration::from_secs(project.command_check_in_secs.max(1));
        ctx.command_times = self.command_times.clone();
        ctx.web = Arc::new(crate::web::WebRun::new(&project.web, &project.preview.browser));
        ctx.lsp = Arc::new(crate::tools::lsp::Lsp::new(&project.lsp));
        // The goals in product.md, so a proposal citing a made-up one is refused.
        ctx.goals = product::load(&self.cfg.repo).map(|p| p.goal_ids()).unwrap_or_default();
        ctx
    }

    /// Dibber's environment without secrets: what agents' commands, checks
    /// and the app start from (the provider keys, known credential names and
    /// look-alikes are removed; the project's `[env] pass` keeps some).
    fn base_env(&self) -> Arc<Vec<(String, String)>> {
        let policy = crate::envscrub::EnvPolicy::new(&self.cfg.secret_vars, &self.cfg.project.env.pass);
        Arc::new(crate::envscrub::scrubbed(crate::envscrub::current(), &policy))
    }

    fn emit_app(&mut self, state: AppState) {
        self.app_state = state.clone();
        self.emit(Event::App(AppStatus { runnable: self.cfg.project.preview.configured(), state }));
    }

    /// The Run button: start the app (and its services) on a thread that
    /// owns the server until `StopApp`. Without `ticket`, the base branch in
    /// a checkout of its own (`_run`, reused so installed dependencies stay),
    /// with services of its own (`dibber.ticket=run`): its setup installs
    /// things, and your checkout is yours. With one, that ticket's worktree
    /// and services.
    fn run_app(&mut self, ticket: Option<&str>) -> Result<()> {
        if self.app.is_some() {
            anyhow::bail!("the app is already running; stop it first");
        }
        let project = &self.cfg.project;
        if !project.preview.configured() {
            anyhow::bail!(
                "this project has no entry point yet: the setup run proposes one when the code has something to run"
            );
        }
        let (root, owner, what) = match ticket {
            Some(id) => {
                let wt = self.worktree_path(id);
                if !wt.is_dir() {
                    anyhow::bail!("{id} has no branch checked out to run");
                }
                (wt, id.to_string(), format!("{id}'s branch"))
            }
            None => {
                let wt = self.cfg.worktrees_dir.join(RUN_TREE);
                let commit = git::detached_worktree(&self.cfg.repo, &wt, &self.base_ref())
                    .context("couldn't check out the base branch to run it")?;
                (wt, APP_OWNER.to_string(), format!("{} at {commit}", project.base_branch))
            }
        };
        let plan = services::Plan::new(&self.project_slug(), &owner, &project.services);
        // The branch's own dev container, if it defines one (a ticket's is reused).
        let toolchain = crate::toolchain::Plan {
            repo: root.clone(),
            project: self.project_slug(),
            owner: owner.clone(),
            worktree: root.clone(),
            egress: project.egress.enabled.then(|| project.egress.allow.clone()),
            volume: project.toolchain.volume(),
        };
        let (preview, shell, tx) = (project.preview.clone(), project.shell_prefix(), self.tx.clone());
        // A ticket's branch that won't start is that ticket's business; the base's is a fix ticket.
        let trunk = ticket.is_none();
        let base_env = self.base_env();
        // How to sign in and where to start, from the branch's own README.
        let try_it = crate::docs::try_it(&root).unwrap_or_default();
        let stop = Arc::new(AtomicBool::new(false));
        self.app = Some(stop.clone());
        self.emit_app(AppState::Starting { what: what.clone() });
        std::thread::Builder::new().name("dibber-app".into()).spawn(move || {
            let end = (|| -> Result<()> {
                let up = match &plan {
                    Some(p) => p.up(&stop)?,
                    None => vec![],
                };
                let env: Vec<(String, String)> = up.iter().flat_map(|r| r.env.clone()).collect();
                // Without Docker (or with a definition Dibber can't run) it runs here, as before.
                let tc = crate::toolchain::up(&toolchain, &up, &stop).ok().flatten().map(Arc::new);
                let server =
                    crate::browser::Preview::start(&preview, &root, &shell, &base_env, &env, tc.as_ref(), &stop)?
                        .context("no entry point configured")?;
                if let Some(configured) = &server.moved_from
                    && trunk
                {
                    let _ = tx.send(Input::RunBroke(format!(
                        "The app didn't answer at {configured} (the port Dibber gave it) but at {}, the address \
                         it printed itself: the start command ignores the port.",
                        server.url
                    )));
                }
                let _ = tx.send(Input::App(AppState::Running { what, url: server.url.clone(), try_it }));
                while !stop.load(Ordering::Relaxed) {
                    std::thread::sleep(Duration::from_millis(300));
                }
                drop(server); // stops the dev server and its children
                Ok(())
            })();
            // The trunk run's services are its own; a ticket's stay for its agents.
            if let Some(p) = plan.filter(|p| p.ticket == APP_OWNER) {
                let _ = services::down(&p.project, APP_OWNER);
            }
            if toolchain.owner == APP_OWNER {
                crate::toolchain::down(&toolchain.project, APP_OWNER);
            }
            let state = match end {
                Err(e) if !stop.load(Ordering::Relaxed) => {
                    if trunk {
                        let _ = tx.send(Input::RunBroke(format!("{e:#}")));
                    }
                    AppState::Failed(format!("{e:#}"))
                }
                _ => AppState::Stopped,
            };
            let _ = tx.send(Input::App(state));
        })?;
        Ok(())
    }

    /// The project's name in worktree folders and Docker container labels.
    fn project_slug(&self) -> String {
        self.cfg.worktrees_dir.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default()
    }

    /// Remove a finished ticket's service containers, off the orchestrator
    /// thread (Docker can be slow). Failures only warn: `sweep_services`
    /// tries again at the next start.
    fn services_down(&self, id: &str) {
        let services = !self.cfg.project.services.is_empty();
        let (project, id, tx) = (self.project_slug(), id.to_string(), self.tx.clone());
        let _ = std::thread::Builder::new().name(format!("dibber-{id}-services")).spawn(move || {
            if services && let Err(e) = services::down(&project, &id) {
                let _ = tx.send(Input::Notice(format!("Couldn't remove {id}'s service containers: {e:#}")));
            }
            // Its dev container, if a run made one (a branch can add a devcontainer.json
            // the base doesn't have, so don't judge by the base). Nothing there is fine.
            crate::toolchain::down(&project, &id);
        });
    }

    /// At startup and every few hours: remove service containers of tickets
    /// that are finished or gone (a teardown that failed, Dibber closed
    /// mid-way), the shared `scope = "project"` ones from last time, and the
    /// images and build cache Dibber made that nothing uses any more.
    fn sweep_services(&mut self) {
        self.next_sweep = Instant::now() + SWEEP_EVERY;
        if self.cfg.project.services.is_empty() && crate::devcontainer::find(&self.cfg.repo).is_none() {
            return;
        }
        let keep: HashSet<String> = self
            .board
            .all()
            .filter(|t| !matches!(t.meta.status, Status::Done | Status::Dismissed))
            .map(|t| t.id().to_string())
            .collect();
        let (project, tx, repo) = (self.project_slug(), self.tx.clone(), self.cfg.repo.clone());
        let _ = std::thread::Builder::new().name("dibber-services-sweep".into()).spawn(move || {
            if services::docker_status().is_err() {
                return; // the setup banner says so
            }
            // Service and dev containers alike (both carry `dibber.ticket`), then the networks.
            if let Err(e) = services::sweep(&project, |t| keep.contains(t)) {
                let _ = tx.send(Input::Notice(format!("Couldn't clean up old service containers: {e:#}")));
            }
            crate::toolchain::sweep_networks(&project, |t| keep.contains(t));
            crate::toolchain::sweep_volumes(&project, |t| keep.contains(t));
            // Images of old definitions, old egress proxies, and the build cache.
            crate::toolchain::sweep_unused_images(&project, &repo);
        });
    }

    fn refresh_command_times(&mut self) {
        self.command_times = Arc::new(CommandTimes::load(&self.cfg.repo.join(DIBBER_DIR).join("runs")));
    }

    fn run(&mut self, inbox: Receiver<Input>) {
        self.check_setup();
        self.refresh_command_times();
        self.recover();
        self.archive_finished();
        self.emit(Event::Snapshot(self.board.all().cloned().collect()));
        self.emit(Event::Paused(self.paused));
        self.emit_ceremonies();
        self.emit_app(AppState::Stopped);
        self.check_model_configured();
        self.sync_trunk();

        'main: loop {
            // Whatever queued up while the last step blocked (a merge, a push,
            // a fetch) is handled first, so the watchdog judges each run by
            // its latest events, not by how long the orchestrator was busy.
            while let Ok(input) = inbox.try_recv() {
                if !self.handle(input, &inbox) {
                    break 'main;
                }
            }
            self.watchdog();
            self.model_tick();
            if self.next_setup_check.is_some_and(|t| Instant::now() >= t) {
                self.check_setup();
            }
            self.retry_held_merges();
            if self.next_blocked_retry.is_some_and(|t| Instant::now() >= t) {
                self.retry_blocked_merges();
            }
            if !self.paused {
                self.schedule();
            }
            if self.forecast_dirty {
                self.refresh_forecast();
            }
            self.write_daily_digest();
            self.flush_board_if_stale();
            // Block until something happens, waking up for PR polls and
            // clock-triggered ceremonies (schedule() runs on every pass).
            let pr_wait = self.awaiting_prs().then(|| self.next_pr_poll.saturating_duration_since(Instant::now()));
            let clock_wait = ceremonies::needs_clock(&self.ceremonies).then_some(CLOCK_TICK);
            let watch_wait = (!self.running.is_empty()).then(|| self.watch_tick());
            let model_wait =
                self.model_down.as_ref().map(|_| self.next_model_check.saturating_duration_since(Instant::now()));
            let setup_wait = self.onboard_next.filter(|t| *t > Instant::now()).map(|t| t - Instant::now());
            let git_wait = self.next_setup_check.map(|t| t.saturating_duration_since(Instant::now()));
            let stuck_wait = self.next_stuck_retry.map(|t| t.saturating_duration_since(Instant::now()));
            let blocked_wait = self.next_blocked_retry.map(|t| t.saturating_duration_since(Instant::now()));
            let sweep_wait = Some(self.next_sweep.saturating_duration_since(Instant::now()));
            let board_wait =
                self.board_dirty_since.map(|t| (t + BOARD_FLUSH_AFTER).saturating_duration_since(Instant::now()));
            let waits = pr_wait
                .into_iter()
                .chain(stuck_wait)
                .chain(blocked_wait)
                .chain(sweep_wait)
                .chain(board_wait)
                .chain(clock_wait)
                .chain(watch_wait)
                .chain(model_wait)
                .chain(setup_wait)
                .chain(git_wait);
            let input = if let Some(wait) = waits.min() {
                match inbox.recv_timeout(wait) {
                    Ok(input) => input,
                    Err(RecvTimeoutError::Timeout) => {
                        if self.awaiting_prs() && Instant::now() >= self.next_pr_poll {
                            self.poll_prs();
                        }
                        if self.next_stuck_retry.is_some_and(|t| Instant::now() >= t) {
                            self.retry_stuck_worktrees();
                        }
                        if Instant::now() >= self.next_sweep {
                            self.sweep_services();
                            self.archive_finished();
                        }
                        continue;
                    }
                    Err(RecvTimeoutError::Disconnected) => break,
                }
            } else {
                let Ok(input) = inbox.recv() else { break };
                input
            };
            if !self.handle(input, &inbox) {
                break;
            }
        }
        self.emit(Event::Stopped);
    }

    /// Act on one input. False = shut down.
    fn handle(&mut self, input: Input, inbox: &Receiver<Input>) -> bool {
        match input {
            Input::Command(Command::Shutdown) => {
                self.shutdown(inbox);
                return false;
            }
            Input::Command(c) => {
                if let Err(e) = self.command(c) {
                    self.emit(Event::Error(format!("{e:#}")));
                }
            }
            Input::Worker { ticket, run, msg } if !self.is_current(&ticket, run) => {
                // An abandoned worker came back after all: its ticket has moved on.
                if let WorkerMsg::Done { outcome, .. } = msg {
                    let outcome = outcome_name(&outcome);
                    self.emit(Event::Info(format!("{ticket}: a stalled run finished late ({outcome}); ignored")));
                }
            }
            Input::Worker { ticket, msg: WorkerMsg::Event(event), .. } => {
                if let Some(r) = self.running.get_mut(&ticket) {
                    r.saw(&event);
                }
                self.emit(Event::Agent { ticket, event });
            }
            Input::Worker { ticket, msg: WorkerMsg::Done { outcome, usage, model }, .. } => {
                self.refresh_command_times();
                if let Err(e) = self.finish(&ticket, *outcome, usage, model) {
                    self.emit(Event::Error(format!("{ticket}: {e:#}")));
                }
            }
            Input::Checked { ticket, passed, report } => self.checked(&ticket, passed, report),
            Input::Formatted { ticket } => self.formatted(&ticket),
            Input::TrunkChecked { after, commit, passed, report } => {
                self.trunk_checked(&after, &commit, passed, report)
            }
            Input::Notice(text) => self.emit(Event::Error(text)),
            Input::ImagesLater(why) => self.images_later(why),
            Input::Answered(reply) => {
                self.asking = None;
                self.emit(Event::Answer(reply));
            }
            Input::Asking(what) => {
                if self.asking.is_some() {
                    self.emit(Event::Asking(what));
                }
            }
            Input::Isolation(why) => {
                if self.not_isolated != why {
                    self.not_isolated = why.clone();
                    self.emit(Event::Isolation(why));
                }
            }
            Input::ModelDown { down, server } => self.set_model_down(down, server),
            Input::ModelChecked { result, manual } => self.model_checked(result, manual),
            Input::SetupVerified { draft, ran, model, usage } => {
                if let Err(e) = self.setup_verified(*draft, ran, model, usage) {
                    self.emit(Event::Error(format!("the setup proposal couldn't be saved: {e:#}")));
                }
            }
            Input::RunBroke(problem) => {
                if let Err(e) = self.file_run_fix(&problem) {
                    self.emit(Event::Error(format!("Couldn't file the Run fix: {e:#}")));
                }
            }
            Input::App(state) => {
                if matches!(state, AppState::Stopped | AppState::Failed(_)) {
                    self.app = None;
                }
                self.emit_app(state);
            }
        }
        true
    }

    fn emit(&self, e: Event) {
        let _ = self.events.send(e);
    }
}
