//! The orchestrator end to end, against a scripted model and a real temp repo.

use std::sync::Mutex;

use serde_json::json;

use super::*;
use crate::git::testutil::temp_repo;
use crate::llm::{ChatResponse, Delta, Msg, ScriptedProvider as S, ToolSpec};
use crate::ticket::Size;
use crate::workflow::HumanAction;

/// One scripted "model" shared by every role, in call order.
struct Shared(Arc<S>);
impl Provider for Shared {
    fn chat(&self, m: &[Msg], t: &[ToolSpec], f: &mut dyn FnMut(Delta)) -> Result<ChatResponse> {
        self.0.chat(m, t, f)
    }
    fn model_name(&self) -> String {
        "scripted".into()
    }
}

struct World {
    repo: PathBuf,
    handle: Handle,
    events: Receiver<Event>,
    board: HashMap<String, Ticket>,
    log: Arc<Mutex<Vec<String>>>,
    ceremonies: Vec<CeremonyInfo>,
    runnable: bool,
    /// The last `MergesWait` banner.
    merges_wait: Option<String>,
}

impl World {
    /// Every gate waits for a click, so tests drive each decision.
    fn new(name: &str, script: Vec<ChatResponse>) -> Self {
        Self::with_autonomy(name, script, crate::autonomy::Autonomy::default())
    }

    fn with_autonomy(name: &str, script: Vec<ChatResponse>, autonomy: crate::autonomy::Autonomy) -> Self {
        Self::with_model(name, S::new(script), autonomy)
    }

    fn with_model(name: &str, model: S, autonomy: crate::autonomy::Autonomy) -> Self {
        Self::tweaked(name, model, |p| p.autonomy = autonomy)
    }

    /// With the project settings adjusted by `tweak` first.
    fn tweaked(name: &str, model: S, tweak: impl FnOnce(&mut ProjectConfig)) -> Self {
        Self::restarted(name, model, tweak, |_| {})
    }

    /// Like `tweaked`, with the repo set up by `before` before Dibber starts
    /// (so what it finds on disk is what a restart finds).
    fn restarted(name: &str, model: S, tweak: impl FnOnce(&mut ProjectConfig), before: impl FnOnce(&Path)) -> Self {
        Self::launched(name, model, tweak, before, false)
    }

    /// Like `restarted`; `onboard` lets the setup run start by itself (it
    /// would take the replies the other tests script for their own roles).
    fn launched(
        name: &str,
        model: S,
        tweak: impl FnOnce(&mut ProjectConfig),
        before: impl FnOnce(&Path),
        onboard: bool,
    ) -> Self {
        let repo = temp_repo(name);
        init_project(&repo).unwrap();
        git::commit_path(&repo, DIBBER_DIR, "init dibber").unwrap();
        before(&repo);
        let model = Arc::new(model);
        let cfg = OrchestratorConfig {
            repo: repo.clone(),
            project: {
                let mut p = ProjectConfig::load(&repo).unwrap();
                tweak(&mut p);
                p
            },
            worktrees_dir: std::env::temp_dir().join(format!("dibber-wt-{name}-{}", std::process::id())),
            providers: Arc::new(move |_| Ok(Box::new(Shared(model.clone())) as Box<dyn Provider>)),
            code_host: Arc::new(GhCli),
            reloadable: false,
            secret_vars: Default::default(),
            onboard,
            assets: None,
        };
        let (handle, events, _) = spawn(cfg).unwrap();
        Self {
            repo,
            handle,
            events,
            board: HashMap::new(),
            log: Arc::default(),
            ceremonies: vec![],
            runnable: false,
            merges_wait: None,
        }
    }

    /// Pump events until `id` reaches `status` (or panic after a timeout).
    fn wait(&mut self, id: &str, status: Status) -> Ticket {
        self.wait_until(id, &format!("{status}"), |t| t.meta.status == status)
    }

    fn wait_until(&mut self, id: &str, what: &str, done: impl Fn(&Ticket) -> bool) -> Ticket {
        self.pump(&format!("{id} -> {what}"), |w| w.board.get(id).is_some_and(&done));
        self.board[id].clone()
    }

    /// Wait for a ceremony's last run to match.
    fn wait_ceremony(&mut self, name: &str, done: impl Fn(&CeremonyInfo) -> bool) -> CeremonyInfo {
        let found = |w: &World| w.ceremonies.iter().find(|c| c.name == name && done(c)).cloned();
        self.pump(&format!("ceremony {name}"), |w| found(w).is_some());
        found(self).unwrap()
    }

    /// Pump events until `done` (or panic after a timeout).
    fn pump(&mut self, what: &str, done: impl Fn(&World) -> bool) {
        let deadline = std::time::Instant::now() + Duration::from_secs(30);
        loop {
            if done(self) {
                return;
            }
            let left = deadline.saturating_duration_since(std::time::Instant::now());
            match self.events.recv_timeout(left) {
                Ok(Event::Snapshot(ts)) => ts.into_iter().for_each(|t| {
                    self.board.insert(t.id().to_string(), t);
                }),
                Ok(Event::TicketChanged(t)) => {
                    self.log.lock().unwrap().push(format!("{} {}", t.id(), t.meta.status));
                    self.board.insert(t.id().to_string(), *t);
                }
                Ok(Event::Ceremonies(c)) => self.ceremonies = c,
                Ok(Event::App(a)) => self.runnable = a.runnable,
                Ok(Event::MergesWait(w)) => self.merges_wait = w,
                Ok(Event::Error(e)) => panic!("orchestrator error: {e}"),
                Ok(_) => {}
                Err(_) => panic!("timed out waiting for {what}; history: {:?}", self.log.lock().unwrap()),
            }
        }
    }

    fn human(&self, ticket: &str, action: HumanAction) {
        self.handle.send(Command::Human { ticket: ticket.into(), action });
    }
}

mod archive;
mod art;
mod ceremony;
mod chat;
mod dismiss;
mod flow;
mod liveness;
mod main_hold;
mod model_down;
mod out_of_turns;
mod parallel;
mod pr;
mod run_fix;
mod setup_run;
mod shared_board;
mod trunk;
mod trust_history;

use self::parallel::*;
use self::trunk::*;
