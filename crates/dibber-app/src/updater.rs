//! New versions of Dibber: the check, Update (download + verify), and the
//! restart that swaps it in. The logic is `dibber_core::update`; this holds
//! the state the toast, the sidebar dot and Settings > Updates draw from.
//!
//! Nothing installs without a click. A found version is announced once (a
//! toast); dismissing it keeps it quiet for that version, and Settings still
//! offers it.

use std::sync::mpsc;
use std::time::Duration;

use dibber_core::config::{GlobalConfig, UpdateConfig};
use dibber_core::update::{self, Release, Staged, UpdateState};
use gpui_kit::*;

/// How often the automatic check runs (also once, shortly after startup).
const EVERY: Duration = Duration::from_secs(24 * 60 * 60);
const FIRST_CHECK: Duration = Duration::from_secs(10);

#[derive(Clone)]
pub enum Status {
    Idle,
    Checking,
    UpToDate,
    Available(Release),
    Downloading {
        release: Release,
        done: u64,
        total: u64,
    },
    /// Downloaded and verified; a restart swaps it in.
    Ready {
        release: Release,
        staged: Staged,
    },
    /// Swapping and restarting.
    Installing,
    Failed {
        release: Option<Release>,
        error: String,
    },
}

/// A newer version was found. `announce`: show the toast (an automatic check
/// of a version you haven't dismissed).
pub struct Found {
    pub release: Release,
    pub announce: bool,
}

pub struct Updater {
    pub status: Status,
    pub state: UpdateState,
    /// You clicked Restart: it happens as soon as no agent is working.
    pub restart_pending: bool,
    _auto: Task<()>,
}

impl EventEmitter<Found> for Updater {}

impl Updater {
    pub fn new(cx: &mut Context<Self>) -> Self {
        // Leftovers of an update that was never applied, or of the one just applied.
        let _ = std::fs::remove_dir_all(update::updates_dir());
        let _auto = cx.spawn(async move |this, cx| {
            // Debug builds: DIBBER_FAKE_UPDATE=1 announces a made-up version, to see the toast and Settings.
            if cfg!(debug_assertions) && std::env::var_os("DIBBER_FAKE_UPDATE").is_some() {
                cx.background_executor().timer(Duration::from_secs(2)).await;
                let _ = this.update(cx, |u, cx| {
                    let release = fake_release();
                    cx.emit(Found { release: release.clone(), announce: true });
                    u.status = Status::Available(release);
                    cx.notify();
                });
                return;
            }
            cx.background_executor().timer(FIRST_CHECK).await;
            loop {
                let due = this
                    .update(cx, |u, _| {
                        let last = u.state.last_check.unwrap_or_default();
                        let age = chrono::Utc::now().signed_duration_since(last).to_std().unwrap_or_default();
                        config().check && age >= EVERY && matches!(u.status, Status::Idle | Status::UpToDate)
                    })
                    .unwrap_or(false);
                if due {
                    let _ = this.update(cx, |u, cx| u.check(false, cx));
                }
                // Re-test hourly: the machine may sleep through a day.
                cx.background_executor().timer(Duration::from_secs(60 * 60)).await;
            }
        });
        Self { status: Status::Idle, state: UpdateState::load(), restart_pending: false, _auto }
    }

    /// A newer version is known (for the sidebar dot).
    pub fn has_update(&self) -> bool {
        matches!(
            self.status,
            Status::Available(_)
                | Status::Downloading { .. }
                | Status::Ready { .. }
                | Status::Failed { release: Some(_), .. }
        )
    }

    /// Ask GitHub. `manual`: from the Settings button (no toast, errors shown).
    pub fn check(&mut self, manual: bool, cx: &mut Context<Self>) {
        if matches!(self.status, Status::Checking | Status::Downloading { .. } | Status::Installing) {
            return;
        }
        let cfg = config();
        self.status = Status::Checking;
        cx.notify();
        cx.spawn(async move |this, cx| {
            let result = cx
                .background_executor()
                .spawn(async move { update::check(cfg.token().as_deref(), cfg.prereleases) })
                .await;
            let _ = this.update(cx, |u, cx| {
                u.state.last_check = Some(chrono::Utc::now());
                u.status = match result {
                    Ok(Some(release)) => {
                        let announce = !manual && u.state.dismissed.as_deref() != Some(&release.version.to_string());
                        cx.emit(Found { release: release.clone(), announce });
                        Status::Available(release)
                    }
                    Ok(None) => Status::UpToDate,
                    // An automatic check that fails (offline) stays quiet.
                    Err(e) if manual => Status::Failed { release: None, error: format!("{e:#}") },
                    Err(_) => Status::Idle,
                };
                let _ = u.state.save();
                cx.notify();
            });
        })
        .detach();
    }

    /// Don't announce this version again.
    pub fn dismiss(&mut self, version: &str, cx: &mut Context<Self>) {
        self.state.dismissed = Some(version.to_string());
        let _ = self.state.save();
        cx.notify();
    }

    /// Download and verify the available version.
    pub fn download(&mut self, cx: &mut Context<Self>) {
        let release = match &self.status {
            Status::Available(r) => r.clone(),
            Status::Failed { release: Some(r), .. } => r.clone(),
            _ => return,
        };
        let token = config().token();
        self.status = Status::Downloading { release: release.clone(), done: 0, total: 0 };
        cx.notify();
        // A plain thread: progress comes back over a channel the UI polls.
        let (tx, rx) = mpsc::channel::<Msg>();
        let r = release.clone();
        std::thread::spawn(move || {
            let progress_tx = tx.clone();
            let result = update::download(&r, token.as_deref(), |done, total| {
                let _ = progress_tx.send(Msg::Progress(done, total));
            });
            let _ = tx.send(Msg::Done(result.map_err(|e| format!("{e:#}"))));
        });
        cx.spawn(async move |this, cx| {
            loop {
                cx.background_executor().timer(Duration::from_millis(150)).await;
                let mut finished = false;
                let alive = this.update(cx, |u, cx| {
                    for msg in rx.try_iter() {
                        match msg {
                            Msg::Progress(d, t) => {
                                u.status = Status::Downloading { release: release.clone(), done: d, total: t };
                            }
                            Msg::Done(Ok(staged)) => {
                                u.status = Status::Ready { release: release.clone(), staged };
                                finished = true;
                            }
                            Msg::Done(Err(error)) => {
                                u.status = Status::Failed { release: Some(release.clone()), error };
                                finished = true;
                            }
                        }
                    }
                    cx.notify();
                });
                if alive.is_err() || finished {
                    break;
                }
            }
        })
        .detach();
    }

    /// Restart into the downloaded version once no agent is working.
    pub fn request_restart(&mut self, cx: &mut Context<Self>) {
        if matches!(self.status, Status::Ready { .. }) {
            self.restart_pending = true;
            cx.notify();
        }
    }

    pub fn cancel_restart(&mut self, cx: &mut Context<Self>) {
        self.restart_pending = false;
        cx.notify();
    }

    /// Swap the new version in and start it. The workspace calls this when
    /// `restart_pending` and idle, then quits on Ok.
    pub fn install(&mut self, cx: &mut Context<Self>) -> Result<std::path::PathBuf, String> {
        self.restart_pending = false;
        let Status::Ready { release, staged } = std::mem::replace(&mut self.status, Status::Installing) else {
            return Err("nothing downloaded".into());
        };
        cx.notify();
        let result = update::apply(&staged).and_then(|exe| update::relaunch(&exe).map(|()| exe));
        result.map_err(|e| {
            let error = format!("{e:#}");
            self.status = Status::Failed { release: Some(release), error: error.clone() };
            error
        })
    }
}

/// For DIBBER_FAKE_UPDATE: notes shaped like a CHANGELOG section, no assets
/// (so Update shows the failure path).
fn fake_release() -> Release {
    let mut version = update::current();
    version.patch += 1;
    Release {
        tag: format!("v{version}"),
        version,
        notes: "### Added\n\n- Settings > Updates: check for new versions and update in one click.\n- A toast \
                when a new version is out, with what's new.\n\n### Fixed\n\n- Inbox keys after switching \
                projects.\n- Long ticket titles wrap on the board.\n- The forecast handles an empty history.\n\
                - Something else that got better.\n"
            .into(),
        url: format!("https://github.com/{}/releases", update::REPO),
        prerelease: false,
        commit: None,
        assets: vec![],
    }
}

enum Msg {
    Progress(u64, u64),
    Done(Result<Staged, String>),
}

/// `[updates]` as saved now (Settings may have changed it).
pub fn config() -> UpdateConfig {
    GlobalConfig::load_or_init().map(|g| g.updates).unwrap_or_default()
}

/// "12.3 of 48.0 MB"
pub fn progress_text(done: u64, total: u64) -> String {
    let mb = |b: u64| b as f64 / 1024.0 / 1024.0;
    if total == 0 { format!("{:.1} MB", mb(done)) } else { format!("{:.1} of {:.1} MB", mb(done), mb(total)) }
}
