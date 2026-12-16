//! Dibber's look: one theme (dark and light) and the tokens screens build on.
//!
//! Screens ask for a role, never a raw value: a colour role from [`Colors`]
//! ("needs you", "secondary text"), a type style from [`Type`], a spacing
//! step from [`space`]. The palette is a warm neutral grey plus four status
//! hues that each mean one thing:
//!
//! - amber: needs you (a decision, a review, a question). Nothing else.
//! - red: broken or stuck (a failing check, a crashed run, an escalation).
//! - blue: agents at work.
//! - green: done or passing.
//!
//! Everything else is grey. Built after Vercel's Geist (roles per step, type
//! roles) and Linear's calmer interface (warm neutrals, dim sidebar, few
//! borders). The typeface is Inter, bundled so every OS looks the same.

use std::borrow::Cow;
use std::rc::Rc;

use dibber_core::config::{GlobalConfig, ThemeChoice};
use gpui_kit::component::{ActiveTheme, Theme, ThemeMode, ThemeSet};
use gpui_kit::*;

const THEME: &str = include_str!("../assets/theme/dibber.json");
const FONTS: [&[u8]; 4] = [
    include_bytes!("../assets/fonts/Inter-Regular.ttf"),
    include_bytes!("../assets/fonts/Inter-Medium.ttf"),
    include_bytes!("../assets/fonts/Inter-SemiBold.ttf"),
    include_bytes!("../assets/fonts/Inter-Bold.ttf"),
];

/// Load Inter and the Dibber theme, then follow the system's light or dark mode.
pub fn init(cx: &mut App) {
    if let Err(e) = cx.text_system().add_fonts(FONTS.iter().map(|f| Cow::Borrowed(*f)).collect()) {
        eprintln!("dibber: couldn't load the Inter font, using the system font: {e:#}");
    }
    match serde_json::from_str::<ThemeSet>(THEME) {
        Ok(set) => {
            for config in set.themes {
                Theme::global_mut(cx).apply_config(&Rc::new(config));
            }
        }
        Err(e) => eprintln!("dibber: the built-in theme didn't parse, using the default: {e:#}"),
    }
    let mode = match cx.window_appearance() {
        WindowAppearance::Light | WindowAppearance::VibrantLight => ThemeMode::Light,
        _ => ThemeMode::Dark,
    };
    Theme::change(mode, None, cx);
}

/// Apply the theme chosen in Settings > Appearance. `System` follows the OS
/// now; the workspace calls this again whenever the OS setting changes.
pub fn apply(choice: ThemeChoice, window: &mut Window, cx: &mut App) {
    match choice {
        ThemeChoice::System => Theme::sync_system_appearance(Some(&mut *window), cx),
        ThemeChoice::Light => Theme::change(ThemeMode::Light, Some(&mut *window), cx),
        ThemeChoice::Dark => Theme::change(ThemeMode::Dark, Some(&mut *window), cx),
    }
    title_bar(window, cx.theme().is_dark());
    cx.refresh_windows();
}

/// Windows draws the title bar itself, light or dark after the OS setting.
/// Make it follow the app's theme instead, so a light app on a dark desktop
/// doesn't get a black bar.
#[cfg(windows)]
fn title_bar(window: &Window, dark: bool) {
    use windows::Win32::Graphics::Dwm::{DWMWA_USE_IMMERSIVE_DARK_MODE, DwmSetWindowAttribute};
    use windows::core::BOOL;
    let Some(hwnd) = crate::tray::hwnd(window) else { return };
    let value = BOOL::from(dark);
    // SAFETY: a live window handle, and a BOOL of the size we pass.
    let set = unsafe {
        DwmSetWindowAttribute(
            hwnd,
            DWMWA_USE_IMMERSIVE_DARK_MODE,
            &value as *const BOOL as *const _,
            std::mem::size_of::<BOOL>() as u32,
        )
    };
    if let Err(e) = set {
        eprintln!("dibber: couldn't set the title bar's light or dark mode: {e}");
    }
}

/// macOS and Linux draw the title bar to match the app already.
#[cfg(not(windows))]
fn title_bar(_window: &Window, _dark: bool) {}

/// The saved theme choice (the OS's, if the config can't be read).
pub fn choice() -> ThemeChoice {
    GlobalConfig::load_or_init().map(|g| g.appearance.theme).unwrap_or_default()
}

/// Colour roles, copied out once per frame (so building a view doesn't hold
/// a borrow of `cx`).
#[derive(Clone, Copy)]
pub struct Colors {
    /// The app background.
    pub bg: Hsla,
    /// Cards, lanes and inputs: one step up from `bg`.
    pub surface: Hsla,
    /// Panels, sheets and popovers.
    pub raised: Hsla,
    /// The sidebar, a notch dimmer than `bg` so content leads.
    pub sidebar: Hsla,
    /// Hover and quiet fills (chips, selected rows).
    pub hover: Hsla,
    /// Pressed or selected.
    pub active: Hsla,
    pub border: Hsla,
    /// A border that must be seen (focus, the selected card).
    pub border_strong: Hsla,
    /// Primary, secondary and tertiary text.
    pub fg: Hsla,
    pub fg2: Hsla,
    pub fg3: Hsla,
    /// Waits on you. The only amber in the app.
    pub needs_you: Hsla,
    /// Broken or stuck.
    pub broken: Hsla,
    /// Agents at work.
    pub working: Hsla,
    /// Done or passing.
    pub done: Hsla,
    pub ring: Hsla,
}

impl Colors {
    pub fn of(cx: &App) -> Self {
        let t = cx.theme();
        let dark = t.is_dark();
        // Tertiary text sits between the secondary text and the background.
        let fg3 = mix(t.muted_foreground, t.background, if dark { 0.38 } else { 0.32 });
        Self {
            bg: t.background,
            surface: t.secondary,
            raised: t.popover,
            sidebar: t.sidebar,
            hover: t.muted,
            active: t.accent,
            border: t.border,
            border_strong: t.list_active_border,
            fg: t.foreground,
            fg2: t.muted_foreground,
            fg3,
            needs_you: t.warning,
            broken: t.danger,
            working: t.info,
            done: t.success,
            ring: t.ring,
        }
    }

    /// A status hue as a quiet fill behind text of that hue.
    pub fn tint(self, hue: Hsla) -> Hsla {
        hue.opacity(0.14)
    }
}

/// `a` moved toward `b` by `t` (0 = a, 1 = b).
fn mix(a: Hsla, b: Hsla, t: f32) -> Hsla {
    let (a, b) = (Rgba::from(a), Rgba::from(b));
    let l = |x: f32, y: f32| x + (y - x) * t;
    Rgba { r: l(a.r, b.r), g: l(a.g, b.g), b: l(a.b, b.b), a: 1. }.into()
}

/// Spacing steps in px: inside a card 4 or 8, between cards 12, between sections 24.
pub mod space {
    /// Between rows of a dense list.
    pub const HAIR: f32 = 2.;
    pub const XS: f32 = 4.;
    /// Inside a chip, and between a dot and its label.
    pub const TIGHT: f32 = 6.;
    pub const S: f32 = 8.;
    pub const M: f32 = 12.;
    pub const L: f32 = 16.;
    pub const XL: f32 = 24.;
    pub const XXL: f32 = 32.;
}

/// Corner radii in px: chips, then rows and cards, then sheets and the palette.
pub mod radius {
    pub const S: f32 = 4.;
    pub const M: f32 = 6.;
    pub const L: f32 = 12.;
}

/// Fixed sizes that recur across screens.
pub mod size {
    /// A clickable row in the sidebar, the settings nav and the Inbox.
    pub const ROW: f32 = 30.;
    /// A status dot.
    pub const DOT: f32 = 7.;
    /// The widest a list page grows, so a row's label and its numbers stay
    /// within one glance on a wide screen.
    pub const PAGE: f32 = 1100.;
}

/// Type roles (after Geist): title 20, heading 16, label 14 (the default),
/// secondary 13, tertiary 12. Nothing is smaller than 12.
pub trait Type: Styled + Sized {
    /// A screen's name.
    fn t_title(self) -> Self {
        self.text_size(px(20.)).line_height(px(26.)).font_weight(FontWeight::SEMIBOLD)
    }
    /// A section or a ticket's title.
    fn t_heading(self) -> Self {
        self.text_size(px(16.)).line_height(px(22.)).font_weight(FontWeight::SEMIBOLD)
    }
    /// The default for UI text.
    fn t_label(self) -> Self {
        self.text_size(px(14.)).line_height(px(20.))
    }
    fn t_strong(self) -> Self {
        self.t_label().font_weight(FontWeight::MEDIUM)
    }
    /// A second line: metadata, hints.
    fn t_secondary(self) -> Self {
        self.text_size(px(13.)).line_height(px(18.))
    }
    /// Dense views only: ids, counts, chips.
    fn t_tertiary(self) -> Self {
        self.text_size(px(12.)).line_height(px(16.))
    }
}

impl<T: Styled> Type for T {}
