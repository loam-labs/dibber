//! `dibber://` deep links: what a notification click or an OS URL handler
//! hands the running app. Two shapes only:
//!
//! - `dibber://inbox`
//! - `dibber://ticket/<project>/<T-id>` (the project name is percent-encoded)
//!
//! Anything else is rejected. The text comes from outside the app, so the
//! parser is strict: no query, no fragment, no extra segments, and a project
//! name can never hold a path separator or `..`. The app matches the name
//! against its own project list; it never turns it into a path.

const SCHEME: &str = "dibber://";

/// A `dibber://` link into a project or ticket.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DeepLink {
    Inbox,
    Ticket { project: String, id: String },
}

impl DeepLink {
    /// A link to a ticket in a project.
    pub fn ticket(project: &str, id: &str) -> Self {
        DeepLink::Ticket { project: project.to_string(), id: id.to_string() }
    }

    /// The URL form; `parse` of it gives the same link back.
    pub fn format(&self) -> String {
        match self {
            DeepLink::Inbox => format!("{SCHEME}inbox"),
            DeepLink::Ticket { project, id } => format!("{SCHEME}ticket/{}/{}", encode(project), id),
        }
    }

    /// Parse a `dibber://` URL, or None if it is not one.
    pub fn parse(url: &str) -> Option<Self> {
        let url = url.trim();
        let head = url.get(..SCHEME.len())?;
        if !head.eq_ignore_ascii_case(SCHEME) {
            return None;
        }
        // Windows adds a trailing slash to protocol URLs.
        let rest = &url[SCHEME.len()..];
        let rest = rest.strip_suffix('/').unwrap_or(rest);
        if rest.contains(['?', '#', '\\']) {
            return None;
        }
        let parts: Vec<&str> = rest.split('/').collect();
        match parts.as_slice() {
            [h] if h.eq_ignore_ascii_case("inbox") => Some(DeepLink::Inbox),
            [h, project, id] if h.eq_ignore_ascii_case("ticket") => {
                let project = decode(project)?;
                (valid_project(&project) && valid_id(id)).then(|| DeepLink::Ticket { project, id: id.to_string() })
            }
            _ => None,
        }
    }
}

/// A project name is a label to look up, never a path.
fn valid_project(p: &str) -> bool {
    !p.is_empty() && p != "." && p != ".." && !p.chars().any(|c| c.is_control() || matches!(c, '/' | '\\' | ':'))
}

/// Ticket ids look like `T-001`, `R-012`.
fn valid_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 32
        && !id.starts_with('-')
        && id.chars().all(|c| c.is_ascii_alphanumeric() || c == '-')
}

fn encode(s: &str) -> String {
    let mut out = String::new();
    for b in s.bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~') {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

/// Percent-decode; `None` for a broken escape or bytes that aren't UTF-8.
fn decode(s: &str) -> Option<String> {
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'%' {
            let hex = s.get(i + 1..i + 3)?;
            if !hex.bytes().all(|c| c.is_ascii_hexdigit()) {
                return None;
            }
            out.push(u8::from_str_radix(hex, 16).ok()?);
            i += 3;
        } else {
            out.push(b[i]);
            i += 1;
        }
    }
    String::from_utf8(out).ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn round_trips() {
        for l in [DeepLink::Inbox, DeepLink::ticket("grocery-app", "T-001"), DeepLink::ticket("My App é 1", "R-12")] {
            assert_eq!(DeepLink::parse(&l.format()), Some(l));
        }
        assert_eq!(DeepLink::ticket("My App", "T-1").format(), "dibber://ticket/My%20App/T-1");
    }

    #[test]
    fn tolerates_scheme_case_and_trailing_slash() {
        assert_eq!(DeepLink::parse("DIBBER://inbox/"), Some(DeepLink::Inbox));
        assert_eq!(DeepLink::parse(" dibber://ticket/p/T-1/ "), Some(DeepLink::ticket("p", "T-1")));
    }

    #[test]
    fn rejects_everything_else() {
        for bad in [
            "",
            "dibber:",
            "dibber://",
            "dibber://other",
            "dibber://inbox/extra",
            "dibber://inbox?x=1",
            "dibber://ticket",
            "dibber://ticket/p",
            "dibber://ticket/p/",
            "dibber://ticket//T-1",
            "dibber://ticket/p/T-1/more",
            "dibber://ticket/p/T-1#frag",
            "dibber://ticket/p/T 1",
            "dibber://ticket/p/-1",
            "http://ticket/p/T-1",
            "xdibber://inbox",
            "dibber:/inbox",
        ] {
            assert_eq!(DeepLink::parse(bad), None, "{bad:?}");
        }
    }

    #[test]
    fn project_names_cannot_traverse_paths() {
        for bad in [
            "dibber://ticket/../T-1",
            "dibber://ticket/%2E%2E/T-1",
            "dibber://ticket/%2e/T-1",
            "dibber://ticket/a%2Fb/T-1",
            "dibber://ticket/a%5Cb/T-1",
            "dibber://ticket/a%00b/T-1",
            "dibber://ticket/C%3A/T-1",
            "dibber://ticket/a\\b/T-1",
            "dibber://ticket/%ZZ/T-1",
            "dibber://ticket/%4/T-1",
            "dibber://ticket/%FF/T-1",
        ] {
            assert_eq!(DeepLink::parse(bad), None, "{bad:?}");
        }
    }
}
