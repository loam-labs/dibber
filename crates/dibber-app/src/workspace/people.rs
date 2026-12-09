//! Avatars: a small circle per agent role (its initial in its own color), one
//! for you, one for Dibber. Cards, the ticket header, the conversation and the
//! timeline use them so you can tell at a glance who has what.

use dibber_core::glance::Who;
use dibber_core::workflow::Role;

use super::*;

/// A steady color per role, readable in light and dark mode.
fn role_hue(role: &str) -> f32 {
    match role {
        "refiner" => 0.75,  // violet
        "coder" => 0.58,    // blue
        "reviewer" => 0.08, // orange
        "demo" => 0.45,     // teal
        "assistant" => 0.9, // pink
        _ => 0.33,          // green: ceremonies and the rest
    }
}

/// Circle with one letter. `size` in px.
fn circle(letter: &str, bg: Hsla, size: f32) -> Div {
    div()
        .flex_none()
        .size(px(size))
        .rounded_full()
        .bg(bg)
        .flex()
        .items_center()
        .justify_center()
        .text_color(gpui_kit::white())
        .text_size(px(size * 0.5))
        .font_weight(FontWeight::BOLD)
        .child(letter.to_string())
}

/// An agent by role name (`coder`).
pub(super) fn agent(role: &str, size: f32) -> Div {
    let letter = role.chars().next().map(|c| c.to_ascii_uppercase().to_string()).unwrap_or_default();
    circle(&letter, hsla(role_hue(role), 0.55, 0.48, 1.), size)
}

pub(super) fn you(c: Colors, size: f32) -> Div {
    circle("Y", c.needs_you, size).text_color(gpui_kit::black())
}

pub(super) fn dibber(c: Colors, size: f32) -> Div {
    circle("D", c.fg2, size)
}

/// The avatar for who has a ticket; None for nobody.
pub(super) fn for_who(who: Who, c: Colors, size: f32) -> Option<Div> {
    match who {
        Who::Agent(r) => Some(agent(r.as_str(), size)),
        Who::You => Some(you(c, size)),
        Who::Dibber => Some(dibber(c, size)),
        Who::Nobody => None,
    }
}

/// The avatar for a conversation speaker ("You", "Dibber asks", "Coder").
pub(super) fn for_speaker(speaker: &str, c: Colors, size: f32) -> Div {
    let s = speaker.to_lowercase();
    if s == "you" {
        you(c, size)
    } else if s.starts_with("dibber") {
        dibber(c, size)
    } else {
        agent(s.split_whitespace().next().unwrap_or("agent"), size)
    }
}

/// The role currently on a ticket, if an agent runs on it.
pub(super) fn running_role(s: &Session, id: &str) -> Option<Role> {
    s.running.get(id).map(|p| p.role)
}
