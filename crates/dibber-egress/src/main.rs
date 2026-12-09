//! `dibber-egress`: the allowlist proxy a ticket's containers reach the
//! internet through. std only, one thread per connection.
//!
//! ```text
//! dibber-egress [--listen 0.0.0.0:3128] [--allow-file hosts.txt]
//!               [--forward <hostport>:<container>:<port>]... [host | *.suffix]...
//! ```
//!
//! `--forward` is a plain TCP forwarder: it listens on `<hostport>` and copies
//! both ways to `<container>:<port>`. Docker publishes no ports from an
//! internal network, so the sidecar (which is on the bridge) publishes them
//! and forwards to the toolchain container, keeping app servers reachable.
//!
//! - `CONNECT host:443` is tunnelled; plain `http://host[:80]/...` is
//!   forwarded. Everything else (other ports, other schemes) is refused.
//! - A host is allowed when it equals a listed host or, for `*.example.com`,
//!   is a subdomain of it (not `example.com` itself: list that too).
//! - A refusal answers 403 and prints `blocked: <host>` on stdout, which
//!   Dibber reads from the container's logs and shows to the coder.

use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::Arc;

/// The hosts that may be reached.
struct Allow(Vec<String>);

impl Allow {
    fn new(patterns: impl IntoIterator<Item = String>) -> Self {
        Allow(patterns.into_iter().map(|p| p.trim().trim_end_matches('.').to_ascii_lowercase()).collect())
    }

    fn allows(&self, host: &str) -> bool {
        let host = host.trim_end_matches('.').to_ascii_lowercase();
        self.0.iter().any(|p| match p.strip_prefix("*.") {
            Some(suffix) => host.len() > suffix.len() + 1 && host.ends_with(&format!(".{suffix}")),
            None => *p == host,
        })
    }
}

/// What a client asked for.
#[derive(Debug, PartialEq)]
struct Target {
    host: String,
    port: u16,
    /// `CONNECT` (a tunnel), else a plain `http://` request to forward.
    connect: bool,
    /// For a forwarded request: its path (and query) at the origin.
    path: String,
    method: String,
}

/// `host`, `host:port` or `[v6]:port` -> (host, port).
fn split_host_port(s: &str, default: u16) -> Option<(String, u16)> {
    let (host, port) = match s.rsplit_once(':') {
        Some((h, p)) if !p.contains(']') => (h, p.parse().ok()?),
        _ => (s, default),
    };
    let host = host.trim_start_matches('[').trim_end_matches(']');
    (!host.is_empty()).then(|| (host.to_string(), port))
}

/// `CONNECT host:443 HTTP/1.1` or `GET http://host/path HTTP/1.1`.
fn parse_request_line(line: &str) -> Option<Target> {
    let mut parts = line.split_whitespace();
    let (method, uri, version) = (parts.next()?, parts.next()?, parts.next()?);
    if !version.starts_with("HTTP/") {
        return None;
    }
    if method.eq_ignore_ascii_case("CONNECT") {
        let (host, port) = split_host_port(uri, 443)?;
        return Some(Target { host, port, connect: true, path: String::new(), method: method.into() });
    }
    let rest = uri.strip_prefix("http://")?;
    let (authority, path) = match rest.find('/') {
        Some(i) => (&rest[..i], &rest[i..]),
        None => (rest, "/"),
    };
    let (host, port) = split_host_port(authority, 80)?;
    Some(Target { host, port, connect: false, path: path.into(), method: method.into() })
}

/// The proxy's port policy: tunnels to 443, plain HTTP to 80.
fn port_ok(t: &Target) -> bool {
    t.port == if t.connect { 443 } else { 80 }
}

/// Read the request head (up to the blank line). Returns it and any body bytes read past it.
fn read_head(stream: &mut TcpStream) -> Option<(String, Vec<u8>)> {
    let mut buf = Vec::new();
    let mut chunk = [0u8; 4096];
    while buf.len() < 16 * 1024 {
        let n = stream.read(&mut chunk).ok().filter(|n| *n > 0)?;
        buf.extend_from_slice(&chunk[..n]);
        if let Some(end) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
            let head = String::from_utf8_lossy(&buf[..end]).into_owned();
            return Some((head, buf[end + 4..].to_vec()));
        }
    }
    None
}

/// Copy both ways until either side closes.
fn pipe(a: TcpStream, b: TcpStream) {
    let (mut a_in, mut b_out) = (a.try_clone().unwrap(), b.try_clone().unwrap());
    let up = std::thread::spawn(move || {
        let _ = std::io::copy(&mut a_in, &mut b_out);
        let _ = b_out.shutdown(std::net::Shutdown::Write);
    });
    let (mut b_in, mut a_out) = (b, a);
    let _ = std::io::copy(&mut b_in, &mut a_out);
    let _ = a_out.shutdown(std::net::Shutdown::Write);
    let _ = up.join();
}

/// `4001:dibber-app-t-1-dev:4001` -> (4001, "dibber-app-t-1-dev", 4001).
fn parse_forward(spec: &str) -> Option<(u16, String, u16)> {
    let mut p = spec.splitn(3, ':');
    let (listen, host, port) = (p.next()?.parse().ok()?, p.next()?.to_string(), p.next()?.parse().ok()?);
    (!host.is_empty()).then_some((listen, host, port))
}

/// Listen on `listen` and copy each connection to `host:port`.
fn forward(listen: u16, host: String, port: u16) {
    let listener = TcpListener::bind(("0.0.0.0", listen)).unwrap_or_else(|e| panic!("listening on {listen}: {e}"));
    std::thread::spawn(move || {
        for client in listener.incoming().flatten() {
            let host = host.clone();
            std::thread::spawn(move || {
                if let Ok(upstream) = TcpStream::connect((host.as_str(), port)) {
                    pipe(client, upstream);
                }
            });
        }
    });
}

fn refuse(client: &mut TcpStream, why: &str) {
    let body = format!("{why}\n");
    let _ = write!(
        client,
        "HTTP/1.1 403 Forbidden\r\nContent-Type: text/plain\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
}

fn handle(mut client: TcpStream, allow: &Allow) {
    let Some((head, mut rest)) = read_head(&mut client) else { return };
    let mut lines = head.lines();
    let Some(target) = lines.next().and_then(parse_request_line) else {
        return refuse(&mut client, "dibber-egress: only CONNECT and http:// proxy requests");
    };
    if !allow.allows(&target.host) || !port_ok(&target) {
        println!("blocked: {}", target.host);
        let _ = std::io::stdout().flush();
        return refuse(&mut client, &format!("dibber-egress: blocked: {}", target.host));
    }
    let Ok(mut upstream) = TcpStream::connect((target.host.as_str(), target.port)) else {
        let _ = write!(client, "HTTP/1.1 502 Bad Gateway\r\nContent-Length: 0\r\nConnection: close\r\n\r\n");
        return;
    };
    if target.connect {
        if write!(client, "HTTP/1.1 200 Connection Established\r\n\r\n").is_err() {
            return;
        }
        let _ = upstream.write_all(&std::mem::take(&mut rest)); // nothing yet, normally
    } else {
        // Origin-form request line; one request per connection.
        let mut out = format!("{} {} HTTP/1.1\r\n", target.method, target.path);
        for l in lines {
            let name = l.split(':').next().unwrap_or("").to_ascii_lowercase();
            if !matches!(name.as_str(), "connection" | "proxy-connection" | "keep-alive") {
                out.push_str(&format!("{l}\r\n"));
            }
        }
        out.push_str("Connection: close\r\n\r\n");
        if upstream.write_all(out.as_bytes()).and_then(|_| upstream.write_all(&rest)).is_err() {
            return;
        }
    }
    pipe(client, upstream);
}

fn main() {
    let mut listen = "0.0.0.0:3128".to_string();
    let mut patterns = vec![];
    let mut args = std::env::args().skip(1);
    while let Some(a) = args.next() {
        match a.as_str() {
            "--listen" => listen = args.next().expect("--listen needs an address"),
            "--allow-file" => {
                let path = args.next().expect("--allow-file needs a path");
                let text = std::fs::read_to_string(&path).unwrap_or_else(|e| panic!("reading {path}: {e}"));
                let lines = text.lines().map(str::trim).filter(|l| !l.is_empty() && !l.starts_with('#'));
                patterns.extend(lines.map(String::from));
            }
            "--forward" => {
                let spec = args.next().expect("--forward needs <hostport>:<container>:<port>");
                let (l, h, p) = parse_forward(&spec).unwrap_or_else(|| panic!("bad --forward {spec}"));
                forward(l, h, p);
            }
            _ => patterns.push(a),
        }
    }
    let allow = Arc::new(Allow::new(patterns));
    let listener = TcpListener::bind(&listen).unwrap_or_else(|e| panic!("listening on {listen}: {e}"));
    eprintln!("dibber-egress: {listen}, allowing {} hosts", allow.0.len());
    for stream in listener.incoming().flatten() {
        let allow = allow.clone();
        std::thread::spawn(move || handle(stream, &allow));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{BufRead, BufReader};

    #[test]
    fn hosts_match_exactly_or_by_suffix() {
        let a = Allow::new(["registry.npmjs.org".into(), "*.pythonhosted.org".into(), "Crates.IO.".into()]);
        assert!(a.allows("registry.npmjs.org"));
        assert!(a.allows("REGISTRY.npmjs.org."));
        assert!(a.allows("crates.io"));
        assert!(a.allows("files.pythonhosted.org"));
        assert!(a.allows("a.b.pythonhosted.org"));
        assert!(!a.allows("pythonhosted.org"), "a wildcard is for subdomains only");
        assert!(!a.allows("evilpythonhosted.org"));
        assert!(!a.allows("registry.npmjs.org.evil.com"));
        assert!(!a.allows("example.com"));
        assert!(!Allow::new([]).allows("example.com"));
    }

    #[test]
    fn request_lines_are_parsed() {
        let t = parse_request_line("CONNECT crates.io:443 HTTP/1.1").unwrap();
        assert_eq!((t.host.as_str(), t.port, t.connect), ("crates.io", 443, true));
        let t = parse_request_line("GET http://example.com/a/b?c=1 HTTP/1.1").unwrap();
        assert_eq!((t.host.as_str(), t.port, t.connect, t.path.as_str()), ("example.com", 80, false, "/a/b?c=1"));
        let t = parse_request_line("GET http://example.com:8080 HTTP/1.0").unwrap();
        assert_eq!((t.port, t.path.as_str()), (8080, "/"));
        let t = parse_request_line("CONNECT [::1]:22 HTTP/1.1").unwrap();
        assert_eq!((t.host.as_str(), t.port), ("::1", 22));
        assert!(parse_request_line("GET /relative HTTP/1.1").is_none(), "not a proxy request");
        assert!(parse_request_line("GET https://x/ HTTP/1.1").is_none());
        assert!(parse_request_line("CONNECT").is_none());
    }

    #[test]
    fn forward_specs_are_parsed() {
        assert_eq!(parse_forward("4001:dibber-app-t-1-dev:4002"), Some((4001, "dibber-app-t-1-dev".into(), 4002)));
        assert_eq!(parse_forward("4001:c"), None);
        assert_eq!(parse_forward("x:c:1"), None);
        assert_eq!(parse_forward("1::2"), None);
        assert_eq!(parse_forward("70000:c:1"), None);
    }

    #[test]
    fn only_https_tunnels_and_plain_http_ports() {
        let ok = |l| port_ok(&parse_request_line(l).unwrap());
        assert!(ok("CONNECT crates.io:443 HTTP/1.1"));
        assert!(!ok("CONNECT crates.io:22 HTTP/1.1"));
        assert!(ok("GET http://example.com/ HTTP/1.1"));
        assert!(!ok("GET http://example.com:8080/ HTTP/1.1"));
    }

    #[test]
    fn refusals_answer_403() {
        let allow = Arc::new(Allow::new(["127.0.0.1".into()]));
        let proxy = TcpListener::bind("127.0.0.1:0").unwrap();
        let proxy_addr = proxy.local_addr().unwrap();
        std::thread::spawn(move || {
            for s in proxy.incoming().flatten() {
                let allow = allow.clone();
                std::thread::spawn(move || handle(s, &allow));
            }
        });
        let ask = |line: &str| {
            let mut c = TcpStream::connect(proxy_addr).unwrap();
            write!(c, "{line}\r\nHost: x\r\n\r\n").unwrap();
            let mut first = String::new();
            BufReader::new(c).read_line(&mut first).unwrap();
            first
        };
        assert!(ask("CONNECT example.com:443 HTTP/1.1").starts_with("HTTP/1.1 403"), "host not listed");
        assert!(ask("CONNECT 127.0.0.1:22 HTTP/1.1").starts_with("HTTP/1.1 403"), "listed host, wrong port");
        assert!(ask("GET /x HTTP/1.1").starts_with("HTTP/1.1 403"), "not a proxy request");
    }
}
