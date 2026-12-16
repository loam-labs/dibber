//! Settings > GitHub: is this machine signed in to GitHub (through the `gh`
//! CLI, which Dibber uses for pull requests), and one button to fix it.
//! Signing in opens a terminal with `gh auth login --web`; Settings checks
//! again every few seconds until it sees you signed in.

use std::time::{Duration, Instant};

use dibber_core::github::{self, Account};
use gpui_kit::component::ActiveTheme;
use gpui_kit::component::button::{Button, ButtonVariants};
use gpui_kit::component::{Sizable, h_flex, v_flex};
use gpui_kit::prelude::FluentBuilder;
use gpui_kit::*;

use crate::settings::SettingsView;
use crate::theme::Type;

/// How long Settings keeps checking after you start signing in.
const WATCH: Duration = Duration::from_secs(180);

/// The card's state, kept on `SettingsView`.
#[derive(Default)]
pub struct GitHubCard {
    /// None until the first check comes back.
    pub account: Option<Account>,
    checking: bool,
    /// Signing in started at: check again until signed in or `WATCH` passed.
    watching: Option<Instant>,
}

impl SettingsView {
    /// Ask `gh` again, off the UI thread.
    pub(crate) fn check_github(&mut self, cx: &mut Context<Self>) {
        if self.github.checking {
            return;
        }
        self.github.checking = true;
        cx.spawn(async move |this, cx| {
            let account = cx.background_executor().spawn(async { github::account() }).await;
            let _ = this.update(cx, |v, cx| {
                v.github.checking = false;
                if matches!(account, Account::SignedIn(_)) {
                    v.github.watching = None;
                }
                v.github.account = Some(account);
                cx.notify();
            });
            // While you sign in, look again every few seconds.
            let watching = this.read_with(cx, |v, _| v.github.watching.is_some_and(|w| w.elapsed() < WATCH));
            if watching.unwrap_or(false) {
                cx.background_executor().timer(Duration::from_secs(4)).await;
                let _ = this.update(cx, |v, cx| v.check_github(cx));
            }
        })
        .detach();
    }

    pub(crate) fn render_github(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let t = cx.theme().clone();
        let card = crate::settings::section("GitHub", &t);
        let muted = |s: &str| div().t_secondary().text_color(t.muted_foreground).child(s.to_string());
        let again =
            Button::new("gh-check").small().ghost().label("Check again").on_click(cx.listener(|v, _, _, cx| {
                v.check_github(cx);
                cx.notify();
            }));
        let body = match &self.github.account {
            None => h_flex().child(muted("Checking…")),
            Some(Account::SignedIn(user)) => h_flex()
                .gap_2()
                .items_center()
                .child(div().text_color(t.success).child("●"))
                .child(div().t_secondary().child(format!("Signed in as {user}")))
                .child(again),
            Some(Account::NoCli) => h_flex()
                .gap_2()
                .items_center()
                .child(div().text_color(t.warning).child("●"))
                .child(div().t_secondary().child(
                    "Install the GitHub CLI to merge through pull requests. Until then, work merges on this computer.",
                ))
                .child(
                    Button::new("gh-install")
                        .small()
                        .primary()
                        .label("Install GitHub CLI")
                        .on_click(|_, _, cx| cx.open_url("https://cli.github.com/")),
                )
                .child(again),
            Some(Account::SignedOut) => {
                let watching = self.github.watching.is_some_and(|w| w.elapsed() < WATCH);
                h_flex()
                    .gap_2()
                    .items_center()
                    .child(div().text_color(t.warning).child("●"))
                    .child(
                        div()
                            .t_secondary()
                            .child("Sign in to merge through pull requests. Until then, work merges on this computer."),
                    )
                    .child(Button::new("gh-sign-in").small().primary().label("Sign in to GitHub").on_click(
                        cx.listener(|v, _, _, cx| {
                            open_terminal(github::SIGN_IN);
                            v.github.watching = Some(Instant::now());
                            v.check_github(cx);
                            cx.notify();
                        }),
                    ))
                    .when(watching, |d| d.child(muted("Finish signing in from the terminal and browser.")))
                    .when(!watching, |d| d.child(again))
            }
        };
        card.child(body).child(v_flex().when(matches!(self.github.account, Some(Account::SignedOut)), |d| {
            d.child(muted(&format!("Or run {} yourself.", github::SIGN_IN)))
        }))
    }
}

/// Open a terminal window running `command` (it stays open afterwards).
fn open_terminal(command: &str) {
    #[cfg(windows)]
    let _ = dibber_core::proc::command("cmd").args(["/c", "start", "Sign in to GitHub", "cmd", "/k", command]).spawn();
    #[cfg(target_os = "macos")]
    let _ = dibber_core::proc::command("osascript")
        .args([
            "-e",
            &format!("tell application \"Terminal\" to do script \"{command}\""),
            "-e",
            "tell application \"Terminal\" to activate",
        ])
        .spawn();
    #[cfg(all(unix, not(target_os = "macos")))]
    let _ = dibber_core::proc::command("x-terminal-emulator")
        .args(["-e", "sh", "-c", &format!("{command}; echo; echo Done. Press Enter to close.; read _")])
        .spawn();
}
