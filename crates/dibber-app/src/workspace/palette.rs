//! Ctrl+K: every command in one searchable list, and the chords that skip it.
//!
//! Chords (Ctrl or Cmd plus a key) work from anywhere, even while typing,
//! because nothing types with Ctrl held. Single letters stay inside lists
//! (the Inbox), where they can't collide with text. Ctrl+/ shows them all.

use gpui_kit::component::IndexPath;
use gpui_kit::component::command::{Command as Palette, CommandItem, CommandState};
use gpui_kit::component::kbd::Kbd;

use super::*;

/// What a palette row or a chord does.
#[derive(Clone, Debug, PartialEq)]
pub(super) enum Cmd {
    Inbox,
    Project(usize),
    Ticket(usize, String),
    NewRequest,
    Ask,
    Settings,
    Board,
    Forecast,
    Ceremonies,
    ReviewChanges,
    Resume,
    Pause,
    StopNow,
    /// Run the app, or open it when it already runs.
    RunApp,
    StopApp,
    Shortcuts,
    /// The first-run guide.
    Guide,
}

/// The chords, shown in the palette and on the Ctrl+/ sheet.
pub(super) const KEYS: [(&str, &str); 12] = [
    ("Ctrl K", "Command palette"),
    ("Ctrl /", "Keyboard shortcuts"),
    ("Ctrl 1", "Inbox"),
    ("Ctrl 2-9", "Projects in sidebar order"),
    ("Ctrl N", "New request"),
    ("Ctrl J", "Ask about the project"),
    ("Ctrl B", "Board"),
    ("Ctrl R", "Run the app, or open it when it runs"),
    ("Ctrl Shift D", "Review the open ticket's changes"),
    ("Ctrl Shift F", "Forecast"),
    ("Ctrl ,", "Settings"),
    ("Esc", "Close the palette, the sheet or the new request"),
];

/// Keys on the board.
pub(super) const BOARD_KEYS: [(&str, &str); 3] = [
    ("Space", "Peek at the card under the pointer, or the open one"),
    ("Enter", "Open the peeked card"),
    ("Esc / Space", "Close the peek"),
];

/// Letters that work inside the Inbox list.
pub(super) const LIST_KEYS: [(&str, &str); 7] = [
    ("J / ↓", "Next item"),
    ("K / ↑", "Previous item"),
    ("1-4", "Pick an option"),
    ("A", "Approve"),
    ("R", "Write a note"),
    ("S", "Snooze until office hours"),
    ("O / Enter", "Open the ticket"),
];

/// The open palette: its state and the command behind each row.
pub(super) struct PaletteOpen {
    state: Entity<CommandState>,
    cmds: Vec<Cmd>,
}

impl Workspace {
    pub(super) fn open_palette(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let state = cx.new(|cx| CommandState::new(window, cx));
        state.update(cx, |s, cx| s.focus(window, cx));
        self.palette = Some(PaletteOpen { state, cmds: vec![] });
        self.show_shortcuts = false;
        cx.notify();
    }

    fn close_palette(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.palette = None;
        window.focus(&self.root_focus, cx);
        cx.notify();
    }

    /// Every command that makes sense right now, with its chord and search words.
    fn palette_rows(&self) -> Vec<(Cmd, String, Option<&'static str>, Vec<String>)> {
        let mut rows = vec![];
        let project = self.active.filter(|_| !self.show_inbox);
        if project.is_some() {
            rows.push((Cmd::NewRequest, "New request".into(), Some("Ctrl N"), vec!["intake".into(), "ask for".into()]));
            rows.push((
                Cmd::Ask,
                "Ask about the project".into(),
                Some("Ctrl J"),
                vec!["chat".into(), "question".into()],
            ));
        }
        if self.selected.is_some() && project.is_some() {
            rows.push((Cmd::ReviewChanges, "Review changes".into(), Some("Ctrl Shift D"), vec!["diff".into()]));
        }
        rows.push((Cmd::Inbox, "Go to Inbox".into(), Some("Ctrl 1"), vec!["decisions".into()]));
        if let Some(s) = project.and_then(|i| self.sessions.get(&i)) {
            rows.push((Cmd::Board, "Go to Board".into(), Some("Ctrl B"), vec![]));
            rows.push((Cmd::Forecast, "Go to Forecast".into(), Some("Ctrl Shift F"), vec!["eta".into()]));
            rows.push((Cmd::Ceremonies, "Go to Ceremonies".into(), None, vec!["retro".into(), "dreamer".into()]));
            let words = || vec!["play".into(), "start".into(), "preview".into(), "server".into(), "try".into()];
            match &s.app.state {
                AppState::Running { .. } => {
                    rows.push((Cmd::RunApp, "Open the app".into(), Some("Ctrl R"), words()));
                    rows.push((Cmd::StopApp, "Stop the app".into(), None, vec!["server".into()]));
                }
                AppState::Starting { .. } => {
                    rows.push((Cmd::StopApp, "Stop the app while it starts".into(), None, vec!["server".into()]))
                }
                _ if s.app.runnable => rows.push((Cmd::RunApp, "Run the app".into(), Some("Ctrl R"), words())),
                _ => {}
            }
            match s.run_state() {
                RunState::Paused => rows.push((Cmd::Resume, "Resume agents".into(), None, vec!["run".into()])),
                RunState::Running => {
                    rows.push((Cmd::Pause, "Pause agents".into(), None, vec!["stop".into()]));
                    rows.push((Cmd::StopNow, "Stop agents now".into(), None, vec!["cancel".into()]));
                }
                RunState::Draining => rows.push((Cmd::StopNow, "Stop agents now".into(), None, vec![])),
            }
        }
        for (i, p) in self.projects.iter().enumerate() {
            let hint = KEY_DIGITS.get(i).copied();
            rows.push((Cmd::Project(i), format!("Open {}", p.name), hint, vec!["project".into()]));
        }
        rows.push((Cmd::Settings, "Open Settings".into(), Some("Ctrl ,"), vec!["preferences".into(), "models".into()]));
        rows.push((Cmd::Shortcuts, "Keyboard shortcuts".into(), Some("Ctrl /"), vec!["keys".into(), "help".into()]));
        let words = vec!["help".into(), "welcome".into(), "docker".into(), "git".into(), "model".into()];
        rows.push((Cmd::Guide, "Open the setup guide".into(), None, words));
        // The active project's open tickets, newest first.
        if let Some(i) = self.active
            && let Some(s) = self.sessions.get(&i)
        {
            let mut tickets: Vec<&Ticket> =
                s.tickets.values().filter(|t| !matches!(t.meta.status, Status::Done | Status::Dismissed)).collect();
            tickets.sort_by_key(|t| std::cmp::Reverse(t.meta.updated));
            for t in tickets.into_iter().take(40) {
                rows.push((
                    Cmd::Ticket(i, t.id().to_string()),
                    format!("{}  {}", t.id(), t.meta.title),
                    None,
                    vec![status_words(t.meta.status)],
                ));
            }
        }
        rows
    }

    /// Do a command, from the palette or a chord.
    pub(super) fn run_cmd(&mut self, cmd: Cmd, window: &mut Window, cx: &mut Context<Self>) {
        let on_project = |this: &mut Self| {
            this.show_inbox = false;
            this.show_settings = false;
            this.guide.open = false;
            this.active.is_some()
        };
        match cmd {
            Cmd::Inbox => self.show_inbox(),
            Cmd::Project(i) => {
                self.open_project(i);
                self.show_inbox = false;
                self.show_settings = false;
            }
            Cmd::Ticket(i, id) => self.open_item(i, id),
            Cmd::NewRequest => {
                if on_project(self) {
                    self.show_ask = false;
                    self.show_intake = true;
                    window.focus(&self.intake_text.focus_handle(cx), cx);
                }
            }
            Cmd::Ask => {
                if on_project(self) {
                    self.toggle_ask(window, cx);
                }
            }
            Cmd::Settings => {
                if !self.show_settings {
                    self.toggle_settings(window, cx);
                }
            }
            Cmd::Board | Cmd::Forecast | Cmd::Ceremonies => {
                if on_project(self) {
                    self.view = match cmd {
                        Cmd::Forecast => View::Forecast,
                        Cmd::Ceremonies => View::Ceremonies,
                        _ => View::Board,
                    };
                }
            }
            Cmd::ReviewChanges => {
                if on_project(self) && self.selected.is_some() {
                    self.open_review(window, cx);
                }
            }
            Cmd::Resume => {
                if let Some(s) = self.session() {
                    s.send(Command::ReloadConfig);
                    s.send(Command::SetPaused(false));
                }
            }
            Cmd::Pause => {
                if let Some(s) = self.session() {
                    s.send(Command::SetPaused(true));
                }
            }
            Cmd::StopNow => {
                if let Some(s) = self.session() {
                    s.send(Command::StopNow);
                }
            }
            Cmd::RunApp => {
                if on_project(self)
                    && let Some(s) = self.session()
                {
                    match &s.app.state {
                        AppState::Running { url, .. } => cx.open_url(url),
                        AppState::Starting { .. } => {}
                        _ if s.app.runnable => s.send(Command::RunApp { ticket: None }),
                        _ => {}
                    }
                }
            }
            Cmd::StopApp => {
                if let Some(s) = self.session() {
                    s.send(Command::StopApp);
                }
            }
            Cmd::Shortcuts => self.show_shortcuts = true,
            Cmd::Guide => {
                self.show_inbox = false;
                self.show_settings = false;
                self.guide.open = true;
                self.look_at_tools(cx);
            }
        }
        cx.notify();
    }

    /// Chords from anywhere in the window. True when the key was ours.
    pub(super) fn global_key(&mut self, ev: &KeyDownEvent, window: &mut Window, cx: &mut Context<Self>) -> bool {
        let k = &ev.keystroke;
        if self.peek_key(ev, window, cx) {
            return true;
        }
        if k.key == "escape" {
            if self.palette.is_some() {
                self.close_palette(window, cx);
                return true;
            }
            if self.show_shortcuts || self.show_intake {
                self.show_shortcuts = false;
                self.show_intake = false;
                window.focus(&self.root_focus, cx);
                cx.notify();
                return true;
            }
            return false;
        }
        let m = &k.modifiers;
        if !(m.control || m.platform) || m.alt {
            return false;
        }
        let cmd = match (k.key.as_str(), m.shift) {
            ("k", false) => {
                if self.palette.is_some() {
                    self.close_palette(window, cx);
                } else {
                    self.open_palette(window, cx);
                }
                return true;
            }
            ("/", _) => {
                self.show_shortcuts = !self.show_shortcuts;
                cx.notify();
                return true;
            }
            ("1", false) => Cmd::Inbox,
            (d @ ("2" | "3" | "4" | "5" | "6" | "7" | "8" | "9"), false) => {
                let i = d.parse::<usize>().unwrap_or(2) - 2;
                if i >= self.projects.len() {
                    return false;
                }
                Cmd::Project(i)
            }
            ("n", false) => Cmd::NewRequest,
            ("j", false) => Cmd::Ask,
            ("b", false) => Cmd::Board,
            ("r", false) => Cmd::RunApp,
            (",", false) => Cmd::Settings,
            ("d", true) => Cmd::ReviewChanges,
            ("f", true) => Cmd::Forecast,
            _ => return false,
        };
        self.palette = None;
        self.run_cmd(cmd, window, cx);
        true
    }

    /// The palette over everything, when open.
    pub(super) fn render_palette(&mut self, c: Colors, cx: &mut Context<Self>) -> Option<AnyElement> {
        let rows = self.palette_rows();
        let open = self.palette.as_mut()?;
        open.cmds = rows.iter().map(|r| r.0.clone()).collect();
        let cmds = open.cmds.clone();
        let state = open.state.clone();
        let items = rows.into_iter().map(|(_, label, hint, words)| {
            let shown = label.clone();
            CommandItem::new().label(label).keywords(words).child(move |_, _| {
                h_flex()
                    .w_full()
                    .gap_2()
                    .child(div().flex_1().min_w_0().truncate().t_label().child(shown.clone()))
                    .children(hint.map(|h| div().flex_none().t_tertiary().text_color(c.fg3).child(h)))
            })
        });
        let me = cx.entity().downgrade();
        let me_cancel = me.clone();
        let palette = Palette::new(&state)
            .items(items)
            .placeholder("Type a command, a ticket or a project…")
            .max_h(px(420.))
            .on_confirm(move |ix: IndexPath, window, cx| {
                let Some(cmd) = cmds.get(ix.row).cloned() else { return };
                let _ = me.update(cx, |this, cx| {
                    this.close_palette(window, cx);
                    this.run_cmd(cmd, window, cx);
                });
            })
            .on_cancel(move |window, cx| {
                let _ = me_cancel.update(cx, |this, cx| this.close_palette(window, cx));
            });
        Some(overlay(
            "palette-overlay",
            div().w(px(560.)).rounded(px(radius::L)).bg(c.raised).border_1().border_color(c.border).child(palette),
            c,
            cx.listener(|this, _: &MouseDownEvent, window, cx| this.close_palette(window, cx)),
        ))
    }

    /// The Ctrl+/ sheet: every chord and the list letters.
    pub(super) fn render_shortcuts(&self, c: Colors, cx: &mut Context<Self>) -> Option<AnyElement> {
        if !self.show_shortcuts {
            return None;
        }
        let row = |key: &str, what: &str| {
            h_flex()
                .py(px(space::XS))
                .gap_3()
                .child(div().flex_1().t_label().child(what.to_string()))
                .child(h_flex().gap_1().children(key.split(' ').map(|k| Kbd::label(k.to_string()))))
        };
        let card = v_flex()
            .w(px(520.))
            .p(px(space::XL))
            .gap(px(space::M))
            .rounded(px(radius::L))
            .bg(c.raised)
            .border_1()
            .border_color(c.border)
            .child(div().t_heading().child("Keyboard shortcuts"))
            .child(v_flex().children(KEYS.iter().map(|(k, w)| row(k, w))))
            .child(div().t_secondary().text_color(c.fg2).child("On the board"))
            .child(v_flex().children(BOARD_KEYS.iter().map(|(k, w)| row(k, w))))
            .child(div().t_secondary().text_color(c.fg2).child("In the Inbox"))
            .child(v_flex().children(LIST_KEYS.iter().map(|(k, w)| row(k, w))));
        Some(overlay(
            "shortcuts-overlay",
            card,
            c,
            cx.listener(|this, _: &MouseDownEvent, _, cx| {
                this.show_shortcuts = false;
                cx.notify();
            }),
        ))
    }
}

/// "Ctrl 2" for the first project, up to "Ctrl 9".
const KEY_DIGITS: [&str; 8] = ["Ctrl 2", "Ctrl 3", "Ctrl 4", "Ctrl 5", "Ctrl 6", "Ctrl 7", "Ctrl 8", "Ctrl 9"];

/// A dimmed layer over the window with `content` near the top; a click
/// outside the content closes it.
pub(super) fn overlay(
    id: &'static str,
    content: impl IntoElement,
    c: Colors,
    close: impl Fn(&MouseDownEvent, &mut Window, &mut App) + 'static,
) -> AnyElement {
    div()
        .id(id)
        .absolute()
        .inset_0()
        .flex()
        .justify_center()
        .items_start()
        .pt(px(120.))
        .bg(c.bg.opacity(0.6))
        .occlude()
        .on_mouse_down(MouseButton::Left, close)
        .child(div().on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation()).child(content))
        .into_any_element()
}
