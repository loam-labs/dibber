//! The system tray icon (Windows): Dibber keeps running when you close its
//! window, so agents can work in the background.
//!
//! Closing the window hides it. The tray icon brings it back (click), and its
//! menu has Open, Pause all, Resume all and Quit. Events are read by the
//! workspace's poll loop, so nothing here needs its own thread.

use gpui_kit::Window;
use raw_window_handle::{HasWindowHandle, RawWindowHandle};
use tray_icon::menu::{Menu, MenuEvent, MenuId, MenuItem, PredefinedMenuItem};
use tray_icon::{Icon, MouseButton, MouseButtonState, TrayIcon, TrayIconBuilder, TrayIconEvent};
use windows::Win32::Foundation::HWND;
use windows::Win32::UI::WindowsAndMessaging::{SW_HIDE, SW_SHOW, SetForegroundWindow, ShowWindow};

/// What the tray asked for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Action {
    Open,
    PauseAll,
    ResumeAll,
    Quit,
}

pub struct Tray {
    _icon: TrayIcon,
    open: MenuId,
    pause: MenuId,
    resume: MenuId,
    quit: MenuId,
}

impl Tray {
    /// The tray icon, or None if Windows refused it (then closing quits).
    pub fn new() -> Option<Self> {
        let open = MenuItem::new("Open Dibber", true, None);
        let pause = MenuItem::new("Pause all agents", true, None);
        let resume = MenuItem::new("Resume all agents", true, None);
        let quit = MenuItem::new("Quit Dibber", true, None);
        let menu = Menu::new();
        menu.append_items(&[
            &open,
            &PredefinedMenuItem::separator(),
            &pause,
            &resume,
            &PredefinedMenuItem::separator(),
            &quit,
        ])
        .ok()?;
        // Resource 1 is the app icon embedded by build.rs (dibber.rc).
        let icon = Icon::from_resource(1, Some((32, 32))).ok()?;
        let tray = TrayIconBuilder::new()
            .with_icon(icon)
            .with_tooltip("Dibber")
            .with_menu(Box::new(menu))
            .with_menu_on_left_click(false)
            .build()
            .ok()?;
        Some(Self {
            _icon: tray,
            open: open.into_id(),
            pause: pause.into_id(),
            resume: resume.into_id(),
            quit: quit.into_id(),
        })
    }

    /// Clicks since the last call.
    pub fn poll(&self) -> Vec<Action> {
        let mut out = vec![];
        while let Ok(e) = TrayIconEvent::receiver().try_recv() {
            match e {
                TrayIconEvent::Click { button: MouseButton::Left, button_state: MouseButtonState::Up, .. }
                | TrayIconEvent::DoubleClick { button: MouseButton::Left, .. } => out.push(Action::Open),
                _ => {}
            }
        }
        while let Ok(e) = MenuEvent::receiver().try_recv() {
            let id = e.id();
            if *id == self.open {
                out.push(Action::Open);
            } else if *id == self.pause {
                out.push(Action::PauseAll);
            } else if *id == self.resume {
                out.push(Action::ResumeAll);
            } else if *id == self.quit {
                out.push(Action::Quit);
            }
        }
        out.dedup();
        out
    }
}

pub(crate) fn hwnd(window: &Window) -> Option<HWND> {
    match HasWindowHandle::window_handle(window).ok()?.as_raw() {
        RawWindowHandle::Win32(h) => Some(HWND(h.hwnd.get() as *mut _)),
        _ => None,
    }
}

/// Take the window off the screen and the taskbar; the app keeps running.
pub fn hide(window: &Window) {
    if let Some(h) = hwnd(window) {
        // SAFETY: a live window handle owned by this process.
        unsafe {
            let _ = ShowWindow(h, SW_HIDE);
        }
    }
}

/// Bring a hidden (or background) window back to the front.
pub fn show(window: &mut Window) {
    if let Some(h) = hwnd(window) {
        // SAFETY: a live window handle owned by this process.
        unsafe {
            let _ = ShowWindow(h, SW_SHOW);
            let _ = SetForegroundWindow(h);
        }
    }
    window.activate_window();
}
