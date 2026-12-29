//! A tiny HTTP server for tests of the clients that talk to model servers.

use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use serde_json::Value;

pub(crate) struct Reply {
    status: u16,
    body: String,
}

impl Reply {
    pub(crate) fn json(v: Value) -> Self {
        Self { status: 200, body: v.to_string() }
    }

    pub(crate) fn status(status: u16, body: &str) -> Self {
        Self { status, body: body.into() }
    }
}

type Handler = dyn Fn(&str, &str, Value) -> Reply + Send + Sync;

/// Answers every request with what the handler returns for (method, path, JSON body).
pub(crate) struct FakeHttp {
    pub(crate) url: String,
    stop: Arc<AtomicBool>,
}

impl FakeHttp {
    pub(crate) fn start(handler: impl Fn(&str, &str, Value) -> Reply + Send + Sync + 'static) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let stop = Arc::new(AtomicBool::new(false));
        let (handler, stopped): (Arc<Handler>, _) = (Arc::new(handler), stop.clone());
        std::thread::spawn(move || {
            for stream in listener.incoming().flatten() {
                if stopped.load(Ordering::SeqCst) {
                    return;
                }
                let handler = handler.clone();
                std::thread::spawn(move || serve(stream, &*handler));
            }
        });
        Self { url, stop }
    }
}

impl Drop for FakeHttp {
    /// The port closes too, so later requests are refused like a stopped server's.
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        let _ = TcpStream::connect(self.url.trim_start_matches("http://"));
    }
}

fn serve(mut stream: TcpStream, handler: &Handler) -> Option<()> {
    let mut reader = BufReader::new(stream.try_clone().ok()?);
    let mut line = String::new();
    reader.read_line(&mut line).ok()?;
    let mut words = line.split_whitespace().map(String::from);
    let (method, path) = (words.next()?, words.next()?);
    let mut len = 0;
    loop {
        let mut header = String::new();
        reader.read_line(&mut header).ok()?;
        if header.trim().is_empty() {
            break;
        }
        if let Some((k, v)) = header.split_once(':')
            && k.eq_ignore_ascii_case("content-length")
        {
            len = v.trim().parse().unwrap_or(0);
        }
    }
    let mut body = vec![0; len];
    reader.read_exact(&mut body).ok()?;
    let r = handler(&method, &path, serde_json::from_slice(&body).unwrap_or(Value::Null));
    write!(
        stream,
        "HTTP/1.1 {} X\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
        r.status,
        r.body.len(),
        r.body
    )
    .ok()
}
