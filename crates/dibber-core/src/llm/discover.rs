//! First-run model setup: look for local model servers on their default
//! ports and list what each offers, so a new user can pick a model with one
//! click instead of editing config.
//!
//! What each server tells us (checked against each server's docs):
//! - Ollama: `GET /api/tags` lists models; `POST /api/show` gives
//!   `capabilities` (`"tools"`, `"vision"`) and `model_info."<arch>.context_length"`.
//!   <https://github.com/ollama/ollama/blob/main/docs/api.md>
//! - LM Studio: `GET /api/v1/models` gives `type`, `capabilities.vision`,
//!   `capabilities.trained_for_tool_use` and `max_context_length`
//!   (<https://lmstudio.ai/docs/developer/rest/list>); older builds only have
//!   `GET /api/v0/models` (`type`, `max_context_length`, no tool flag).
//! - llama.cpp: `GET /v1/models` lists the model; `GET /props` gives
//!   `default_generation_settings.n_ctx`, `modalities.vision` and
//!   `chat_template_caps` (`supports_tool_calls`, `supports_tools`: see
//!   `caps::to_map` in llama.cpp's common/jinja/caps.cpp), else unknown.
//!
//! Anything a server doesn't say stays `None` ("unknown": still selectable).

use std::time::Duration;

use serde_json::{Value, json};

use super::openai::{llamacpp_vision, ollama_vision};

/// How long each request may take. Local servers answer at once; a port that
/// is closed or taken by something else must not hold up the first-run card.
const PROBE_TIMEOUT: Duration = Duration::from_millis(1500);

/// The servers' default addresses: (kind, OpenAI-compatible base url).
/// `127.0.0.1` and not `localhost`: Windows tries `localhost` over IPv6 first
/// and takes two seconds to find out that the server only listens on IPv4.
pub const DEFAULT_SERVERS: [(&str, &str); 3] = [
    ("ollama", "http://127.0.0.1:11434/v1"),
    ("lmstudio", "http://127.0.0.1:1234/v1"),
    ("llamacpp", "http://127.0.0.1:8080/v1"),
];

/// A model found on a local server.
#[derive(Clone, Debug, PartialEq)]
pub struct FoundModel {
    pub id: String,
    /// Can it call tools (which Dibber's agents need)? None = the server doesn't say.
    pub tools: Option<bool>,
    pub vision: Option<bool>,
    pub context_tokens: Option<u32>,
}

/// A local model server found by probing the usual ports.
#[derive(Clone, Debug, PartialEq)]
pub struct FoundServer {
    /// "ollama", "lmstudio" or "llamacpp".
    pub kind: &'static str,
    pub base_url: String,
    /// Tool-capable first, then unknown, then known not to call tools.
    pub models: Vec<FoundModel>,
}

/// Probe the three default ports in parallel; returns the servers that answered.
pub fn discover_local() -> Vec<FoundServer> {
    let http = ureq::AgentBuilder::new().timeout(PROBE_TIMEOUT).build();
    std::thread::scope(|s| {
        let jobs: Vec<_> = DEFAULT_SERVERS
            .iter()
            .map(|&(kind, base)| {
                let http = &http;
                // Some servers listen on IPv6 only. A closed port takes its time
                // to say so, hence both at once.
                let v6 = s.spawn(move || probe(http, kind, &base.replace("127.0.0.1", "[::1]")));
                s.spawn(move || probe(http, kind, base).or_else(|| v6.join().ok().flatten()))
            })
            .collect();
        jobs.into_iter().filter_map(|j| j.join().ok().flatten()).collect()
    })
}

fn probe(http: &ureq::Agent, kind: &'static str, base_url: &str) -> Option<FoundServer> {
    let host = base_url.trim_end_matches("/v1");
    let get = |path: &str| -> Option<Value> { http.get(&format!("{host}{path}")).call().ok()?.into_json().ok() };
    let mut models = match kind {
        "ollama" => probe_ollama(http, host, &get)?,
        "lmstudio" => get("/api/v1/models")
            .and_then(|v| parse_lmstudio(&v))
            .or_else(|| get("/api/v0/models").and_then(|v| parse_lmstudio(&v)))?,
        _ => parse_llamacpp(&get("/props")?, &get("/v1/models")?)?,
    };
    sort_models(&mut models);
    Some(FoundServer { kind, base_url: base_url.to_string(), models })
}

/// Ollama: list the models, then ask `/api/show` about each (in parallel).
fn probe_ollama(http: &ureq::Agent, host: &str, get: &dyn Fn(&str) -> Option<Value>) -> Option<Vec<FoundModel>> {
    let names = get("/api/tags").and_then(|v| parse_ollama_names(&v))?;
    Some(std::thread::scope(|s| {
        let jobs: Vec<_> = names
            .iter()
            .map(|name| {
                s.spawn(move || {
                    let shown = http
                        .post(&format!("{host}/api/show"))
                        .send_json(json!({ "model": name }))
                        .ok()
                        .and_then(|r| r.into_json::<Value>().ok());
                    parse_ollama_show(name, shown.as_ref())
                })
            })
            .collect();
        jobs.into_iter().filter_map(|j| j.join().ok()).collect()
    }))
}

// ---------------------------------------------------------------------------
// Parsers (pure, tested below)
// ---------------------------------------------------------------------------

/// Ollama `/api/tags`: `{"models": [{"name": "llama3.2:3b"}]}`.
fn parse_ollama_names(v: &Value) -> Option<Vec<String>> {
    let names = v.get("models")?.as_array()?.iter().filter_map(|e| e.get("name")?.as_str().map(String::from));
    Some(names.collect())
}

/// Ollama `/api/show` (None = the call failed): `capabilities` and `model_info`.
/// Models that only embed have no `completion` capability and are not chat models,
/// but they are rare enough in a chat picker that we only flag tools and vision.
fn parse_ollama_show(name: &str, v: Option<&Value>) -> FoundModel {
    let tools = v.and_then(|v| v.get("capabilities")?.as_array()).map(|caps| caps.iter().any(|c| c == "tools"));
    // `model_info` keys are prefixed with the architecture: "llama.context_length".
    let context_tokens = v
        .and_then(|v| v.get("model_info")?.as_object())
        .and_then(|info| info.iter().find(|(k, _)| k.ends_with(".context_length")))
        .and_then(|(_, n)| n.as_u64())
        .and_then(|n| u32::try_from(n).ok());
    FoundModel { id: name.to_string(), tools, vision: v.and_then(ollama_vision), context_tokens }
}

/// LM Studio `/api/v1/models` (`{"models": [...]}`) or the older
/// `/api/v0/models` (`{"data": [...]}`). Embedding models are left out.
fn parse_lmstudio(v: &Value) -> Option<Vec<FoundModel>> {
    let list = v.get("models").or_else(|| v.get("data"))?.as_array()?;
    let models = list
        .iter()
        .filter(|m| matches!(m["type"].as_str(), Some("llm" | "vlm")))
        .filter_map(|m| {
            let id = m.get("key").or_else(|| m.get("id"))?.as_str()?.to_string();
            let vision = m
                .pointer("/capabilities/vision")
                .and_then(Value::as_bool)
                .or_else(|| m["type"].as_str().map(|t| t == "vlm"));
            Some(FoundModel {
                id,
                tools: m.pointer("/capabilities/trained_for_tool_use").and_then(Value::as_bool),
                vision,
                context_tokens: m["max_context_length"].as_u64().and_then(|n| u32::try_from(n).ok()),
            })
        })
        .collect();
    Some(models)
}

/// llama.cpp: model ids from `/v1/models`, the rest from `/props`. Returns
/// None when `/props` doesn't look like llama.cpp (something else owns the port).
fn parse_llamacpp(props: &Value, models: &Value) -> Option<Vec<FoundModel>> {
    props.get("default_generation_settings").or_else(|| props.get("chat_template"))?;
    let ids = models.get("data")?.as_array()?.iter().filter_map(|e| e.get("id")?.as_str());
    // The server itself decides on `supports_tool_calls` (can the template
    // render the model's calls); older builds may only say `supports_tools`.
    let caps = |k: &str| props.pointer(&format!("/chat_template_caps/{k}")).and_then(Value::as_bool);
    let tools = caps("supports_tool_calls").or_else(|| caps("supports_tools"));
    let context_tokens =
        props.pointer("/default_generation_settings/n_ctx").and_then(Value::as_u64).and_then(|n| u32::try_from(n).ok());
    let vision = llamacpp_vision(props);
    Some(ids.map(|id| FoundModel { id: id.to_string(), tools, vision, context_tokens }).collect())
}

/// Tool-capable first, then unknown, then known not to call tools; then by id.
fn sort_models(models: &mut [FoundModel]) {
    let rank = |m: &FoundModel| match m.tools {
        Some(true) => 0,
        None => 1,
        Some(false) => 2,
    };
    models.sort_by(|a, b| rank(a).cmp(&rank(b)).then_with(|| a.id.cmp(&b.id)));
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_ollama_show() {
        let names = parse_ollama_names(&json!({"models": [{"name": "llava:7b"}, {"name": "x"}]})).unwrap();
        assert_eq!(names, vec!["llava:7b", "x"]);
        // Shape from the Ollama API docs (abridged).
        let show = json!({
            "details": {"family": "llama"},
            "model_info": {"general.architecture": "llama", "llama.context_length": 8192, "general.parameter_count": 7},
            "capabilities": ["completion", "vision", "tools"]
        });
        let m = parse_ollama_show("llava:7b", Some(&show));
        assert_eq!(m.tools, Some(true));
        assert_eq!(m.vision, Some(true));
        assert_eq!(m.context_tokens, Some(8192));
        let plain = parse_ollama_show("a", Some(&json!({"capabilities": ["completion"]})));
        assert_eq!((plain.tools, plain.vision, plain.context_tokens), (Some(false), Some(false), None));
        // A failed /api/show says nothing.
        let none = parse_ollama_show("a", None);
        assert_eq!((none.tools, none.vision), (None, None));
    }

    #[test]
    fn reads_lmstudio_lists() {
        let v1 = json!({"models": [
            {"type": "llm", "key": "gemma", "capabilities": {"vision": true, "trained_for_tool_use": true}, "max_context_length": 262144},
            {"type": "llm", "key": "old", "capabilities": {"vision": false, "trained_for_tool_use": false}, "max_context_length": null},
            {"type": "embedding", "key": "nomic", "max_context_length": 2048}
        ]});
        let m = parse_lmstudio(&v1).unwrap();
        assert_eq!(m.len(), 2);
        assert_eq!(
            m[0],
            FoundModel { id: "gemma".into(), tools: Some(true), vision: Some(true), context_tokens: Some(262144) }
        );
        assert_eq!((m[1].tools, m[1].context_tokens), (Some(false), None));
        // The v0 shape: no tool flag.
        let v0 = json!({"object": "list", "data": [
            {"id": "qwen2-vl-7b-instruct", "type": "vlm", "max_context_length": 32768},
            {"id": "meta-llama-3.1-8b-instruct", "type": "llm", "max_context_length": 131072},
            {"id": "text-embedding-nomic", "type": "embeddings", "max_context_length": 2048}
        ]});
        let m = parse_lmstudio(&v0).unwrap();
        assert_eq!(m.len(), 2);
        assert_eq!((m[0].tools, m[0].vision, m[0].context_tokens), (None, Some(true), Some(32768)));
        assert_eq!(m[1].vision, Some(false));
        assert!(parse_lmstudio(&json!({"error": "nope"})).is_none());
    }

    #[test]
    fn reads_llamacpp_props() {
        let models = json!({"data": [{"id": "../models/Meta-Llama-3.1-8B-Instruct-Q4_K_M.gguf"}]});
        let props = json!({
            "default_generation_settings": {"n_ctx": 4096},
            "chat_template": "...",
            "chat_template_caps": {},
            "modalities": {"vision": false}
        });
        let m = parse_llamacpp(&props, &models).unwrap();
        assert_eq!(m.len(), 1);
        assert_eq!((m[0].tools, m[0].vision, m[0].context_tokens), (None, Some(false), Some(4096)));
        let with_flag = json!({"default_generation_settings": {}, "chat_template_caps": {"supports_tools": true}});
        assert_eq!(parse_llamacpp(&with_flag, &models).unwrap()[0].tools, Some(true));
        // Not llama.cpp.
        assert!(parse_llamacpp(&json!({"detail": "not found"}), &models).is_none());
    }

    /// A server that only listens on 127.0.0.1, like most, answers in time.
    #[test]
    fn finds_a_server_that_only_listens_on_ipv4() {
        use crate::llm::fake_http::{FakeHttp, Reply};
        let server = FakeHttp::start(|_, path, _| match path {
            "/props" => Reply::json(json!({"default_generation_settings": {"n_ctx": 4096}})),
            _ => Reply::json(json!({"data": [{"id": "m"}]})),
        });
        let http = ureq::AgentBuilder::new().timeout(PROBE_TIMEOUT).build();
        let found = probe(&http, "llamacpp", &format!("{}/v1", server.url)).unwrap();
        assert_eq!(found.models[0].id, "m");
        assert!(DEFAULT_SERVERS.iter().all(|(_, url)| url.contains("127.0.0.1")));
    }

    #[test]
    fn sorts_tool_capable_first() {
        let m = |id: &str, tools| FoundModel { id: id.into(), tools, vision: None, context_tokens: None };
        let mut list = vec![m("b", Some(false)), m("c", None), m("z", Some(true)), m("a", Some(true))];
        sort_models(&mut list);
        let ids: Vec<_> = list.iter().map(|m| m.id.as_str()).collect();
        assert_eq!(ids, ["a", "z", "c", "b"]);
    }
}
