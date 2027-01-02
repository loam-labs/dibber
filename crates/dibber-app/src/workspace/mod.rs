//! The main window: projects sidebar | intake + kanban board | ticket panel.
//!
//! Every button turns into a `Command` for the project's orchestrator. The
//! board redraws from the session's mirror whenever events arrive.

use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::time::{Duration, Instant};

use dibber_core::board::Board;
use dibber_core::ceremonies::{self, Ceremony, CeremonyInfo, Trigger};
use dibber_core::config::ProjectConfig;
use dibber_core::config::{GlobalConfig, NotifyConfig, ProjectRef};
use dibber_core::digest::{self, Digest};
use dibber_core::escalation::{Answer, Question};
use dibber_core::events::{AppState, Command};
use dibber_core::forecast::human_duration;
use dibber_core::health::{self, Health, Light};
use dibber_core::inbox;
use dibber_core::llm::ModelErrorKind;
use dibber_core::llm::discover::{self, FoundModel, FoundServer};
use dibber_core::metrics;
use dibber_core::priority;
use dibber_core::shots;
use dibber_core::snooze::{self, Snoozes};
use dibber_core::ticket::{Kind, Status, Ticket, sections};
use dibber_core::workflow::{self, HumanAction};
use dibber_core::{glance, timeline};
use gpui_kit::component::Disableable;
use gpui_kit::component::WindowExt;
use gpui_kit::component::button::{Button, ButtonVariants};
use gpui_kit::component::input::{Input, InputEvent, InputState, Textarea, TextareaState};
use gpui_kit::component::notification::Notification;
use gpui_kit::component::scroll::ScrollableElement;
use gpui_kit::component::tag::Tag;
use gpui_kit::component::text::TextView;
use gpui_kit::component::tooltip::Tooltip;
use gpui_kit::component::{ActiveTheme, Selectable, Sizable, h_flex, v_flex};
use gpui_kit::prelude::FluentBuilder;
use gpui_kit::*;
use std::cell::RefCell;

use crate::instance;
use crate::notify::Notifier;
use crate::session::{LogLine, RunState, Session, elapsed, load_estimates};
use crate::settings::{OpenCeremonies, ReviewAssumption, SettingsSaved, SettingsView};
use crate::theme::{Colors, Type, radius, size, space};
use crate::updater::{Found, Updater};
use dibber_core::deeplink::DeepLink;

mod ask;
mod board_view;
mod ceremony_view;
mod chrome;
mod detail;
mod guide;
mod inbox_view;
mod palette;
mod people;
mod review;

/// Id of the "new version" toast (one per version).
struct UpdateToast;

/// Board columns, left to right, and the statuses each one shows.
const COLUMNS: &[(&str, &[Status])] = &[
    ("Backlog", &[Status::Backlog]),
    ("Intake", &[Status::Intake, Status::Refining, Status::AwaitingUser]),
    ("Spec review", &[Status::SpecReview]),
    ("To do", &[Status::Todo]),
    ("In progress", &[Status::InProgress, Status::ChangesRequested, Status::FannedOut]),
    ("Review", &[Status::Review, Status::InReview]),
    ("Merge review", &[Status::MergeReview, Status::Merging]),
    ("Acceptance", &[Status::Acceptance]),
    ("Needs human", &[Status::NeedsHuman]),
    ("Done", &[Status::Done, Status::Dismissed]),
];

/// Columns whose order you set by dragging cards (the rest follow the work).
const REORDERABLE: &[&str] = &["Backlog", "To do"];
/// Finished tickets the Done lane shows, newest first. The rest are a click
/// away, with the archived ones.
const DONE_SHOWN: usize = 10;
/// Width of an open board lane.
const LANE_WIDTH: f32 = 272.;
/// The ticket panel's width.
const DETAIL_WIDTH: f32 = 520.;

/// A card being dragged to a new position in its column.
#[derive(Clone)]
struct DraggedCard {
    id: String,
    title: String,
    column: &'static str,
}

impl Render for DraggedCard {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme();
        div()
            .px_2()
            .py_1()
            .rounded_md()
            .border_1()
            .border_color(theme.ring)
            .bg(theme.background)
            .t_secondary()
            .child(format!("{} · {}", self.id, self.title))
    }
}

/// Tickets where the ball is in the product manager's court.
fn waits_on_human(t: &Ticket) -> bool {
    inbox::needs_you(t)
}

/// How long news stays in a project's status line.
const STATUS_INFO_TTL: Duration = Duration::from_secs(60);
/// How long a problem stays in a project's status line (unless closed).
const STATUS_ERROR_TTL: Duration = Duration::from_secs(300);

/// How often the Inbox re-reads the tickets of projects that aren't open.
const DISK_PEEK: Duration = Duration::from_secs(15);

/// A project light as a status hue.
fn light_color(light: Light, c: Colors) -> Hsla {
    match light {
        Light::NoModel | Light::ModelDown | Light::Stuck => c.broken,
        Light::WaitingOnYou | Light::NotIsolated | Light::Unbacked => c.needs_you,
        Light::Flowing => c.working,
        Light::Paused | Light::Closed | Light::Idle => c.fg3,
    }
}

/// "merge review"
fn status_words(s: Status) -> String {
    s.as_str().replace('_', " ")
}

/// A status in plain words, for people: "Changes requested", "Waiting on your answers".
fn status_label(s: Status) -> String {
    match s {
        Status::Intake => "New".into(),
        Status::Refining => "Being written up".into(),
        Status::AwaitingUser => "Waiting on your answers".into(),
        Status::SpecReview => "Spec ready for you".into(),
        Status::FannedOut => "Being built".into(),
        Status::Acceptance => "Being checked end to end".into(),
        Status::Todo => "To do".into(),
        Status::InReview => "In review".into(),
        Status::ChangesRequested => "Changes asked for".into(),
        Status::MergeReview => "Ready for you to merge".into(),
        Status::NeedsHuman => "Needs your decision".into(),
        _ => sentence(&status_words(s)),
    }
}

/// "merge review" -> "Merge review".
fn sentence(s: &str) -> String {
    let mut ch = s.chars();
    ch.next().map_or(String::new(), |f| f.to_uppercase().chain(ch).collect())
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum View {
    Board,
    Forecast,
    Ceremonies,
}

/// The ceremony edit form (text fields live in the `cer_*` inputs).
struct CeremonyForm {
    /// None = creating a new one.
    name: Option<String>,
    builtin: bool,
    /// Settings the form doesn't show are kept as they were.
    base: Ceremony,
    trigger: Trigger,
    error: Option<String>,
}

/// The "Choose a model" card's search for local model servers.
enum FirstRun {
    /// Not looked yet (the card starts a search when it first shows).
    Idle,
    Looking,
    Found(Vec<FoundServer>),
}

pub struct Workspace {
    projects: Vec<ProjectRef>,
    /// Open projects, keyed by index into `projects`. Opened projects keep running.
    sessions: HashMap<usize, Session>,
    active: Option<usize>,
    selected: Option<String>,
    /// What the main area shows.
    view: View,
    /// The ceremony being created or edited, if any.
    ceremony_form: Option<CeremonyForm>,
    cer_name: Entity<InputState>,
    cer_desc: Entity<InputState>,
    cer_schedule: Entity<InputState>,
    cer_instructions: Entity<TextareaState>,
    notice: Option<String>,
    /// The sidebar's "Add a project" card is open.
    adding: bool,
    /// Name of a new project to create, and the folder it goes in.
    new_name: Entity<InputState>,
    new_parent: PathBuf,
    intake_title: Entity<InputState>,
    intake_text: Entity<TextareaState>,
    reply: Entity<TextareaState>,
    /// Answers in progress to the selected ticket's open questions.
    answer_draft: Option<AnswerDraft>,
    /// Scroll position of the agent dock's run log.
    log_scroll: ScrollHandle,
    /// The agent dock shows its log (else just its status line).
    log_open: bool,
    /// The ticket panel's Timeline shows every row (else the latest five).
    timeline_all: bool,
    /// The Timeline row opened for its detail: (ticket, when).
    timeline_open: Option<(String, chrono::DateTime<chrono::Utc>)>,
    /// The open ticket's Timeline, re-read every few seconds.
    timeline_cache: RefCell<Option<(String, Instant, Vec<timeline::Entry>)>>,
    /// "Ask about this ticket" under the ticket panel.
    ticket_ask: Entity<InputState>,
    _ticket_ask_enter: Subscription,
    /// Empty board lanes you opened (empty lanes are otherwise listed at the end).
    expanded_lanes: HashSet<&'static str>,
    /// Each lane's card list, to tell whether it has more cards than fit.
    lane_scroll: HashMap<&'static str, ScrollHandle>,
    /// The board shows only this epic and its tickets.
    epic_filter: Option<String>,
    /// The Done lane lists every finished ticket, archived ones included.
    show_archived: bool,
    /// The board card under the pointer, for Space to peek at.
    hovered_card: Option<String>,
    /// The card shown in a quick look over the board (Space).
    peek: Option<String>,
    /// Global settings, created on first open. Shown instead of the project.
    settings: Option<Entity<SettingsView>>,
    show_settings: bool,
    /// The cross-project Inbox replaces the project area while shown.
    show_inbox: bool,
    /// Inbox items of projects that aren't open, read from disk now and then.
    disk_inbox: HashMap<usize, (Instant, Vec<inbox::Item>)>,
    /// What happened in each project since `last_seen`, refreshed now and then.
    digests: HashMap<usize, (Instant, Digest)>,
    /// When you last marked the digest as seen.
    last_seen: Option<chrono::DateTime<chrono::Utc>>,
    /// OS notifications for new things that wait on you.
    notifier: Notifier,
    /// Quiet hours, from `[notify]` in ~/.dibber/config.toml.
    notify_cfg: NotifyConfig,
    /// The Inbox item your keys act on: (project, ticket).
    inbox_focus: Option<(usize, String)>,
    /// Items you just decided, hidden until their project catches up.
    inbox_sent: HashMap<(usize, String), inbox::Sent>,
    /// Inbox items you put off until office hours (`~/.dibber/snoozed.json`).
    snoozes: Snoozes,
    /// Per project, how many of its Inbox items are snoozed right now.
    snoozed: HashMap<usize, usize>,
    /// Your note for the focused Inbox item (goes with an option, or is the
    /// comment when you send work back).
    inbox_note: Entity<TextareaState>,
    /// The Inbox takes keys (1-4, a, n, j/k, o) while it has focus.
    inbox_keys: FocusHandle,
    /// Focus the Inbox on the next frame (it was just shown).
    focus_inbox: bool,
    /// Health and today's tokens per project, read now and then.
    home: HashMap<usize, HomeCache>,
    /// Is Dibber's window in front? (No notifications then.)
    window_active: bool,
    /// First run (no model configured): what the local model servers offered.
    first_run: FirstRun,
    /// The first-run guide, shown while there are no projects.
    guide: guide::Guide,
    /// The review screen, open on the selected ticket (replaces the board).
    review: Option<review::ReviewScreen>,
    /// The project chat panel is open (in the ticket panel's place).
    show_ask: bool,
    /// The Ctrl+K palette, while open.
    palette: Option<palette::PaletteOpen>,
    /// The Ctrl+/ sheet.
    show_shortcuts: bool,
    /// The New request form (Ctrl+N), while open.
    show_intake: bool,
    /// The ticket panel's open tab.
    detail_tab: detail::DetailTab,
    /// The setup line's steps are open.
    setup_open: bool,
    ask_input: Entity<InputState>,
    /// Chat answers whose suggested request you filed (by index).
    ask_filed: HashSet<usize>,
    _ask_enter: Subscription,
    /// The window's own focus, so shortcuts (Ctrl+K) work with nothing else focused.
    root_focus: FocusHandle,
    _settings_saved: Option<Subscription>,
    _settings_ceremonies: Option<Subscription>,
    _settings_assumptions: Option<Subscription>,
    /// New versions of Dibber (toast, sidebar dot, Settings > Updates).
    updater: Entity<Updater>,
    _update_subs: [Subscription; 2],
    _poll: Task<()>,
    _appearance: Subscription,
    _activation: Subscription,
    /// The tray icon: closing the window hides it instead of quitting.
    #[cfg(windows)]
    tray: Option<crate::tray::Tray>,
}

impl Workspace {
    pub fn new(window: &mut Window, cx: &mut Context<Self>) -> Self {
        let (projects, notify_cfg, notice) = match GlobalConfig::load_or_init() {
            Ok(g) => (g.projects, g.notify, None),
            Err(e) => (vec![], NotifyConfig::default(), Some(format!("Could not read ~/.dibber/config.toml: {e:#}"))),
        };
        let new_name = cx.new(|cx| InputState::new(window, cx).placeholder("recipe-app"));
        let new_parent = default_parent(&projects);
        let intake_title = cx.new(|cx| InputState::new(window, cx).placeholder("Short title"));
        let intake_text = cx.new(|cx| {
            TextareaState::new(window, cx)
                .auto_grow(2, 6)
                .placeholder("What do you want? Describe it from the user's point of view…")
        });
        let reply = cx.new(|cx| TextareaState::new(window, cx).auto_grow(2, 8).placeholder("Your answer or note…"));
        let inbox_note = cx.new(|cx| {
            TextareaState::new(window, cx).auto_grow(1, 8).placeholder("Add a note, or say why you're sending it back…")
        });
        let inbox_keys = cx.focus_handle();
        let ask_input = cx.new(|cx| InputState::new(window, cx).placeholder("When will R-001 land?"));
        let ask_enter = cx.subscribe_in(&ask_input, window, |this, _, ev: &InputEvent, window, cx| {
            if matches!(ev, InputEvent::PressEnter { .. }) {
                this.send_question(None, window, cx);
            }
        });
        let ticket_ask = cx.new(|cx| InputState::new(window, cx).placeholder("Ask about this ticket…"));
        let ticket_ask_enter = cx.subscribe_in(&ticket_ask, window, |this, _, ev: &InputEvent, window, cx| {
            if matches!(ev, InputEvent::PressEnter { .. }) {
                this.ask_about_ticket(window, cx);
            }
        });
        let cer_name = cx.new(|cx| InputState::new(window, cx).placeholder("flaky-tests"));
        let cer_desc = cx.new(|cx| InputState::new(window, cx).placeholder("What it looks for, in one line"));
        let cer_schedule = cx.new(|cx| InputState::new(window, cx));
        let cer_instructions = cx.new(|cx| {
            TextareaState::new(window, cx).auto_grow(6, 18).placeholder(
                "What should this agent look for, and how? For example, run the test suite three times and propose \
                 a ticket for every test that doesn't pass every time.",
            )
        });

        // The theme from Settings > Appearance; "Match system" follows the OS
        // whenever it changes.
        crate::theme::apply(crate::theme::choice(), window, cx);
        // Re-applied on every OS change, not only for "Match system": Windows
        // resets the title bar to the OS's mode, and it must follow the app.
        let _appearance = cx.observe_window_appearance(window, |_, window, cx| {
            crate::theme::apply(crate::theme::choice(), window, cx);
            cx.notify();
        });

        let guide = guide::Guide::new(window, cx);
        let updater = cx.new(Updater::new);
        let _update_subs = [
            cx.subscribe_in(&updater, window, |ws, _, found: &Found, window, cx| {
                if found.announce {
                    ws.toast_update(&found.release, window, cx);
                }
            }),
            cx.observe(&updater, |_, _, cx| cx.notify()),
        ];

        // Pull orchestrator events into the UI ~10 times a second. While agents
        // run, also redraw once a second so elapsed timers keep ticking.
        let handle = window.window_handle();
        let _poll = cx.spawn(async move |this, cx| {
            let mut tick = 0u32;
            loop {
                cx.background_executor().timer(Duration::from_millis(100)).await;
                tick = tick.wrapping_add(1);
                let alive = this.update(cx, |ws, cx| {
                    let mut changed = false;
                    let mut busy = false;
                    for s in ws.sessions.values_mut() {
                        changed |= s.drain();
                        if let Some(url) = s.open_url.take() {
                            cx.open_url(&url);
                        }
                        busy |= !s.running.is_empty();
                        let alerts = std::mem::take(&mut s.alerts);
                        let items = if alerts.is_empty() { vec![] } else { s.inbox() };
                        for (id, status) in alerts {
                            // Only if it still waits (an auto-approval may have moved it on).
                            if let Some(t) = s.tickets.get(&id).filter(|t| t.meta.status == status) {
                                // Urgent: it holds up other work and this project's agents have nothing to do.
                                let blocks = items.iter().any(|i| i.id == id && i.blocks > 0);
                                let urgent = blocks && s.running.is_empty();
                                ws.notifier.push(
                                    format!(
                                        "{} · {id} {}: {}",
                                        s.name,
                                        status_label(status).to_lowercase(),
                                        t.meta.title
                                    ),
                                    urgent,
                                    DeepLink::ticket(&s.name, &id),
                                );
                            }
                        }
                    }
                    let now = chrono::Local::now().naive_local();
                    let office = ws.notifier.office_hold(&ws.notify_cfg, now);
                    let hold = ws.notify_cfg.is_quiet(now.time()) || office;
                    ws.notifier.flush(ws.window_active, hold);
                    // Deep links from a toast click or another launch.
                    let links = instance::take();
                    for url in &links {
                        if let Some(link) = DeepLink::parse(url) {
                            ws.open_link(link);
                            changed = true;
                        }
                    }
                    ws.restart_if_ready(cx);
                    #[cfg(windows)]
                    let mut open_window = false;
                    #[cfg(windows)]
                    for action in ws.tray.as_ref().map(|t| t.poll()).unwrap_or_default() {
                        use crate::tray::Action;
                        match action {
                            Action::Open => open_window = true,
                            Action::PauseAll | Action::ResumeAll => {
                                for s in ws.sessions.values() {
                                    s.send(Command::SetPaused(action == Action::PauseAll));
                                }
                            }
                            Action::Quit => ws.quit_all(cx),
                        }
                    }
                    // A project whose folder was deleted leaves the list.
                    if tick.is_multiple_of(50) {
                        // Status lines expire; redraw now and then so they go.
                        changed = true;
                        let gone = ws.prune_missing();
                        if !gone.is_empty() {
                            changed = true;
                            let _ = handle.update(cx, |_, window, cx| {
                                for name in gone {
                                    window.push_notification(
                                        Notification::new()
                                            .title(format!("Removed {name}"))
                                            .message("Its folder is gone. If you moved it, add it again with +."),
                                        cx,
                                    );
                                }
                            });
                        }
                    }
                    if changed || (busy && tick.is_multiple_of(10)) {
                        cx.notify();
                    }
                    #[cfg(windows)]
                    let forward = !links.is_empty() || open_window;
                    #[cfg(not(windows))]
                    let forward = !links.is_empty();
                    forward
                });
                match alive {
                    // A link (even an empty "come forward") or the tray brings the window to the front.
                    Ok(true) => {
                        cx.update(|app| app.activate(true));
                        let _ = handle.update(cx, |_, window, _| {
                            #[cfg(windows)]
                            crate::tray::show(window);
                            #[cfg(not(windows))]
                            window.activate_window();
                        });
                    }
                    Ok(false) => {}
                    Err(_) => break,
                }
            }
        });

        let _activation = cx.observe_window_activation(window, |ws, window, cx| {
            ws.window_active = window.is_window_active();
            // Coming back to Dibber: the Inbox gets the keys again.
            if ws.window_active && ws.show_inbox {
                ws.focus_inbox = true;
            }
            // You may have been away to sign in or to start Docker.
            if ws.window_active && ws.guide_shown() {
                ws.look_at_tools(cx);
            }
            cx.notify();
        });

        let mut ws = Self {
            projects,
            sessions: HashMap::new(),
            active: None,
            selected: None,
            view: View::Board,
            ceremony_form: None,
            cer_name,
            cer_desc,
            cer_schedule,
            cer_instructions,
            notice,
            adding: false,
            new_name,
            new_parent,
            intake_title,
            intake_text,
            reply,
            answer_draft: None,
            log_scroll: ScrollHandle::new(),
            log_open: false,
            timeline_all: false,
            timeline_open: None,
            timeline_cache: RefCell::new(None),
            ticket_ask,
            _ticket_ask_enter: ticket_ask_enter,
            expanded_lanes: HashSet::new(),
            epic_filter: None,
            show_archived: false,
            hovered_card: None,
            peek: None,
            lane_scroll: COLUMNS.iter().map(|(n, _)| (*n, ScrollHandle::new())).collect(),
            settings: None,
            show_settings: false,
            show_inbox: false,
            disk_inbox: HashMap::new(),
            digests: HashMap::new(),
            last_seen: digest::last_seen(),
            notifier: Notifier::default(),
            notify_cfg,
            inbox_focus: None,
            inbox_sent: HashMap::new(),
            snoozes: Snoozes::load(),
            snoozed: HashMap::new(),
            inbox_note,
            inbox_keys,
            focus_inbox: true,
            home: HashMap::new(),
            window_active: true,
            first_run: FirstRun::Idle,
            guide,
            review: None,
            show_ask: false,
            palette: None,
            show_shortcuts: false,
            show_intake: false,
            detail_tab: detail::DetailTab::Overview,
            setup_open: false,
            ask_input,
            ask_filed: HashSet::new(),
            _ask_enter: ask_enter,
            root_focus: cx.focus_handle(),
            _settings_saved: None,
            _settings_ceremonies: None,
            _settings_assumptions: None,
            updater,
            _update_subs,
            _poll,
            _appearance,
            _activation,
            #[cfg(windows)]
            tray: crate::tray::Tray::new(),
        };
        ws.on_close(window, cx);
        ws.prune_missing();
        if !ws.projects.is_empty() {
            ws.open_project(0);
            ws.show_inbox();
        }
        ws
    }

    fn session(&self) -> Option<&Session> {
        self.active.and_then(|i| self.sessions.get(&i))
    }

    /// Is any agent working (a ticket run or the project chat)? An update waits for this.
    fn any_running(&self) -> bool {
        self.sessions.values().any(|s| !s.running.is_empty() || s.asking.is_some())
    }

    /// "Dibber 1.0.1 is available": what's new, Release notes, Dismiss (not
    /// announced again; Settings still offers it) and Update.
    fn toast_update(&mut self, release: &dibber_core::update::Release, window: &mut Window, cx: &mut Context<Self>) {
        let version = release.version.to_string();
        let preview = dibber_core::update::preview(&release.notes, 3);
        let url = release.url.clone();
        let ws = cx.entity().downgrade();
        let up = self.updater.clone();
        let dismiss = (self.updater.clone(), version.clone());
        let note = Notification::new()
            .id1::<UpdateToast>(SharedString::from(version.clone()))
            .title(format!("Dibber {version} is available"))
            .content(move |_, _, cx| {
                let url = url.clone();
                v_flex()
                    .gap_1()
                    .child(div().t_secondary().child(TextView::markdown(
                        "update-toast-notes",
                        if preview.is_empty() { "Bug fixes and improvements.".to_string() } else { preview.clone() },
                    )))
                    .child(
                        h_flex()
                            .gap_3()
                            .child(
                                Button::new("update-toast-notes-link")
                                    .small()
                                    .link()
                                    .label("Release notes")
                                    .on_click(move |_, _, cx| cx.open_url(&url)),
                            )
                            .child(
                                Button::new("update-toast-dismiss")
                                    .small()
                                    .link()
                                    .label("Dismiss")
                                    .on_click(cx.listener(|note, _, window, cx| note.dismiss(window, cx))),
                            ),
                    )
                    .into_any_element()
            })
            .action(move |_, _, cx| {
                let (ws, up) = (ws.clone(), up.clone());
                Button::new("update-toast-go").small().primary().label("Update").on_click(cx.listener(
                    move |note, _, window, cx| {
                        up.update(cx, |u, cx| u.download(cx));
                        // Show the download's progress in Settings > Updates.
                        let _ = ws.update(cx, |ws, cx| {
                            if !ws.show_settings {
                                ws.toggle_settings(window, cx);
                            }
                        });
                        note.dismiss(window, cx);
                    },
                ))
            })
            .on_close(move |_, cx| dismiss.0.update(cx, |u, cx| u.dismiss(&dismiss.1, cx)));
        window.push_notification(note, cx);
    }

    /// You clicked Restart to update: do it once no agent is working.
    fn restart_if_ready(&mut self, cx: &mut Context<Self>) {
        if !self.updater.read(cx).restart_pending || self.any_running() {
            return;
        }
        match self.updater.update(cx, |u, cx| u.install(cx)) {
            // The new version waits for this one to let go.
            Ok(_) => self.quit_all(cx),
            Err(e) => self.notice = Some(format!("Couldn't update: {e}")),
        }
    }

    /// Stop every project's agents, then quit.
    fn quit_all(&mut self, cx: &mut Context<Self>) {
        for s in self.sessions.values() {
            s.send(Command::Shutdown);
        }
        cx.spawn(async move |_, cx| {
            cx.background_executor().timer(Duration::from_millis(500)).await;
            cx.update(|app| app.quit());
        })
        .detach();
    }

    /// Closing the window: with a tray icon (Windows) the window hides and
    /// agents keep working; on macOS the app hides (the Dock brings it
    /// back). Elsewhere Dibber stops its projects and quits.
    fn on_close(&self, window: &mut Window, cx: &mut Context<Self>) {
        let ws = cx.entity().downgrade();
        window.on_window_should_close(cx, move |window, cx| {
            let Some(ws) = ws.upgrade() else { return true };
            ws.update(cx, |ws, cx| {
                #[cfg(target_os = "macos")]
                let _ = &ws;
                #[cfg(windows)]
                if ws.tray.is_some() {
                    crate::tray::hide(window);
                    tray_hint_once();
                    return false;
                }
                #[cfg(target_os = "macos")]
                {
                    let _ = window;
                    cx.hide();
                    return false;
                }
                #[allow(unreachable_code)]
                {
                    let _ = (window, cx);
                    for s in ws.sessions.values() {
                        s.send(Command::Shutdown);
                    }
                    true
                }
            })
        });
    }

    fn toggle_settings(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.show_settings {
            self.show_settings = false;
            cx.notify();
            return;
        }
        self.show_inbox = false;
        let project = self.session().map(|s| s.repo.clone());
        match &self.settings {
            Some(v) => v.update(cx, |v, cx| v.reopen(project, window, cx)),
            None => {
                let updater = self.updater.clone();
                let v = cx.new(|cx| SettingsView::new(project, updater, window, cx));
                // Saved models apply to the next run in every open project.
                self._settings_saved = Some(cx.subscribe(&v, |this, _, _: &SettingsSaved, cx| {
                    for s in this.sessions.values_mut() {
                        s.send(Command::ReloadConfig);
                        s.reload_settings();
                    }
                    if let Ok(g) = GlobalConfig::load_or_init() {
                        this.notify_cfg = g.notify;
                    }
                    this.guide_model_changed();
                    cx.notify();
                }));
                // The Ceremonies button in Settings shows the ceremonies screen.
                self._settings_ceremonies = Some(cx.subscribe(&v, |this, _, _: &OpenCeremonies, cx| {
                    this.show_settings = false;
                    this.view = View::Ceremonies;
                    cx.notify();
                }));
                // Confirm/Reject in the project-wide assumptions list.
                self._settings_assumptions = Some(cx.subscribe(&v, |this, _, e: &ReviewAssumption, _| {
                    if let Some(s) = this.session() {
                        s.send(Command::ReviewAssumption { id: e.id.clone(), confirm: e.confirm });
                    }
                }));
                self.settings = Some(v);
            }
        }
        self.show_settings = true;
        cx.notify();
    }

    fn open_project(&mut self, i: usize) {
        if self.projects.get(i).is_none_or(|p| !p.path.is_dir()) {
            self.prune_missing();
            return;
        }
        self.show_settings = false;
        self.show_inbox = false;
        self.guide.open = false;
        self.active = Some(i);
        self.selected = None;
        self.ensure_session(i);
    }

    /// Start a project's orchestrator if it isn't running, without switching
    /// to it (deciding from the Inbox opens the project in the background).
    fn ensure_session(&mut self, i: usize) -> bool {
        if self.sessions.contains_key(&i) {
            return true;
        }
        let p = &self.projects[i];
        match Session::open(p.name.clone(), p.path.clone()) {
            Ok(s) => {
                self.sessions.insert(i, s);
                self.disk_inbox.remove(&i);
                self.notice = None;
                true
            }
            Err(e) => {
                self.notice = Some(format!("Could not open {}: {e:#}", p.name));
                false
            }
        }
    }

    /// "Open a folder…": pick an existing folder with the system dialog.
    fn pick_project_folder(&mut self, cx: &mut Context<Self>) {
        let rx = cx.prompt_for_paths(PathPromptOptions {
            files: false,
            directories: true,
            multiple: false,
            prompt: Some("Add to Dibber".into()),
        });
        cx.spawn(async move |this, cx| {
            if let Ok(Ok(Some(paths))) = rx.await
                && let Some(path) = paths.into_iter().next()
            {
                let _ = this.update(cx, |ws, cx| {
                    ws.register_project(path);
                    cx.notify();
                });
            }
        })
        .detach();
    }

    /// "Change…": where new projects are created.
    fn pick_new_parent(&mut self, cx: &mut Context<Self>) {
        let rx = cx.prompt_for_paths(PathPromptOptions {
            files: false,
            directories: true,
            multiple: false,
            prompt: Some("Create projects here".into()),
        });
        cx.spawn(async move |this, cx| {
            if let Ok(Ok(Some(paths))) = rx.await
                && let Some(path) = paths.into_iter().next()
            {
                let _ = this.update(cx, |ws, cx| {
                    ws.new_parent = path;
                    cx.notify();
                });
            }
        })
        .detach();
    }

    /// "Create": a new, empty folder that Dibber sets up (git and all, setup.rs).
    fn create_project(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let name = self.new_name.read(cx).value().trim().to_string();
        if let Err(why) = check_project_name(&name) {
            self.notice = Some(why);
            cx.notify();
            return;
        }
        let path = self.new_parent.join(&name);
        if path.is_file() {
            self.notice = Some(format!("{} is a file. Pick another name.", path.display()));
            cx.notify();
            return;
        }
        if let Err(e) = std::fs::create_dir_all(&path) {
            self.notice = Some(format!("Couldn't create {}: {e}", path.display()));
            cx.notify();
            return;
        }
        self.new_name.update(cx, |s, cx| s.set_value("", window, cx));
        self.register_project(path);
        cx.notify();
    }

    /// Add a folder to the project list (once) and open it.
    fn register_project(&mut self, path: PathBuf) {
        let name =
            path.file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_else(|| path.display().to_string());
        let result = GlobalConfig::load_or_init().and_then(|mut g| {
            if !g.projects.iter().any(|p| p.path == path) {
                g.projects.push(ProjectRef { name, path: path.clone() });
                g.save()?;
            }
            Ok(g.projects)
        });
        match result {
            Ok(projects) => {
                self.projects = projects;
                self.adding = false;
                if let Some(parent) = path.parent() {
                    self.new_parent = parent.to_path_buf();
                }
                if let Some(i) = self.projects.iter().position(|p| p.path == path) {
                    self.open_project(i);
                }
            }
            Err(e) => self.notice = Some(format!("Could not save project: {e:#}")),
        }
    }

    /// Forget a project; its files stay where they are.
    fn remove_project(&mut self, i: usize) {
        let Some(p) = self.projects.get(i).cloned() else { return };
        if let Ok(mut g) = GlobalConfig::load_or_init()
            && g.remove_project(&p.path)
            && let Err(e) = g.save()
        {
            self.notice = Some(format!("Could not save project list: {e:#}"));
            return;
        }
        if let Some(s) = self.sessions.remove(&i) {
            s.send(Command::Shutdown);
        }
        // Its containers, networks, volumes and images go too (the sweep only
        // visits open projects). Wait out the orchestrator's drain first.
        let slug = dibber_core::board::slug(&p.name);
        let _ = std::thread::Builder::new().name("dibber-purge".into()).spawn(move || {
            std::thread::sleep(std::time::Duration::from_secs(40));
            dibber_core::toolchain::purge_project(&slug);
        });
        self.projects.remove(i);
        // Everything keyed by project index moves down by one past `i`.
        let shift = |k: usize| if k > i { k - 1 } else { k };
        self.sessions = std::mem::take(&mut self.sessions).into_iter().map(|(k, v)| (shift(k), v)).collect();
        self.disk_inbox = std::mem::take(&mut self.disk_inbox)
            .into_iter()
            .filter(|(k, _)| *k != i)
            .map(|(k, v)| (shift(k), v))
            .collect();
        self.digests = std::mem::take(&mut self.digests)
            .into_iter()
            .filter(|(k, _)| *k != i)
            .map(|(k, v)| (shift(k), v))
            .collect();
        self.home =
            std::mem::take(&mut self.home).into_iter().filter(|(k, _)| *k != i).map(|(k, v)| (shift(k), v)).collect();
        self.inbox_sent = std::mem::take(&mut self.inbox_sent)
            .into_iter()
            .filter(|((k, _), _)| *k != i)
            .map(|((k, id), v)| ((shift(k), id), v))
            .collect();
        self.inbox_focus = self.inbox_focus.take().filter(|(k, _)| *k != i).map(|(k, id)| (shift(k), id));
        self.active = match self.active {
            Some(a) if a == i => {
                self.selected = None;
                // With no projects left, the guide is the way forward.
                self.show_inbox = !self.projects.is_empty();
                None
            }
            a => a.map(shift),
        };
    }

    /// Drop projects whose folder is gone; returns their names.
    fn prune_missing(&mut self) -> Vec<String> {
        let mut gone = vec![];
        while let Some(i) = self.projects.iter().position(|p| !p.path.is_dir()) {
            gone.push(self.projects[i].name.clone());
            self.remove_project(i);
        }
        gone
    }

    fn submit_request(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let text = self.intake_text.read(cx).value().trim().to_string();
        if text.is_empty() {
            return;
        }
        // Left empty, the orchestrator names it from the request's first sentence.
        let title = self.intake_title.read(cx).value().trim().to_string();
        if let Some(s) = self.session() {
            s.send(Command::NewRequest { title, text });
        }
        self.intake_title.update(cx, |s, cx| s.set_value("", window, cx));
        self.intake_text.update(cx, |s, cx| s.set_value("", window, cx));
        self.show_intake = false;
        cx.notify();
    }

    fn reply_text(&self, cx: &App) -> String {
        self.reply.read(cx).value().trim().to_string()
    }

    /// Send a human action for the selected ticket and clear the reply box.
    fn act(&mut self, action: HumanAction, window: &mut Window, cx: &mut Context<Self>) {
        if let (Some(s), Some(id)) = (self.session(), self.selected.clone()) {
            s.send(Command::Human { ticket: id, action });
        }
        self.reply.update(cx, |s, cx| s.set_value("", window, cx));
        self.answer_draft = None;
        cx.notify();
    }

    /// Close the selected ticket without doing it. What you typed in the
    /// reply box, if anything, becomes the reason.
    fn dismiss_button(&self, tip: String, cx: &mut Context<Self>) -> Button {
        Button::new("dismiss").ghost().small().label("Dismiss").tooltip(tip).on_click(cx.listener(
            |this, _, window, cx| {
                let reason = this.reply_text(cx);
                let reason = if reason.is_empty() { "Dismissed by the product manager".to_string() } else { reason };
                this.act(HumanAction::Dismiss { reason }, window, cx)
            },
        ))
    }
}

/// One project on the Home strip.
/// What the Home strip reads from disk for one project, now and then.
struct HomeCache {
    at: Instant,
    /// A closed project's tickets (an open one's are live in its session).
    closed: Option<Vec<Ticket>>,
    /// Tokens agents used today.
    tokens: u64,
    /// Decisions asked of you today.
    asked: usize,
}

struct HomeRow {
    project: usize,
    health: Health,
    /// Tokens agents used today.
    tokens: u64,
    /// Decisions asked of you today.
    asked: usize,
    /// "R-003 likely Tue 14:00, by Wed 10:00 at the latest"
    goal: Option<String>,
}

/// The product manager's answers to one ticket's open questions, as typed so far.
struct AnswerDraft {
    ticket: String,
    questions: Vec<Question>,
    picks: Vec<Option<usize>>,
    notes: Vec<Entity<InputState>>,
}

/// The last `max` characters of `s` (streams can get long).
fn tail(s: &str, max: usize) -> String {
    let n = s.chars().count();
    if n <= max {
        return s.trim().to_string();
    }
    format!("…{}", s.chars().skip(n - max).collect::<String>().trim())
}

/// Multi-line text, one element per line so line breaks are kept.
impl Render for Workspace {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let c = Colors::of(cx);
        let mut main = v_flex().flex_1().h_full().min_w_0().overflow_hidden();
        // Nothing focused (a click on plain text drops focus): the root takes it, so shortcuts still work.
        if window.focused(cx).is_none() {
            window.focus(&self.root_focus, cx);
        }

        if let Some(n) = &self.notice {
            main = main.child(div().px_4().py_2().bg(c.broken).text_color(c.bg).child(n.clone()));
        }

        // Read across projects while every open session is still in the map.
        let inbox_items = self.inbox_items();
        let digests = if self.show_inbox { self.digests() } else { vec![] };
        let home = if self.show_inbox { self.home_rows() } else { vec![] };
        // Temporarily take the session out so we can borrow it while building with `cx`.
        let active = self.active;
        let session = active.and_then(|i| self.sessions.remove(&i));
        let mut detail = None;
        let mut peek = None;
        if session.as_ref().is_some_and(Self::needs_model) && matches!(self.first_run, FirstRun::Idle) {
            self.look_for_servers(cx);
        }
        let settings = self.settings.clone().filter(|_| self.show_settings);
        if self.show_inbox && self.focus_inbox && settings.is_none() {
            self.focus_inbox = false;
            window.focus(&self.inbox_keys, cx);
        }
        match &session {
            _ if self.guide_shown() => main = main.child(self.render_guide(c, cx)),
            _ if settings.is_some() => main = main.children(settings),
            _ if self.show_inbox => {
                let open = active.zip(session.as_ref());
                main = main.child(self.render_inbox(&inbox_items, &digests, &home, open, c, cx))
            }
            Some(s) => {
                main = main.child(self.render_header(s, c, cx));
                // The review screen takes the whole area below the header.
                if self.review.as_ref().is_some_and(|r| self.selected.as_ref() != Some(&r.ticket)) {
                    self.review = None;
                }
                let review = self.render_review(s, c, cx);
                if let Some(screen) = review {
                    main = main.child(screen);
                } else {
                    if Self::needs_model(s) {
                        main = main.child(self.render_choose_model(c, cx));
                    }
                    if let Some(banner) = self.render_model_down(s, c) {
                        main = main.child(banner);
                    }
                    if let Some(banner) = self.render_trunk_red(s, c) {
                        main = main.child(banner);
                    }
                    if let Some(banner) = self.render_merges_wait(s, c) {
                        main = main.child(banner);
                    }
                    if let Some(banner) = self.render_not_isolated(s, c) {
                        main = main.child(banner);
                    }
                    if let Some(banner) = self.render_setup(s, c, cx) {
                        main = main.child(banner);
                    }
                    let first = self.view == View::Board && s.first_request();
                    if self.show_intake || first {
                        main = main.child(self.render_intake(first.then(|| s.examples()), c, cx));
                    }
                    // News and problems are current, never left on screen: news
                    // shows for a minute, a problem for a few (or until you close it).
                    if let Some((err, _)) = s.error.as_ref().filter(|(_, at)| at.elapsed() < STATUS_ERROR_TTL) {
                        main = main.child(
                            h_flex()
                                .px_4()
                                .py_1()
                                .gap_2()
                                .child(div().flex_1().min_w_0().t_tertiary().text_color(c.broken).child(err.clone()))
                                .child(Button::new("dismiss-error").ghost().xsmall().label("✕").on_click(cx.listener(
                                    |this, _, _, cx| {
                                        if let Some(s) = this.active.and_then(|i| this.sessions.get_mut(&i)) {
                                            s.error = None;
                                        }
                                        cx.notify();
                                    },
                                ))),
                        );
                    } else if let Some((info, _)) = s.info.as_ref().filter(|(_, at)| at.elapsed() < STATUS_INFO_TTL) {
                        main = main.child(div().px_4().py_1().t_tertiary().text_color(c.fg2).child(info.clone()));
                    }
                    if s.running.len() > 1 {
                        main = main.child(self.render_running(s, c, cx));
                    }
                    if self.view == View::Board {
                        peek = self.render_peek(s, c, cx);
                    }
                    main = main.child(match self.view {
                        // Ten empty lanes say nothing: the form has the page to itself.
                        View::Board if first && s.tickets.is_empty() => div().flex_1().into_any_element(),
                        View::Board => self.render_board(s, c, cx),
                        View::Forecast => self.render_forecast(s, c, cx),
                        View::Ceremonies => self.render_ceremonies(s, c, cx),
                    });
                    if let Some(t) = self.selected.as_ref().and_then(|id| s.tickets.get(id)) {
                        self.sync_answer_draft(t, window, cx);
                        detail = Some(self.render_detail(s, t, c, cx));
                    }
                }
                // The project chat takes the ticket panel's place while open.
                if self.show_ask {
                    detail = Some(self.render_ask(s, c, cx));
                }
            }
            None => {
                main = main.child(
                    v_flex()
                        .size_full()
                        .items_center()
                        .justify_center()
                        .gap_2()
                        .text_color(c.fg2)
                        .child("Add a project from the sidebar to get started. Any folder works."),
                );
            }
        }
        if let (Some(i), Some(s)) = (active, session) {
            self.sessions.insert(i, s);
        }
        let palette = self.render_palette(c, cx);
        let shortcuts = self.render_shortcuts(c, cx);

        h_flex()
            .size_full()
            .items_stretch()
            .bg(c.bg)
            .text_color(c.fg)
            .t_secondary()
            .relative()
            // Chords (Ctrl+K palette, Ctrl+/ shortcuts...) work from anywhere in the window.
            .track_focus(&self.root_focus)
            .on_key_down(cx.listener(|this, ev: &KeyDownEvent, window, cx| {
                if this.global_key(ev, window, cx) {
                    cx.stop_propagation();
                }
            }))
            .child(self.render_sidebar(inbox_items.len(), c, cx))
            .child(main)
            .children(detail)
            .children(peek)
            .children(palette)
            .children(shortcuts)
    }
}

/// Where "New project" creates folders at first: next to the last project
/// added, else `~/Projects`.
fn default_parent(projects: &[ProjectRef]) -> PathBuf {
    projects
        .iter()
        .rev()
        .find_map(|p| p.path.parent().filter(|d| d.is_dir()).map(PathBuf::from))
        .or_else(|| dirs::home_dir().map(|h| h.join("Projects")))
        .unwrap_or_else(|| PathBuf::from("."))
}

/// A new project's name becomes a folder name.
fn check_project_name(name: &str) -> Result<(), String> {
    if name.is_empty() {
        return Err("Give the new project a name.".into());
    }
    if name.chars().any(|c| matches!(c, '/' | '\\' | ':' | '*' | '?' | '"' | '<' | '>' | '|')) || name.starts_with('.')
    {
        return Err("A project name can't contain / \\ : * ? \" < > | or start with a dot.".into());
    }
    Ok(())
}

/// The first time the window closes to the tray, say so: otherwise it looks
/// like Dibber quit while its agents keep working.
#[cfg(windows)]
fn tray_hint_once() {
    let marker = dibber_core::config::dibber_home().join("tray_hint_seen");
    if marker.exists() {
        return;
    }
    let _ = std::fs::write(&marker, "");
    crate::notify::send(
        "Dibber is still running",
        "Agents keep working in the background. Open Dibber from the tray icon, or quit it there.",
        &DeepLink::Inbox,
    );
}
