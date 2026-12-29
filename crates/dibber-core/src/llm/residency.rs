//! Taking a chat model out of memory and bringing it back.
//!
//! The OpenAI API has no call for this, so each server has its own:
//! - Basalt: `POST /v1/unload` and `/v1/load`, `GET /v1/status` (`loaded`).
//!   Answers 409 while a request runs.
//!   <https://github.com/jesdga95/basalt/blob/main/docs/api.md>
//! - Unsloth Studio: `POST /v1/unload`, `GET /api/inference/loaded-models`. A
//!   chat request loads the model again if "switch model by request" is on.
//! - Ollama: a request with `keep_alive: 0`, `GET /api/ps`. The next request
//!   loads it again. <https://docs.ollama.com/faq>
//! - LM Studio: `POST /api/v1/models/unload` per instance, `GET /api/v1/models`.
//!   <https://lmstudio.ai/docs/developer/rest/unload>
//! - llama.cpp's router: `POST /models/unload`, `GET /models` (`status.value`).
//!   <https://github.com/ggml-org/llama.cpp/blob/master/tools/server/README.md>
//! - llama-swap: `POST /api/models/unload/<model>`, `GET /running`.
//!   <https://github.com/mostlygeek/llama-swap>
//!
//! Any other server can't be asked, and `find` says so.

use std::net::{IpAddr, ToSocketAddrs, UdpSocket};
use std::time::{Duration, Instant};

use anyhow::{Result, bail};
use serde_json::{Value, json};

use super::ModelServer;

const ASK_TIMEOUT: Duration = Duration::from_secs(5);
/// Loading a large model from disk can take minutes.
const LOAD_TIMEOUT: Duration = Duration::from_secs(300);
/// How long a busy or slow server gets to let the model go.
const UNLOAD_WAIT: Duration = Duration::from_secs(120);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Kind {
    Basalt,
    Unsloth,
    Ollama,
    LmStudio,
    LlamaRouter,
    LlamaSwap,
}

/// A chat model on a server that can unload it.
#[derive(Clone, Debug)]
pub struct Resident {
    kind: Kind,
    host: String,
    server: ModelServer,
}

/// Call a server's own API and read the JSON it answers with.
pub(crate) fn call(url: &str, key: Option<&str>, body: Option<Value>, timeout: Duration) -> Result<(u16, Value)> {
    let http = ureq::AgentBuilder::new().timeout_connect(ASK_TIMEOUT).timeout(timeout).build();
    let mut req = if body.is_some() { http.post(url) } else { http.get(url) };
    if let Some(k) = key {
        req = req.set("Authorization", &format!("Bearer {k}"));
    }
    let answer = match body {
        Some(b) => req.send_json(b),
        None => req.call(),
    };
    let (code, text) = match answer {
        Ok(r) => (r.status(), r.into_string()?),
        Err(ureq::Error::Status(code, r)) => (code, r.into_string().unwrap_or_default()),
        Err(e) => bail!("{url}: {e}"),
    };
    Ok((code, serde_json::from_str(&text).unwrap_or(Value::String(text))))
}

/// The server's address without the `/v1` of its OpenAI API.
pub(crate) fn host_of(base_url: &str) -> String {
    let base = base_url.trim().trim_end_matches('/');
    base.strip_suffix("/v1").unwrap_or(base).to_string()
}

impl Resident {
    /// Work out which server this is by asking it. None = it has no way to
    /// unload a model that Dibber knows, or it isn't running.
    pub fn find(server: &ModelServer) -> Option<Self> {
        let host = host_of(&server.base_url);
        let get = |path: &str| {
            call(&format!("{host}{path}"), server.api_key.as_deref(), None, ASK_TIMEOUT)
                .ok()
                .filter(|(code, _)| *code == 200)
                .map(|(_, v)| v)
        };
        let kind = if get("/health").is_some_and(|v| v["service"] == "basalt") {
            Kind::Basalt
        } else if get("/v1/models").is_some_and(|v| v["data"][0]["owned_by"] == "unsloth-studio") {
            // Without this setting nothing would load the model again.
            if get("/api/settings/openai-auto-switch").is_none_or(|v| v["enabled"] != true) {
                return None;
            }
            Kind::Unsloth
        } else if get("/api/v1/models").is_some_and(|v| v["models"][0]["loaded_instances"].is_array()) {
            Kind::LmStudio
        } else if get("/api/ps").is_some_and(|v| v["models"].is_array()) {
            Kind::Ollama
        } else if get("/running").is_some_and(|v| v["running"].is_array()) {
            Kind::LlamaSwap
        } else if get("/models").is_some_and(|v| v["data"][0]["status"]["value"].is_string()) {
            Kind::LlamaRouter
        } else {
            return None;
        };
        Some(Self { kind, host, server: server.clone() })
    }

    /// The model's name in config, for messages.
    pub fn name(&self) -> &str {
        &self.server.name
    }

    fn ask(&self, path: &str, body: Option<Value>, timeout: Duration) -> Result<(u16, Value)> {
        call(&format!("{}{path}", self.host), self.server.api_key.as_deref(), body, timeout)
    }

    fn get(&self, path: &str) -> Result<Value> {
        match self.ask(path, None, ASK_TIMEOUT)? {
            (200, v) => Ok(v),
            (code, v) => bail!("{}{path} answered HTTP {code}: {v}", self.host),
        }
    }

    /// The ids the server knows the loaded model by. Empty = not in memory.
    fn loaded_ids(&self) -> Result<Vec<String>> {
        let model = self.server.model.as_str();
        let ids = |list: &Value, key: &str| -> Vec<String> {
            let named = |v: &Value| v[key].as_str().filter(|id| same_model(id, model)).map(String::from);
            list.as_array().into_iter().flatten().filter_map(named).collect()
        };
        Ok(match self.kind {
            Kind::Basalt => {
                let v = self.get("/v1/status")?;
                // `loading` counts: the memory is already going.
                let busy = v["loaded"] == true || v["loading"] == true;
                // Whichever model it is, it has the memory.
                if busy { vec![v["model"].as_str().unwrap_or(model).to_string()] } else { vec![] }
            }
            Kind::Unsloth => ids(&self.get("/api/inference/loaded-models")?["data"], "id"),
            Kind::Ollama => ids(&self.get("/api/ps")?["models"], "name"),
            Kind::LlamaSwap => ids(&self.get("/running")?["running"], "model"),
            Kind::LlamaRouter => {
                let mut v = self.get("/models")?;
                let models = v["data"].as_array_mut().map(std::mem::take).unwrap_or_default();
                // `sleeping` has let its memory go already.
                let holds = |m: &Value| matches!(m["status"]["value"].as_str(), Some("loaded" | "loading"));
                ids(&Value::Array(models.into_iter().filter(holds).collect()), "id")
            }
            Kind::LmStudio => self.get("/api/v1/models")?["models"]
                .as_array()
                .into_iter()
                .flatten()
                .filter(|m| m["key"] == model)
                .flat_map(|m| m["loaded_instances"].as_array().cloned().unwrap_or_default())
                .filter_map(|i| i["id"].as_str().map(String::from))
                .collect(),
        })
    }

    /// Is the model in memory right now?
    pub fn loaded(&self) -> Result<bool> {
        Ok(!self.loaded_ids()?.is_empty())
    }

    /// Take the model out of memory, and check that it is gone.
    pub fn unload(&self, cancelled: &dyn Fn() -> bool) -> Result<()> {
        let started = Instant::now();
        loop {
            let ids = self.loaded_ids()?;
            if ids.is_empty() {
                return Ok(());
            }
            for id in ids {
                let swap = format!("/api/models/unload/{id}");
                let (path, body) = match self.kind {
                    Kind::LlamaRouter => ("/models/unload", json!({ "model": id })),
                    Kind::LlamaSwap => (swap.as_str(), json!({})),
                    Kind::Basalt => ("/v1/unload", json!({ "model": id })),
                    Kind::Unsloth => ("/v1/unload", json!({ "model_path": id })),
                    Kind::Ollama => ("/api/generate", json!({ "model": id, "keep_alive": 0 })),
                    Kind::LmStudio => ("/api/v1/models/unload", json!({ "instance_id": id })),
                };
                match self.ask(path, Some(body), UNLOAD_WAIT)? {
                    (200..=299 | 409, _) => {} // 409: something else is using it, so ask again
                    (code, v) => bail!("{} wouldn't unload {}: HTTP {code} {v}", self.host, self.name()),
                }
            }
            if cancelled() {
                bail!("stopped");
            }
            if started.elapsed() > UNLOAD_WAIT {
                bail!("{} is still in use at {} after {}s", self.name(), self.host, UNLOAD_WAIT.as_secs());
            }
            std::thread::sleep(Duration::from_millis(500));
        }
    }

    /// Bring the model back. Only Basalt is asked to; the others load it when
    /// the next chat request names it.
    pub fn load(&self) -> Result<()> {
        if self.kind != Kind::Basalt {
            return Ok(());
        }
        match self.ask("/v1/load", Some(json!({ "model": self.server.model })), LOAD_TIMEOUT)? {
            (200..=299, _) => Ok(()),
            (code, v) => bail!("{} didn't load again: HTTP {code} {v}", self.name()),
        }
    }
}

/// Ollama lists `llama3:latest` for a model asked for as `llama3`.
fn same_model(listed: &str, asked: &str) -> bool {
    listed == asked || listed.strip_suffix(":latest") == Some(asked)
}

/// Does this url point at the machine Dibber runs on? A LAN address of this
/// machine counts too. Binding a socket to an address only works if it is ours.
pub fn on_this_machine(url: &str) -> bool {
    let Ok(url) = url::Url::parse(url) else { return false };
    let Some(host) = url.host_str() else { return false };
    let host = host.trim_matches(['[', ']']);
    let ours = |ip: IpAddr| ip.is_loopback() || UdpSocket::bind((ip, 0)).is_ok();
    match host.parse::<IpAddr>() {
        Ok(ip) => ours(ip),
        Err(_) if host.eq_ignore_ascii_case("localhost") => true,
        Err(_) => (host, 80).to_socket_addrs().is_ok_and(|mut found| found.any(|a| ours(a.ip()))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::llm::fake_http::{FakeHttp, Reply};
    use std::sync::{Arc, Mutex};

    fn server(url: &str, model: &str) -> ModelServer {
        ModelServer {
            name: "chat".into(),
            model: model.into(),
            base_url: format!("{url}/v1"),
            api_key: Some("k".into()),
            api_key_env: String::new(),
        }
    }

    #[test]
    fn basalt_is_asked_again_while_busy_and_loads_back() {
        let state = Arc::new(Mutex::new((true, 1))); // loaded, refusals left
        let s = state.clone();
        let http = FakeHttp::start(move |_, path, body| {
            let mut s = s.lock().unwrap();
            match path {
                "/health" => Reply::json(json!({ "service": "basalt" })),
                "/v1/status" => Reply::json(json!({ "loaded": s.0, "loading": false })),
                "/v1/unload" if s.1 > 0 => {
                    s.1 -= 1;
                    Reply::status(409, "{\"status\": \"busy\"}")
                }
                "/v1/unload" | "/v1/load" => {
                    assert_eq!(body["model"], "qwen4");
                    s.0 = path == "/v1/load";
                    Reply::json(json!({}))
                }
                _ => Reply::status(404, ""),
            }
        });
        let r = Resident::find(&server(&http.url, "qwen4")).expect("Basalt");
        assert!(r.loaded().unwrap());
        r.unload(&|| false).unwrap();
        assert!(!r.loaded().unwrap());
        r.load().unwrap();
        assert!(r.loaded().unwrap());
    }

    #[test]
    fn ollama_and_lm_studio_unload_what_is_loaded() {
        let loaded = Arc::new(Mutex::new(true));
        let l = loaded.clone();
        let ollama = FakeHttp::start(move |_, path, body| match path {
            "/api/ps" if *l.lock().unwrap() => Reply::json(json!({ "models": [{ "name": "llama3:latest" }] })),
            "/api/ps" => Reply::json(json!({ "models": [] })),
            "/api/generate" => {
                assert_eq!((&body["model"], &body["keep_alive"]), (&json!("llama3:latest"), &json!(0)));
                *l.lock().unwrap() = false;
                Reply::json(json!({ "done": true }))
            }
            _ => Reply::status(404, ""),
        });
        Resident::find(&server(&ollama.url, "llama3")).expect("Ollama").unload(&|| false).unwrap();
        assert!(!*loaded.lock().unwrap());

        let loaded = Arc::new(Mutex::new(vec!["m", "m:2"]));
        let l = loaded.clone();
        let studio = FakeHttp::start(move |_, path, body| match path {
            "/api/v1/models" => {
                let on: Vec<Value> = l.lock().unwrap().iter().map(|id| json!({ "id": id })).collect();
                Reply::json(json!({ "models": [{ "key": "m", "loaded_instances": on }] }))
            }
            "/api/v1/models/unload" => {
                l.lock().unwrap().retain(|id| body["instance_id"] != *id);
                Reply::json(json!({}))
            }
            _ => Reply::status(404, ""),
        });
        Resident::find(&server(&studio.url, "m")).expect("LM Studio").unload(&|| false).unwrap();
        assert!(loaded.lock().unwrap().is_empty(), "both copies");
    }

    #[test]
    fn llama_cpp_and_llama_swap_unload_only_the_model_asked_for() {
        let on = Arc::new(Mutex::new(vec!["org/m", "other"]));
        let l = on.clone();
        let router = FakeHttp::start(move |_, path, body| match path {
            "/models" => {
                let l = l.lock().unwrap();
                let state = |id: &str| if l.contains(&id) { "loaded" } else { "sleeping" };
                let all = ["org/m", "other"].map(|id| json!({ "id": id, "status": { "value": state(id) } }));
                Reply::json(json!({ "data": all }))
            }
            "/models/unload" => {
                l.lock().unwrap().retain(|id| body["model"] != *id);
                Reply::json(json!({ "success": true }))
            }
            _ => Reply::status(404, ""),
        });
        Resident::find(&server(&router.url, "org/m")).expect("the router").unload(&|| false).unwrap();
        assert_eq!(*on.lock().unwrap(), ["other"]);

        let on = Arc::new(Mutex::new(vec!["org/m", "other"]));
        let l = on.clone();
        let swap = FakeHttp::start(move |_, path, _| match path {
            "/running" => {
                let on: Vec<Value> =
                    l.lock().unwrap().iter().map(|id| json!({ "model": id, "state": "ready" })).collect();
                Reply::json(json!({ "running": on }))
            }
            "/api/models/unload/org/m" => {
                l.lock().unwrap().retain(|id| *id != "org/m");
                Reply::status(200, "OK")
            }
            _ => Reply::status(404, ""),
        });
        Resident::find(&server(&swap.url, "org/m")).expect("llama-swap").unload(&|| false).unwrap();
        assert_eq!(*on.lock().unwrap(), ["other"]);
    }

    #[test]
    fn unsloth_needs_the_setting_that_loads_the_model_again() {
        for on in [true, false] {
            let http = FakeHttp::start(move |_, path, _| match path {
                "/v1/models" => Reply::json(json!({ "data": [{ "id": "q", "owned_by": "unsloth-studio" }] })),
                "/api/settings/openai-auto-switch" => Reply::json(json!({ "enabled": on })),
                _ => Reply::status(404, ""),
            });
            assert_eq!(Resident::find(&server(&http.url, "q")).is_some(), on);
        }
    }

    #[test]
    fn a_server_without_an_unload_call_is_not_found() {
        let http = FakeHttp::start(|_, path, _| match path {
            "/health" => Reply::json(json!({ "status": "ok" })),
            "/v1/models" => Reply::json(json!({ "data": [{ "id": "m", "owned_by": "llamacpp" }] })),
            _ => Reply::status(404, ""),
        });
        assert!(Resident::find(&server(&http.url, "m")).is_none());
    }

    #[test]
    fn this_machine_is_recognised_by_any_of_its_addresses() {
        assert!(on_this_machine("http://localhost:8080/v1"));
        assert!(on_this_machine("http://127.0.0.1:8888/v1"));
        assert!(on_this_machine("http://[::1]:8888/v1"));
        assert!(!on_this_machine("http://192.0.2.1:8080/v1"), "a documentation address, never ours");
        assert!(!on_this_machine("not a url"));
        // The address this machine would use to reach the network, if it has one.
        let s = UdpSocket::bind("0.0.0.0:0").unwrap();
        if s.connect("192.0.2.1:9").is_ok() {
            let ip = s.local_addr().unwrap().ip();
            assert!(on_this_machine(&format!("http://{ip}:8080/v1")), "{ip}");
        }
    }
}
