//! A tiny static file server on localhost, so `check_page` can open a
//! project's pages without `[preview]`.
//!
//! Opening `index.html` as a `file://` page breaks ES modules and `fetch`,
//! and agents then start their own server (`python3 -m http.server &`), which
//! can outlive the run and hold the worktree. This serves the worktree
//! itself: GET and HEAD only, loopback only, nothing outside the root and no
//! dot-folders (`.git`, `.dibber`). It stops when dropped.

use std::io::{BufRead, BufReader, Write};
use std::net::{Shutdown, TcpListener, TcpStream};
use std::path::{Component, Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use anyhow::Result;

/// A tiny local web server over a folder, for checking UI work when there is no app.
pub struct FilesServer {
    /// `http://127.0.0.1:<port>`, no trailing slash.
    pub url: String,
    port: u16,
    stop: Arc<AtomicBool>,
}

impl FilesServer {
    /// Serve `root` on a free localhost port, on a thread of its own.
    pub fn start(root: &Path) -> Result<Self> {
        let listener = TcpListener::bind("127.0.0.1:0")?;
        let port = listener.local_addr()?.port();
        let root = root.canonicalize()?;
        let stop = Arc::new(AtomicBool::new(false));
        let stopped = stop.clone();
        std::thread::spawn(move || {
            for conn in listener.incoming() {
                if stopped.load(Ordering::Relaxed) {
                    break;
                }
                let Ok(conn) = conn else { continue };
                let root = root.clone();
                // A thread each: browsers open several connections at once.
                std::thread::spawn(move || {
                    let _ = serve(conn, &root);
                });
            }
        });
        Ok(Self { url: format!("http://127.0.0.1:{port}"), port, stop })
    }
}

impl Drop for FilesServer {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        // Wake the accept loop so it sees the flag.
        let _ = TcpStream::connect(("127.0.0.1", self.port));
    }
}

/// Answer one request, then close the connection.
fn serve(mut conn: TcpStream, root: &Path) -> std::io::Result<()> {
    conn.set_read_timeout(Some(Duration::from_secs(10)))?;
    let mut reader = BufReader::new(conn.try_clone()?);
    let mut first = String::new();
    reader.read_line(&mut first)?;
    // Skip the headers.
    let mut line = String::new();
    while reader.read_line(&mut line)? > 2 {
        line.clear();
    }
    let mut parts = first.split_whitespace();
    let (method, target) = (parts.next().unwrap_or(""), parts.next().unwrap_or("/"));
    let (status, kind, body) = match (method, resolve(root, target)) {
        ("GET" | "HEAD", Some(file)) => match std::fs::read(&file) {
            Ok(bytes) => ("200 OK", mime(&file), bytes),
            Err(_) => not_found(),
        },
        ("GET" | "HEAD", None) => not_found(),
        _ => ("405 Method Not Allowed", "text/plain; charset=utf-8", b"only GET and HEAD".to_vec()),
    };
    let head = format!(
        "HTTP/1.1 {status}\r\nContent-Type: {kind}\r\nContent-Length: {}\r\nCache-Control: no-store\r\nConnection: close\r\n\r\n",
        body.len()
    );
    conn.write_all(head.as_bytes())?;
    if method != "HEAD" {
        conn.write_all(&body)?;
    }
    conn.flush()?;
    conn.shutdown(Shutdown::Both)
}

fn not_found() -> (&'static str, &'static str, Vec<u8>) {
    ("404 Not Found", "text/plain; charset=utf-8", b"not found".to_vec())
}

/// The file a request path names under `root`: a folder means its
/// `index.html`. `None` for anything outside `root`, in a dot-folder, or
/// missing.
fn resolve(root: &Path, target: &str) -> Option<PathBuf> {
    let path = target.split(['?', '#']).next().unwrap_or("");
    let path = percent_decode(path)?;
    let mut file = root.to_path_buf();
    for part in Path::new(path.trim_start_matches('/')).components() {
        match part {
            Component::Normal(name) if !name.to_string_lossy().starts_with('.') => file.push(name),
            Component::CurDir => {}
            _ => return None,
        }
    }
    if file.is_dir() {
        file.push("index.html");
    }
    // Symlinks must not lead out of the root either.
    let real = file.canonicalize().ok()?;
    (real.starts_with(root) && real.is_file()).then_some(real)
}

/// Decode `%XX` escapes; `None` if they don't make UTF-8.
fn percent_decode(s: &str) -> Option<String> {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            let hex = std::str::from_utf8(&bytes[i + 1..i + 3]).ok()?;
            out.push(u8::from_str_radix(hex, 16).ok()?);
            i += 3;
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    String::from_utf8(out).ok()
}

/// Content type by extension; ES modules need a JavaScript type.
fn mime(file: &Path) -> &'static str {
    let ext = file.extension().and_then(|e| e.to_str()).unwrap_or("").to_ascii_lowercase();
    match ext.as_str() {
        "html" | "htm" => "text/html; charset=utf-8",
        "js" | "mjs" | "cjs" => "text/javascript; charset=utf-8",
        "css" => "text/css; charset=utf-8",
        "json" | "map" => "application/json",
        "wasm" => "application/wasm",
        "svg" => "image/svg+xml",
        "png" => "image/png",
        "jpg" | "jpeg" => "image/jpeg",
        "gif" => "image/gif",
        "webp" => "image/webp",
        "avif" => "image/avif",
        "ico" => "image/x-icon",
        "woff" => "font/woff",
        "woff2" => "font/woff2",
        "ttf" => "font/ttf",
        "otf" => "font/otf",
        "mp3" => "audio/mpeg",
        "ogg" => "audio/ogg",
        "wav" => "audio/wav",
        "mp4" => "video/mp4",
        "webm" => "video/webm",
        "txt" | "md" => "text/plain; charset=utf-8",
        "xml" => "application/xml",
        _ => "application/octet-stream",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn site(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("dibber-files-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("js")).unwrap();
        std::fs::create_dir_all(dir.join(".git")).unwrap();
        std::fs::write(dir.join("index.html"), "<script type=module src=js/main.js></script>").unwrap();
        std::fs::write(dir.join("js/main.js"), "export const x = 1;").unwrap();
        std::fs::write(dir.join("my page.html"), "spaced").unwrap();
        std::fs::write(dir.join(".git/config"), "secret-ish").unwrap();
        dir
    }

    fn get(url: &str) -> (u16, String, String) {
        match ureq::get(url).call() {
            Ok(r) => (r.status(), r.content_type().to_string(), r.into_string().unwrap()),
            Err(ureq::Error::Status(code, r)) => (code, String::new(), r.into_string().unwrap_or_default()),
            Err(e) => panic!("{e}"),
        }
    }

    #[test]
    fn serves_the_root_and_nothing_else() {
        let dir = site("serve");
        let server = FilesServer::start(&dir).unwrap();
        let (code, _, body) = get(&format!("{}/", server.url));
        assert_eq!((code, body.contains("type=module")), (200, true));
        let (code, kind, _) = get(&format!("{}/js/main.js?v=2", server.url));
        assert_eq!((code, kind.as_str()), (200, "text/javascript"));
        assert_eq!(get(&format!("{}/my%20page.html", server.url)).2, "spaced");
        assert_eq!(get(&format!("{}/.git/config", server.url)).0, 404);
        assert_eq!(get(&format!("{}/missing.js", server.url)).0, 404);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn paths_stay_inside_the_root() {
        let dir = site("paths");
        let root = dir.canonicalize().unwrap();
        assert!(resolve(&root, "/../etc/passwd").is_none());
        assert!(resolve(&root, "/%2e%2e/x").is_none());
        assert!(resolve(&root, "/.git/config").is_none());
        assert_eq!(resolve(&root, "/js/./main.js"), Some(root.join("js").join("main.js")));
        assert_eq!(resolve(&root, "/#top"), Some(root.join("index.html")));
        assert_eq!(percent_decode("a%20b%"), Some("a b%".into()));
        assert_eq!(percent_decode("%zz"), None);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
