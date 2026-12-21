//! The only two ways in and out of the orchestrator.
//!
//! UI -> core: `Command`. core -> UI: `Event`. No shared state, no locks:
//! the UI keeps its own copy of the tickets, updated from events.

use crate::agent::AgentEvent;
use crate::ceremonies::{Ceremony, CeremonyInfo};
use crate::forecast::Forecast;
use crate::llm::ModelErrorKind;
use crate::setup::GitSetup;
use crate::ticket::{Status, Ticket};
use crate::workflow::{HumanAction, Role};

/// A model server that agents are waiting on.
#[derive(Clone, Debug, PartialEq)]
pub struct ModelDown {
    /// The model's name in config.
    pub model: String,
    pub base_url: String,
    pub kind: ModelErrorKind,
    /// What happened and what to do, for the banner.
    pub message: String,
    pub since: chrono::DateTime<chrono::Utc>,
}

/// The base branch's checks fail: merges wait for the fix ticket.
#[derive(Clone, Debug, PartialEq)]
pub struct TrunkRed {
    /// The bug ticket whose merge lifts the hold (T-xxx).
    pub fix: String,
    /// What to tell the human, e.g. "Checks fail on the base branch after T-012".
    pub title: String,
}

/// What the UI asks the orchestrator to do.
#[derive(Clone, Debug)]
pub enum Command {
    /// A free-form ask from the product manager: becomes an R-xxx in Intake.
    NewRequest {
        title: String,
        text: String,
    },
    /// A click/answer on a ticket (approve spec, answer questions, resolve escalation, ...).
    Human {
        ticket: String,
        action: HumanAction,
    },
    /// Confirm (`true`) or reject an assumption from the ledger (`T-003/A1`).
    /// Rejecting files a follow-up request.
    ReviewAssumption {
        id: String,
        confirm: bool,
    },
    /// Stop the agent working on this ticket; it lands in Needs Human.
    Cancel {
        ticket: String,
    },
    /// Pause = drain: stop picking up new work, let running agents finish.
    /// `false` resumes. The paused state survives restarts.
    SetPaused(bool),
    /// Pause and cancel running agents now; their tickets go back to the queue.
    StopNow,
    /// Re-read project.toml + ~/.dibber/config.toml + tickets (after changing models, prompts, ...).
    ReloadConfig,
    /// Re-read tickets from disk (after editing a ticket file by hand) and check open PRs.
    Reload,
    /// Look at git, the remote and GitHub again now (it is also rechecked
    /// every minute while something is wrong).
    CheckSetup,
    /// Look at the model server again now (it is also rechecked every minute while down).
    CheckModel,
    /// Start a ceremony now (a test run): even if it's off, or the project is paused.
    RunCeremony {
        name: String,
    },
    SetCeremonyEnabled {
        name: String,
        enabled: bool,
    },
    /// Create or update a ceremony; `instructions` go to `.dibber/roles/<name>.md`.
    SaveCeremony {
        name: String,
        ceremony: Ceremony,
        instructions: String,
    },
    /// Remove a custom ceremony (built-ins can only be turned off).
    DeleteCeremony {
        name: String,
    },
    /// Set or clear manual positions (`rank_override`), e.g. after dragging a
    /// card (see `priority::rerank`).
    SetRanks(Vec<(String, Option<u32>)>),
    /// Put an archived ticket back on the board (see `archive.rs`).
    Restore {
        ticket: String,
    },
    /// Dismiss a request and its open tickets, then file your original words
    /// as a new request, so the refiner starts over.
    AskAgain {
        ticket: String,
    },
    /// Run the app for you to try (`[preview]` + `[services]`): the base
    /// branch in the main checkout, or with `ticket` that ticket's branch.
    RunApp {
        ticket: Option<String>,
    },
    StopApp,
    /// Run the setup pass now: a read-only look at the repo that proposes
    /// the checks, preview, services and AGENTS.md as one card. It starts by
    /// itself whenever the project needs it (`onboarding::due`), so the app
    /// has no button for it.
    RunOnboarding,
    /// The project chat: a question about the project, with the chat so far.
    /// A read-only run answers it as `Event::Answer`; nothing is written.
    Ask {
        question: String,
        history: Vec<crate::ask::Turn>,
    },
    /// Stop the project chat's run, if one is going.
    StopAsking,
    /// Cancel running agents (their tickets go back to the queue) and stop.
    Shutdown,
}

/// The app you run with the Run button.
#[derive(Clone, Debug, PartialEq, Default)]
pub struct AppStatus {
    /// The project has an entry point (`[preview]` start or a fixed url).
    pub runnable: bool,
    pub state: AppState,
}

/// The state of the project's running app (preview).
#[derive(Clone, Debug, PartialEq, Default)]
pub enum AppState {
    #[default]
    Stopped,
    /// `what`: "main", or "T-012's branch".
    Starting {
        what: String,
    },
    Running {
        what: String,
        url: String,
        /// The README's "Try it" section on that branch: dev logins and
        /// where to start. Empty when it has none.
        try_it: String,
    },
    Failed(String),
}

/// What the orchestrator tells the UI.
#[derive(Clone, Debug)]
pub enum Event {
    /// Full board, sent at startup and after Reload.
    Snapshot(Vec<Ticket>),
    TicketChanged(Box<Ticket>),
    RunStarted {
        ticket: String,
        role: Role,
        model: String,
    },
    Agent {
        ticket: String,
        event: AgentEvent,
    },
    RunFinished {
        ticket: String,
        role: Role,
        outcome: String,
    },
    /// A ticket now waits on the human (spec review, questions, merge, escalation).
    NeedsAttention {
        ticket: String,
        status: Status,
    },
    Paused(bool),
    /// ETAs, time splits and forecast-vs-actual; sent whenever a ticket moves.
    Forecast(Box<Forecast>),
    /// Every ceremony, its schedule and last run; sent at startup and on change.
    Ceremonies(Vec<CeremonyInfo>),
    /// Where work goes and what to fix; sent at startup and whenever it's rechecked.
    Setup(GitSetup),
    /// The model server is in trouble (`Some`) or fine again (`None`); sent on change.
    /// While it is down no new agent runs start.
    ModelServer(Option<ModelDown>),
    /// The repo has a dev container but agent commands ran on this machine
    /// (`Some(why)`: no Docker, a definition Dibber can't run), or they run in
    /// it again (`None`); sent on change.
    Isolation(Option<String>),
    /// The base branch's checks are red (`Some`) or fine again (`None`); sent on change.
    /// While red, tickets in merging wait (except the fix).
    Trunk(Option<TrunkRed>),
    /// Local merges wait for your checkout (`Some`: what's in the way and
    /// which tickets wait) or nothing does any more (`None`); sent on change.
    /// They go ahead by themselves once the checkout is clear.
    MergesWait(Option<String>),
    /// The Run button's app; sent at startup, after a reload, and as it changes.
    App(AppStatus),
    /// The project chat's answer (or why there is none) to the last `Ask`.
    Answer(crate::ask::Reply),
    /// The project chat's run is reading something: what, in a few words.
    Asking(String),
    Info(String),
    Error(String),
    Stopped,
}
