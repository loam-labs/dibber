//! Language-server diagnostics after each edit (`[[lsp]]` in project.toml).
//!
//! The coder used to learn about a type error only when it ran the checks.
//! With a language server configured, `edit_file` and `write_file` answer
//! with the errors and warnings the server reports for the file they
//! changed, so a broken edit is fixed on the next turn.
//!
//! LSP is an open standard and the server is the project's choice (Dibber
//! never picks one for a language; the onboarding pass proposes it). It's
//! optional: with no `[[lsp]]`, or a server that won't start, edits answer
//! as before. One server process per run and server, started on the first
//! edit to a file it covers, stopped with the run.
//!
//! Plain blocking I/O: a reader thread files what the server sends (replies,
//! diagnostics) and answers its requests; the tool waits on a condvar.

use std::collections::HashMap;
use std::io::{BufRead, BufReader, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, Stdio};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use globset::{Glob, GlobSet, GlobSetBuilder};
use serde_json::{Value, json};

use crate::config::LspServer;

/// Diagnostics listed per file; the rest are counted.
const MAX_LISTED: usize = 20;
/// After the first report for a file, how long to wait for a newer one
/// (servers often publish twice: fast syntax errors, then type errors).
const SETTLE: Duration = Duration::from_millis(300);
/// How long the server may take to answer `initialize`.
const INIT_TIMEOUT: Duration = Duration::from_secs(30);

/// One diagnostic, as shown to the model.
#[derive(Clone, Debug, PartialEq)]
pub struct Diag {
    pub line: u64,
    pub col: u64,
    /// 1 error, 2 warning, 3 info, 4 hint (LSP's numbers).
    pub severity: u64,
    pub message: String,
}

/// What the reader thread has seen.
#[derive(Default)]
struct Inbox {
    replies: HashMap<u64, Value>,
    /// uri -> (how many reports so far, the latest one).
    diags: HashMap<String, (u64, Vec<Diag>)>,
    /// The server closed its output (it exited or crashed).
    closed: bool,
}

type Shared = Arc<(Mutex<Inbox>, Condvar)>;
type Writer = Arc<Mutex<Box<dyn Write + Send>>>;

/// A running language server.
pub struct Session {
    name: String,
    language: String,
    wait: Duration,
    out: Writer,
    inbox: Shared,
    next_id: u64,
    /// uri -> the version last sent.
    versions: HashMap<String, i64>,
    child: Option<Child>,
}

fn send(out: &Writer, msg: &Value) -> Result<()> {
    let body = msg.to_string();
    let mut w = out.lock().unwrap_or_else(|e| e.into_inner());
    write!(w, "Content-Length: {}\r\n\r\n{body}", body.len())?;
    w.flush()?;
    Ok(())
}

/// One framed message, or None at end of stream.
fn read_message(r: &mut impl BufRead) -> Option<Value> {
    let mut len = None;
    loop {
        let mut line = String::new();
        if r.read_line(&mut line).ok()? == 0 {
            return None;
        }
        let line = line.trim_end();
        if line.is_empty() {
            break;
        }
        if let Some(v) = line.strip_prefix("Content-Length:") {
            len = v.trim().parse::<usize>().ok();
        }
    }
    let mut body = vec![0; len?];
    r.read_exact(&mut body).ok()?;
    serde_json::from_slice(&body).ok()
}

/// File what the server sends; answer its requests so it never waits on us.
fn read_loop(input: Box<dyn Read + Send>, out: Writer, inbox: Shared) {
    let mut r = BufReader::new(input);
    while let Some(msg) = read_message(&mut r) {
        let method = msg.get("method").and_then(Value::as_str);
        let id = msg.get("id").cloned();
        match (method, id) {
            (Some("textDocument/publishDiagnostics"), _) => {
                let p = &msg["params"];
                let uri = p["uri"].as_str().unwrap_or("").to_string();
                let list = p["diagnostics"].as_array().map(|d| d.iter().map(diag).collect()).unwrap_or_default();
                let (lock, cv) = &*inbox;
                let mut ib = lock.lock().unwrap_or_else(|e| e.into_inner());
                let n = ib.diags.get(&uri).map_or(0, |d| d.0) + 1;
                ib.diags.insert(uri, (n, list));
                cv.notify_all();
            }
            // A request from the server: settings (none from us) or anything else (null).
            (Some(m), Some(id)) => {
                let result = if m == "workspace/configuration" {
                    let n = msg["params"]["items"].as_array().map_or(0, Vec::len);
                    Value::Array(vec![Value::Null; n])
                } else {
                    Value::Null
                };
                let _ = send(&out, &json!({"jsonrpc":"2.0","id":id,"result":result}));
            }
            (Some(_), None) => {} // progress, logs
            (None, Some(id)) => {
                if let Some(id) = id.as_u64() {
                    let (lock, cv) = &*inbox;
                    lock.lock().unwrap_or_else(|e| e.into_inner()).replies.insert(id, msg);
                    cv.notify_all();
                }
            }
            (None, None) => {}
        }
    }
    let (lock, cv) = &*inbox;
    lock.lock().unwrap_or_else(|e| e.into_inner()).closed = true;
    cv.notify_all();
}

fn diag(d: &Value) -> Diag {
    Diag {
        line: d["range"]["start"]["line"].as_u64().unwrap_or(0) + 1,
        col: d["range"]["start"]["character"].as_u64().unwrap_or(0) + 1,
        severity: d["severity"].as_u64().unwrap_or(1),
        message: d["message"].as_str().unwrap_or("").lines().next().unwrap_or("").chars().take(200).collect(),
    }
}

fn file_uri(path: &Path) -> String {
    url::Url::from_file_path(path).map(|u| u.to_string()).unwrap_or_else(|_| format!("file://{}", path.display()))
}

impl Session {
    /// Start `server` in `root` with the given environment and say hello.
    pub fn start(server: &LspServer, root: &Path, env: &[(String, String)]) -> Result<Self> {
        let Some((program, args)) = server.command.split_first() else { bail!("`command` is empty") };
        let spawn = |program: &str| {
            crate::proc::command(program)
                .args(args)
                .current_dir(root)
                .env_clear()
                .envs(env.iter().map(|(k, v)| (k, v)))
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .spawn()
        };
        // npm-installed servers are `.cmd` shims on Windows.
        let mut child = match spawn(program) {
            Err(e) if cfg!(windows) && e.kind() == std::io::ErrorKind::NotFound => spawn(&format!("{program}.cmd")),
            r => r,
        }
        .with_context(|| format!("couldn't start `{program}`"))?;
        let stdin = child.stdin.take().context("no stdin")?;
        let stdout = child.stdout.take().context("no stdout")?;
        // The end of what it prints on stderr, to say why it quit.
        let stderr_tail = Arc::new(Mutex::new(String::new()));
        if let Some(mut err) = child.stderr.take() {
            let tail = stderr_tail.clone();
            std::thread::spawn(move || {
                let mut buf = [0u8; 4096];
                while let Ok(n @ 1..) = err.read(&mut buf) {
                    let mut t = tail.lock().unwrap_or_else(|e| e.into_inner());
                    t.push_str(&String::from_utf8_lossy(&buf[..n]));
                    if t.len() > 2000 {
                        let mut cut = t.len() - 1000;
                        while !t.is_char_boundary(cut) {
                            cut += 1;
                        }
                        t.drain(..cut);
                    }
                }
            });
        }
        let mut s = Self::over(server, Box::new(stdout), Box::new(stdin));
        s.child = Some(child);
        if let Err(e) = s.initialize(root) {
            std::thread::sleep(Duration::from_millis(100)); // let the last of stderr arrive
            let said = stderr_tail.lock().unwrap_or_else(|e| e.into_inner()).trim().to_string();
            let said: String = said.lines().last().unwrap_or("").chars().take(300).collect();
            if said.is_empty() {
                return Err(e);
            }
            bail!("{e:#} (it said: {said})");
        }
        Ok(s)
    }

    /// A session over any pair of streams (the server's output, its input).
    fn over(server: &LspServer, from: Box<dyn Read + Send>, to: Box<dyn Write + Send>) -> Self {
        let out: Writer = Arc::new(Mutex::new(to));
        let inbox: Shared = Arc::default();
        let (o, i) = (out.clone(), inbox.clone());
        std::thread::Builder::new().name("lsp-reader".into()).spawn(move || read_loop(from, o, i)).ok();
        Self {
            name: server.command.first().cloned().unwrap_or_default(),
            language: server.language.clone(),
            wait: Duration::from_millis(server.wait_ms),
            out,
            inbox,
            next_id: 0,
            versions: HashMap::new(),
            child: None,
        }
    }

    fn request(&mut self, method: &str, params: Value, timeout: Duration) -> Result<Value> {
        self.next_id += 1;
        let id = self.next_id;
        send(&self.out, &json!({"jsonrpc":"2.0","id":id,"method":method,"params":params}))?;
        let (lock, cv) = &*self.inbox;
        let deadline = Instant::now() + timeout;
        let mut ib = lock.lock().unwrap_or_else(|e| e.into_inner());
        loop {
            if let Some(reply) = ib.replies.remove(&id) {
                return Ok(reply);
            }
            let left = deadline.saturating_duration_since(Instant::now());
            if ib.closed || left.is_zero() {
                bail!("{} didn't answer {method}", self.name);
            }
            ib = cv.wait_timeout(ib, left).unwrap_or_else(|e| e.into_inner()).0;
        }
    }

    fn notify(&self, method: &str, params: Value) -> Result<()> {
        send(&self.out, &json!({"jsonrpc":"2.0","method":method,"params":params}))
    }

    fn initialize(&mut self, root: &Path) -> Result<()> {
        let uri = file_uri(root);
        let name = root.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
        self.request(
            "initialize",
            json!({
                "processId": std::process::id(),
                "rootUri": uri,
                "workspaceFolders": [{"uri": uri, "name": name}],
                "capabilities": {
                    "textDocument": {
                        "publishDiagnostics": {"versionSupport": true},
                        "synchronization": {"didSave": true}
                    },
                    "workspace": {"configuration": true, "workspaceFolders": true}
                }
            }),
            INIT_TIMEOUT,
        )?;
        self.notify("initialized", json!({}))
    }

    /// Tell the server `path` now holds `text`, and wait for its report.
    /// None when no report came within the wait.
    pub fn diagnostics(&mut self, path: &Path, text: &str) -> Result<Option<Vec<Diag>>> {
        let uri = file_uri(path);
        let (lock, cv) = &*self.inbox;
        let before = lock.lock().unwrap_or_else(|e| e.into_inner()).diags.get(&uri).map_or(0, |d| d.0);
        let language = if self.language.is_empty() {
            path.extension().map(|e| e.to_string_lossy().into_owned()).unwrap_or_default()
        } else {
            self.language.clone()
        };
        match self.versions.get_mut(&uri) {
            None => {
                self.versions.insert(uri.clone(), 1);
                self.notify(
                    "textDocument/didOpen",
                    json!({"textDocument": {"uri": uri, "languageId": language, "version": 1, "text": text}}),
                )?;
            }
            Some(v) => {
                *v += 1;
                let v = *v;
                self.notify(
                    "textDocument/didChange",
                    json!({"textDocument": {"uri": uri, "version": v}, "contentChanges": [{"text": text}]}),
                )?;
            }
        }
        self.notify("textDocument/didSave", json!({"textDocument": {"uri": uri}, "text": text}))?;

        // The first new report, then any newer one within `SETTLE`.
        let deadline = Instant::now() + self.wait;
        let mut ib = lock.lock().unwrap_or_else(|e| e.into_inner());
        let mut settle_until: Option<Instant> = None;
        let mut seen = before;
        loop {
            let n = ib.diags.get(&uri).map_or(0, |d| d.0);
            if n > seen {
                seen = n;
                settle_until = Some((Instant::now() + SETTLE).min(deadline));
            }
            let until = settle_until.unwrap_or(deadline);
            let left = until.saturating_duration_since(Instant::now());
            if left.is_zero() || ib.closed {
                break;
            }
            ib = cv.wait_timeout(ib, left).unwrap_or_else(|e| e.into_inner()).0;
        }
        Ok((seen > before).then(|| ib.diags.get(&uri).map(|d| d.1.clone()).unwrap_or_default()))
    }

    /// Ask the server to exit, then make sure it has.
    fn stop(&mut self) {
        let _ = self.request("shutdown", Value::Null, Duration::from_secs(2));
        let _ = self.notify("exit", Value::Null);
        if let Some(mut child) = self.child.take() {
            let deadline = Instant::now() + Duration::from_secs(2);
            while Instant::now() < deadline && matches!(child.try_wait(), Ok(None)) {
                std::thread::sleep(Duration::from_millis(50));
            }
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        self.stop();
    }
}

/// What the model sees after an edit.
pub fn report(server: &str, diags: Option<&[Diag]>) -> String {
    let Some(diags) = diags else {
        return format!("Diagnostics: {server} reported nothing in time (the checks are still the proof).");
    };
    let mut d: Vec<&Diag> = diags.iter().filter(|d| d.severity <= 2).collect();
    if d.is_empty() {
        return format!("Diagnostics from {server}: no errors or warnings.");
    }
    d.sort_by_key(|d| (d.severity, d.line, d.col));
    let errors = d.iter().filter(|d| d.severity == 1).count();
    let warnings = d.len() - errors;
    let mut s = format!("Diagnostics from {server}: {errors} errors, {warnings} warnings");
    for x in d.iter().take(MAX_LISTED) {
        let kind = if x.severity == 1 { "error" } else { "warning" };
        s.push_str(&format!("\n  {}:{} {kind}: {}", x.line, x.col, x.message));
    }
    if d.len() > MAX_LISTED {
        s.push_str(&format!("\n  ... and {} more", d.len() - MAX_LISTED));
    }
    s
}

/// The run's language servers: which files each covers, and the sessions
/// started so far (or why one couldn't start, said once).
pub struct Lsp {
    servers: Vec<(LspServer, GlobSet)>,
    sessions: Mutex<HashMap<usize, std::result::Result<Session, String>>>,
}

impl Lsp {
    pub fn new(servers: &[LspServer]) -> Self {
        let servers = servers
            .iter()
            .filter(|s| !s.command.is_empty())
            .filter_map(|s| {
                let mut b = GlobSetBuilder::new();
                for g in &s.files {
                    // `*.rs` matches at any depth, like .gitignore.
                    let g = if g.contains('/') { g.clone() } else { format!("**/{g}") };
                    b.add(Glob::new(&g).ok()?);
                }
                Some((s.clone(), b.build().ok()?))
            })
            .collect();
        Self { servers, sessions: Mutex::default() }
    }

    /// The note to add to an edit of `path` (relative to `root`): the
    /// server's diagnostics, why there are none, or nothing at all when no
    /// server covers the file.
    pub fn after_edit(&self, root: &Path, path: &Path, env: &[(String, String)]) -> Option<String> {
        let rel = path.strip_prefix(root).unwrap_or(path).to_string_lossy().replace('\\', "/");
        let i = self.servers.iter().position(|(_, files)| files.is_match(&rel))?;
        let server = &self.servers[i].0;
        let mut sessions = self.sessions.lock().unwrap_or_else(|e| e.into_inner());
        let first = !sessions.contains_key(&i);
        let entry =
            sessions.entry(i).or_insert_with(|| Session::start(server, root, env).map_err(|e| format!("{e:#}")));
        let session = match entry {
            Ok(s) => s,
            // Said once per run; later edits stay quiet.
            Err(why) => return first.then(|| format!("Diagnostics are off for this run: {why}.")),
        };
        let text = std::fs::read_to_string(path).ok()?;
        let name = session.name.clone();
        Some(match session.diagnostics(&PathBuf::from(path), &text) {
            Ok(d) => report(&name, d.as_deref()),
            Err(e) => format!("Diagnostics: {e:#}"),
        })
    }

    /// Stop every server this run started.
    pub fn close(&self) {
        self.sessions.lock().unwrap_or_else(|e| e.into_inner()).clear();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn server() -> LspServer {
        LspServer { command: vec!["fake".into()], files: vec!["*.rs".into()], language: String::new(), wait_ms: 2000 }
    }

    /// A tiny language server: answers `initialize` and `shutdown`, and
    /// reports one error per line containing "bad" on each open or change.
    fn fake(from_client: std::io::PipeReader, to_client: std::io::PipeWriter) {
        let out: Writer = Arc::new(Mutex::new(Box::new(to_client)));
        let mut r = BufReader::new(from_client);
        while let Some(msg) = read_message(&mut r) {
            let method = msg["method"].as_str().unwrap_or("");
            if let Some(id) = msg.get("id") {
                let _ = send(&out, &json!({"jsonrpc":"2.0","id":id,"result":{}}));
            }
            let text = match method {
                "textDocument/didOpen" => msg["params"]["textDocument"]["text"].as_str(),
                "textDocument/didChange" => msg["params"]["contentChanges"][0]["text"].as_str(),
                "exit" => return,
                _ => None,
            };
            if let Some(text) = text {
                let diags: Vec<Value> = text
                    .lines()
                    .enumerate()
                    .filter(|(_, l)| l.contains("bad"))
                    .map(|(i, _)| json!({"range":{"start":{"line":i,"character":4}},"severity":1,"message":"bad thing\nmore"}))
                    .collect();
                let uri = msg["params"]["textDocument"]["uri"].clone();
                let _ = send(
                    &out,
                    &json!({"jsonrpc":"2.0","method":"textDocument/publishDiagnostics",
                    "params":{"uri":uri,"diagnostics":diags}}),
                );
            }
        }
    }

    fn session() -> Session {
        let (c_read, s_write) = std::io::pipe().unwrap();
        let (s_read, c_write) = std::io::pipe().unwrap();
        std::thread::spawn(move || fake(s_read, s_write));
        let mut s = Session::over(&server(), Box::new(c_read), Box::new(c_write));
        s.initialize(&std::env::temp_dir()).unwrap();
        s
    }

    #[test]
    fn reports_errors_after_open_and_change() {
        let mut s = session();
        let path = std::env::temp_dir().join("lsp-test").join("a.rs");
        let d = s.diagnostics(&path, "fn main() {\n    bad();\n}\n").unwrap().unwrap();
        assert_eq!(d, vec![Diag { line: 2, col: 5, severity: 1, message: "bad thing".into() }]);
        assert_eq!(report("fake", Some(&d)), "Diagnostics from fake: 1 errors, 0 warnings\n  2:5 error: bad thing");
        let d = s.diagnostics(&path, "fn main() {}\n").unwrap().unwrap();
        assert!(d.is_empty());
        assert_eq!(report("fake", Some(&d)), "Diagnostics from fake: no errors or warnings.");
    }

    #[test]
    fn report_lists_errors_first_and_caps_the_list() {
        let mut d: Vec<Diag> =
            (0..30).map(|i| Diag { line: i, col: 1, severity: 2, message: format!("w{i}") }).collect();
        d.push(Diag { line: 99, col: 1, severity: 1, message: "e".into() });
        d.push(Diag { line: 1, col: 1, severity: 4, message: "hint".into() });
        let r = report("x", Some(&d));
        assert!(r.starts_with("Diagnostics from x: 1 errors, 30 warnings\n  99:1 error: e"), "{r}");
        assert!(r.ends_with("... and 11 more") && !r.contains("hint"), "{r}");
        assert!(report("x", None).contains("reported nothing"));
    }

    /// With a real server: `cargo test -p dibber-core real_rust_analyzer -- --ignored`.
    #[test]
    #[ignore]
    fn real_rust_analyzer() {
        let root = std::env::temp_dir().join(format!("dibber-lsp-ra-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join("src")).unwrap();
        std::fs::write(root.join("Cargo.toml"), "[package]\nname = \"t\"\nversion = \"0.1.0\"\nedition = \"2021\"\n")
            .unwrap();
        let file = root.join("src/main.rs");
        std::fs::write(&file, "fn main() {\n    let x = ;\n}\n").unwrap();
        let env: Vec<(String, String)> = std::env::vars().collect();
        let server = LspServer {
            command: vec!["rust-analyzer".into()],
            files: vec!["*.rs".into()],
            wait_ms: 20_000,
            ..Default::default()
        };
        let lsp = Lsp::new(&[server]);
        let note = lsp.after_edit(&root, &file, &env).unwrap();
        println!("{note}");
        assert!(note.contains("error"), "{note}");
        std::fs::write(&file, "fn main() {\n    let _x = 1;\n}\n").unwrap();
        let note = lsp.after_edit(&root, &file, &env).unwrap();
        println!("{note}");
        assert!(note.contains("no errors"), "{note}");
        lsp.close();
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn only_covered_files_and_a_missing_server_is_said_once() {
        let root = std::env::temp_dir().join(format!("dibber-lsp-{}", std::process::id()));
        std::fs::create_dir_all(root.join("src")).unwrap();
        std::fs::write(root.join("src/a.rs"), "x").unwrap();
        std::fs::write(root.join("notes.md"), "x").unwrap();
        let lsp = Lsp::new(&[LspServer { command: vec!["no-such-lsp-server-xyz".into()], ..server() }]);
        assert_eq!(lsp.after_edit(&root, &root.join("notes.md"), &[]), None, "not covered");
        let first = lsp.after_edit(&root, &root.join("src/a.rs"), &[]).unwrap();
        assert!(first.contains("Diagnostics are off") && first.contains("no-such-lsp-server-xyz"), "{first}");
        assert_eq!(lsp.after_edit(&root, &root.join("src/a.rs"), &[]), None, "said once");
        let _ = std::fs::remove_dir_all(&root);
    }
}
