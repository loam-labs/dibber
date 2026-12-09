//! One running Dibber. A second launch (an OS URL handler, a clicked toast)
//! hands its `dibber://` URL to the first over a loopback socket and exits.
//!
//! The running app listens on 127.0.0.1 on a free port and writes
//! `<~/.dibber>/instance` as `<port> <token>`. A second launch reads it,
//! connects, sends `<token>\t<url>\n` and waits for `ok`. The token keeps other
//! local programs from poking the app (the file is in your home folder). A
//! stale file (the app crashed) just fails to connect, and the new launch
//! takes over. Std only, so the same code runs on every OS.
//!
//! URLs land in a queue the window drains; nothing here touches tickets.

use dibber_core::config::dibber_home;
use std::collections::VecDeque;
use std::io::{BufRead, BufReader, Write};
use std::net::{Ipv4Addr, SocketAddr, TcpListener, TcpStream};
use std::path::PathBuf;
use std::sync::Mutex;
use std::time::Duration;

static QUEUE: Mutex<VecDeque<String>> = Mutex::new(VecDeque::new());

/// Queue a URL for the window (from another launch, or the OS on macOS).
pub fn push(url: String) {
    QUEUE.lock().unwrap_or_else(|e| e.into_inner()).push_back(url);
}

/// Everything queued since the last call.
pub fn take() -> Vec<String> {
    QUEUE.lock().unwrap_or_else(|e| e.into_inner()).drain(..).collect()
}

fn info_path() -> PathBuf {
    dibber_home().join("instance")
}

/// Become the one running instance, or hand `url` to the one that is.
/// Returns false when another instance took the hand-off: exit then.
pub fn claim(url: Option<&str>) -> bool {
    // Started by an update: the old version is still quitting. Wait for it to
    // stop answering (up to 10s) rather than hand over to it.
    if std::env::var_os(dibber_core::update::RELAUNCH_ENV).is_some() {
        if let Some((port, _)) = read_info() {
            let addr = SocketAddr::from((Ipv4Addr::LOCALHOST, port));
            for _ in 0..50 {
                if TcpStream::connect_timeout(&addr, Duration::from_millis(200)).is_err() {
                    break;
                }
                std::thread::sleep(Duration::from_millis(200));
            }
        }
    } else if read_info().is_some_and(|(port, token)| forward(port, &token, url.unwrap_or(""))) {
        return false;
    }
    // Nobody answered: we are the instance. If we can't listen, run anyway.
    if let Some(u) = url {
        push(u.to_string());
    }
    let _ = listen();
    true
}

fn read_info() -> Option<(u16, String)> {
    let text = std::fs::read_to_string(info_path()).ok()?;
    let (port, token) = text.trim().split_once(' ')?;
    Some((port.parse().ok()?, token.to_string()))
}

fn forward(port: u16, token: &str, url: &str) -> bool {
    let addr = SocketAddr::from((Ipv4Addr::LOCALHOST, port));
    let Ok(mut s) = TcpStream::connect_timeout(&addr, Duration::from_millis(500)) else {
        return false;
    };
    let _ = s.set_read_timeout(Some(Duration::from_secs(2)));
    let _ = s.set_write_timeout(Some(Duration::from_secs(2)));
    let url = url.replace(['\n', '\r', '\t'], "");
    if writeln!(s, "{token}\t{url}").is_err() {
        return false;
    }
    let mut reply = String::new();
    BufReader::new(s).read_line(&mut reply).is_ok() && reply.trim() == "ok"
}

fn listen() -> std::io::Result<()> {
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))?;
    let port = listener.local_addr()?.port();
    let token = new_token();
    let path = info_path();
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    std::fs::write(&path, format!("{port} {token}"))?;
    std::thread::spawn(move || {
        for conn in listener.incoming().flatten() {
            handle(conn, &token);
        }
    });
    Ok(())
}

fn handle(mut conn: TcpStream, token: &str) {
    let _ = conn.set_read_timeout(Some(Duration::from_secs(2)));
    let mut line = String::new();
    // A line is at most a URL; don't read unbounded input.
    let mut reader = BufReader::new(std::io::Read::take(&conn, 4096));
    if reader.read_line(&mut line).is_err() {
        return;
    }
    // Trim only the newline: an empty URL leaves `<token>\t` and the tab must stay.
    let Some((t, url)) = line.trim_end_matches(['\r', '\n']).split_once('\t') else {
        return;
    };
    if t != token {
        return;
    }
    // An empty URL just means "bring the window forward".
    push(url.to_string());
    let _ = conn.write_all(b"ok\n");
}

/// Unpredictable enough for a same-user loopback handshake: the std hasher is
/// randomly keyed per process.
fn new_token() -> String {
    use std::hash::{BuildHasher, Hasher};
    let mut out = String::new();
    for i in 0..4u64 {
        let mut h = std::collections::hash_map::RandomState::new().build_hasher();
        h.write_u64(i);
        h.write_u128(std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_nanos()));
        out.push_str(&format!("{:016x}", h.finish()));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn forwards_with_the_right_token_only() {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let port = listener.local_addr().unwrap().port();
        std::thread::spawn(move || {
            for conn in listener.incoming().flatten() {
                handle(conn, "secret");
            }
        });
        assert!(forward(port, "secret", "dibber://inbox"));
        assert!(!forward(port, "wrong", "dibber://ticket/x/T-9"));
        // The queue is process-wide and tests run in parallel: ignore empty "come forward" pushes.
        let got: Vec<String> = take().into_iter().filter(|u| !u.is_empty()).collect();
        assert_eq!(got, vec!["dibber://inbox".to_string()]);
    }

    #[test]
    fn empty_url_still_hands_off() {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let port = listener.local_addr().unwrap().port();
        std::thread::spawn(move || {
            for conn in listener.incoming().flatten() {
                handle(conn, "secret");
            }
        });
        assert!(forward(port, "secret", ""));
    }

    #[test]
    fn dead_port_is_not_an_instance() {
        let port = {
            let l = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
            l.local_addr().unwrap().port()
        };
        assert!(!forward(port, "t", ""));
    }
}
