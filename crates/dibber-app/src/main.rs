//! Dibber desktop app. All logic lives in `dibber-core`; this crate only draws
//! the board and turns clicks into orchestrator commands.

// A release build on Windows is a GUI app: no console window opens with it.
// Debug builds keep the console for logs.
#![cfg_attr(all(windows, not(debug_assertions)), windows_subsystem = "windows")]

mod instance;
#[cfg(target_os = "macos")]
mod macnotify;
mod notify;
mod session;
mod settings;
mod settings_github;
mod settings_images;
mod theme;
#[cfg(windows)]
mod tray;
mod updater;
#[cfg(windows)]
mod winnotify;
mod workspace;

use dibber_core::deeplink::DeepLink;
use gpui_kit::*;

/// One app id everywhere: window class (Linux .desktop matching), and later
/// notifications, the URL scheme and the macOS bundle.
pub const APP_ID: &str = "dev.loamlabs.dibber";

fn main() {
    // Command-line flags print to the terminal that started us (a GUI app on
    // Windows has none of its own).
    if std::env::args().skip(1).any(|a| a.starts_with('-')) {
        attach_console();
    }
    // `dibber --version`: also the release workflow's smoke test of the binary.
    if std::env::args().skip(1).any(|a| a == "--version" || a == "-V") {
        println!("dibber {}", env!("CARGO_PKG_VERSION"));
        return;
    }
    // `dibber --smoke`: the core end to end, headless, scripted model, no network.
    if std::env::args().skip(1).any(|a| a == "--smoke") {
        match dibber_core::smoke::run() {
            Ok(line) => println!("{line}"),
            Err(e) => {
                eprintln!("{e:#}");
                std::process::exit(1);
            }
        }
        return;
    }
    // `dibber --bench <suite> [--out dir] [--provider scripted]` and
    // `dibber --compare a.jsonl b.jsonl`: headless benchmarks (docs/BENCHMARKS.md).
    let args: Vec<String> = std::env::args().skip(1).collect();
    if let Some(code) = dibber_core::bench::cli(&args) {
        std::process::exit(code);
    }
    // `dibber --report <repo>`: the retro's numbers and prompt sizes, printed.
    if let Some(code) = dibber_core::retro::cli(&args) {
        std::process::exit(code);
    }
    // A `dibber://` URL (toast click, OS URL handler) rides in as an argument.
    let url = std::env::args().skip(1).find(|a| DeepLink::parse(a).is_some());
    #[cfg(windows)]
    winnotify::setup();
    // Already running? Hand over the URL (or just "come forward") and exit.
    if !instance::claim(url.as_deref()) {
        return;
    }
    // Delegate and permission up front, so a click that launched us is delivered.
    #[cfg(target_os = "macos")]
    macnotify::init();
    let app = gpui_kit::application();
    // macOS delivers URL opens as an event, not an argument.
    app.on_open_urls(|urls| urls.into_iter().for_each(instance::push));
    app.run(|cx| {
        gpui_kit::init(cx);
        theme::init(cx);
        let options = WindowOptions {
            window_bounds: Some(WindowBounds::Windowed(Bounds::centered(None, size(px(1600.), px(950.)), cx))),
            titlebar: Some(TitlebarOptions { title: Some("Dibber".into()), ..Default::default() }),
            app_id: Some(APP_ID.into()),
            ..Default::default()
        };
        gpui_kit::open_window(options, cx, |window, cx| cx.new(|cx| workspace::Workspace::new(window, cx)))
            .expect("failed to open window");
    });
}

/// Windows release builds have no console. When started from a terminal for
/// a command-line flag, write to that terminal. Redirected output (CI pipes)
/// already works and is left alone.
#[cfg(windows)]
fn attach_console() {
    use windows::Win32::System::Console::{ATTACH_PARENT_PROCESS, AttachConsole, GetStdHandle, STD_OUTPUT_HANDLE};
    // SAFETY: plain Win32 calls with no pointers.
    unsafe {
        let has_stdout = GetStdHandle(STD_OUTPUT_HANDLE).is_ok_and(|h| !h.is_invalid() && !h.0.is_null());
        if !has_stdout {
            let _ = AttachConsole(ATTACH_PARENT_PROCESS);
        }
    }
}

#[cfg(not(windows))]
fn attach_console() {}
