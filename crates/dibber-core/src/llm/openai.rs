//! OpenAI-compatible `/v1/chat/completions` client with streaming + tool calls.
//!
//! Works with Ollama, LM Studio, llama.cpp server, vLLM, OpenRouter and OpenAI.
//! Blocking on purpose: each agent runs on its own thread, so plain
//! sequential code is easiest to read and debug.

use std::collections::BTreeMap;
use std::io::{BufRead, BufReader};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{LazyLock, Mutex, OnceLock};
use std::time::Duration;

use anyhow::{Result, bail};
use base64::Engine;
use serde_json::{Value, json};

use super::{
    ChatResponse, Delta, ModelError, ModelErrorKind, ModelServer, Msg, Permit, Provider, ToolCall, ToolSpec, Usage,
    gate, gpu,
};
use crate::config::ResolvedModel;

/// The OpenAI-compatible chat client (Ollama, LM Studio, OpenRouter and the like).
pub struct OpenAiCompat {
    model: ResolvedModel,
    http: ureq::Agent,
    /// Vision support, decided on first use (config, else asked from the server).
    vision: OnceLock<bool>,
    /// The server refused a request with images: stop sending them.
    images_refused: AtomicBool,
}

impl OpenAiCompat {
    /// A client for the resolved model.
    pub fn new(model: ResolvedModel) -> Self {
        let http = ureq::AgentBuilder::new()
            .timeout_connect(Duration::from_secs(10))
            // Local models can think for a long time before the first token.
            .timeout_read(Duration::from_secs(600))
            .build();
        Self { model, http, vision: OnceLock::new(), images_refused: AtomicBool::new(false) }
    }

    fn request_body(&self, msgs: &[Msg], tools: &[ToolSpec]) -> Value {
        let mut body = json!({
            "model": self.model.model,
            "messages": msgs.iter().map(msg_to_json).collect::<Vec<_>>(),
            "stream": true,
            "stream_options": { "include_usage": true },
        });
        if !tools.is_empty() {
            body["tools"] = tools
                .iter()
                .map(|t| {
                    json!({
                        "type": "function",
                        "function": { "name": t.name, "description": t.description, "parameters": t.parameters }
                    })
                })
                .collect();
        }
        if let Some(t) = self.model.temperature {
            body["temperature"] = json!(t);
        }
        if let Some(p) = self.model.top_p {
            body["top_p"] = json!(p);
        }
        if let Some(s) = self.model.seed {
            body["seed"] = json!(s);
        }
        if let Some(n) = self.model.max_tokens {
            body["max_tokens"] = json!(n);
        }
        // The model's own extras go in last, so a server's knob wins, but
        // the fields the request needs cannot be overwritten by accident.
        for (k, v) in &self.model.extra_body {
            if !RESERVED_BODY_KEYS.contains(&k.as_str()) {
                body[k.clone()] = v.clone();
            }
        }
        body
    }
}

/// Request fields `extra_body` may not overwrite.
const RESERVED_BODY_KEYS: &[&str] = &["model", "messages", "stream", "stream_options", "tools"];

fn msg_to_json(m: &Msg) -> Value {
    match m {
        Msg::System(s) => json!({ "role": "system", "content": s }),
        Msg::User(s) => json!({ "role": "user", "content": s }),
        Msg::UserImages { text, images } => {
            let mut parts = vec![json!({ "type": "text", "text": text })];
            for png in images {
                let url = format!("data:image/png;base64,{}", base64::engine::general_purpose::STANDARD.encode(png));
                parts.push(json!({ "type": "image_url", "image_url": { "url": url } }));
            }
            json!({ "role": "user", "content": parts })
        }
        Msg::Assistant { text, tool_calls } => {
            let mut v = json!({ "role": "assistant", "content": text });
            if !tool_calls.is_empty() {
                v["tool_calls"] = tool_calls
                    .iter()
                    .map(|c| {
                        json!({
                            "id": c.id, "type": "function",
                            "function": { "name": c.name, "arguments": readable_arguments(&c.arguments) }
                        })
                    })
                    .collect();
            }
            v
        }
        Msg::Tool { call_id, content } => {
            json!({ "role": "tool", "tool_call_id": call_id, "content": content })
        }
    }
}

/// Some servers parse the arguments of earlier calls and refuse the whole
/// conversation when one was cut off, so it could never go on. The tool's own
/// answer already tells the model that its call couldn't be read.
fn readable_arguments(arguments: &str) -> &str {
    match serde_json::from_str::<Value>(arguments) {
        Ok(Value::Object(_)) => arguments,
        _ => "{}",
    }
}

impl Provider for OpenAiCompat {
    fn chat(&self, msgs: &[Msg], tools: &[ToolSpec], on_delta: &mut dyn FnMut(Delta)) -> Result<ChatResponse> {
        let url = format!("{}/chat/completions", self.model.base_url);
        let has_images = msgs.iter().any(|m| matches!(m, Msg::UserImages { .. }));
        let stripped;
        let msgs = if has_images && self.images_refused.load(Ordering::Relaxed) {
            stripped = without_images(msgs);
            &stripped[..]
        } else {
            msgs
        };
        let mut req = self.http.post(&url).set("Content-Type", "application/json");
        if let Some(key) = &self.model.api_key {
            req = req.set("Authorization", &format!("Bearer {key}"));
        }
        let resp = match req.send_json(self.request_body(msgs, tools)) {
            Ok(r) => r,
            // Images rejected (the model can't read them after all): drop them and go on.
            Err(ureq::Error::Status(400..=499, _)) if has_images && !self.images_refused.load(Ordering::Relaxed) => {
                self.images_refused.store(true, Ordering::Relaxed);
                return self.chat(msgs, tools, on_delta);
            }
            Err(ureq::Error::Status(code, r)) => {
                let body = r.into_string().unwrap_or_default();
                let err = ModelError::from_response(format!("{url} returned HTTP {code}: {body}"), Some(code), &body);
                // A refusal that names a size: remember the window the server
                // says it has, so later runs in this app session assume it.
                if err.kind == ModelErrorKind::ContextTooLong
                    && let Some(n) = context_limit_from_error(&body)
                {
                    CONTEXT_CACHE.lock().unwrap().insert((self.model.base_url.clone(), self.model.model.clone()), n);
                    let message = format!(
                        "{} (the server's window looks like {n} tokens; Dibber assumes that from its next run)",
                        err.message
                    );
                    return Err(ModelError::new(err.kind, message).into());
                }
                return Err(err.into());
            }
            // Connection refused, DNS, timeout: the server isn't there (yet).
            Err(e) => return Err(ModelError::new(ModelErrorKind::Unreachable, format!("{url}: {e}")).into()),
        };
        read_sse(BufReader::new(resp.into_reader()), on_delta)
    }

    fn acquire(&self, cancelled: &dyn Fn() -> bool, on_wait: &mut dyn FnMut(&str)) -> Option<Permit> {
        let mut permit = match self.model.max_concurrent {
            Some(limit) => {
                let note = format!("waiting for a free slot on {}", self.model.base_url);
                gate::gate_for(&self.model.base_url, limit as usize).acquire(cancelled, &mut || on_wait(&note))?
            }
            None => Permit::unlimited(),
        };
        // Last, so a call that queues for its slot doesn't hold up an asset pass.
        if self.model.shares_gpu {
            permit.gpu = Some(gpu::shared().chat(cancelled, on_wait)?);
        }
        Some(permit)
    }

    fn model_name(&self) -> String {
        self.model.name.clone()
    }

    fn vision(&self) -> bool {
        !self.images_refused.load(Ordering::Relaxed)
            && *self.vision.get_or_init(|| self.model.vision.unwrap_or_else(|| detect_vision(&self.model)))
    }

    fn context_tokens(&self) -> Option<u32> {
        // What the config says, else what the server says about itself.
        self.model.context_tokens.or_else(|| detect_context(&self.model))
    }

    fn server(&self) -> Option<ModelServer> {
        Some(ModelServer {
            name: self.model.name.clone(),
            model: self.model.model.clone(),
            base_url: self.model.base_url.clone(),
            api_key: self.model.api_key.clone(),
            api_key_env: self.model.api_key_env.clone(),
        })
    }
}

/// The same conversation with screenshots replaced by a note.
fn without_images(msgs: &[Msg]) -> Vec<Msg> {
    msgs.iter()
        .map(|m| match m {
            Msg::UserImages { text, .. } => {
                Msg::User(format!("{text} [image not shown: this model can't read images]"))
            }
            m => m.clone(),
        })
        .collect()
}

// ---------------------------------------------------------------------------
// Vision detection
// ---------------------------------------------------------------------------

/// (base_url, model) -> can read images. Asked once per app run.
static VISION_CACHE: LazyLock<Mutex<BTreeMap<(String, String), bool>>> = LazyLock::new(Default::default);

/// Ask the server whether a model reads images. OpenAI-compatible APIs have
/// no standard way to say so, so try what the common servers offer:
/// Ollama (`/api/show` capabilities), LM Studio (`/api/v0/models`, type
/// `vlm`) and OpenRouter-style `/models` (input modalities). Unknown = no;
/// set `vision = true` on the model in config.toml to override.
pub fn detect_vision(m: &ResolvedModel) -> bool {
    let key = (m.base_url.clone(), m.model.clone());
    if let Some(v) = VISION_CACHE.lock().unwrap().get(&key) {
        return *v;
    }
    let http = ureq::AgentBuilder::new().timeout(Duration::from_secs(5)).build();
    let auth = m.api_key.as_ref().map(|k| format!("Bearer {k}"));
    let get = |url: &str| -> Option<Value> {
        let mut req = http.get(url);
        if let Some(a) = &auth {
            req = req.set("Authorization", a);
        }
        req.call().ok()?.into_json().ok()
    };
    let host = m.base_url.trim_end_matches('/').trim_end_matches("/v1");
    let found = http
        .post(&format!("{host}/api/show"))
        .send_json(json!({ "model": m.model }))
        .ok()
        .and_then(|r| r.into_json::<Value>().ok())
        .and_then(|v| ollama_vision(&v))
        .or_else(|| get(&format!("{host}/api/v0/models/{}", m.model)).and_then(|v| lmstudio_vision(&v)))
        .or_else(|| get(&format!("{host}/props")).and_then(|v| llamacpp_vision(&v)))
        .or_else(|| get(&format!("{}/models", m.base_url)).and_then(|v| models_list_vision(&v, &m.model)))
        .unwrap_or(false);
    VISION_CACHE.lock().unwrap().insert(key, found);
    found
}

/// Ollama `/api/show`: `{"capabilities": ["completion", "vision", ...]}`.
pub(super) fn ollama_vision(v: &Value) -> Option<bool> {
    let caps = v.get("capabilities")?.as_array()?;
    Some(caps.iter().any(|c| c == "vision"))
}

/// LM Studio `/api/v0/models/<id>`: `{"type": "vlm" | "llm" | ...}`.
fn lmstudio_vision(v: &Value) -> Option<bool> {
    Some(v.get("type")?.as_str()? == "vlm")
}

/// llama.cpp server (and Unsloth Studio) `/props`: `{"modalities": {"vision": true}}`.
pub(super) fn llamacpp_vision(v: &Value) -> Option<bool> {
    v.pointer("/modalities/vision")?.as_bool()
}

/// `/models` lists (OpenRouter and friends): the model's input modalities.
fn models_list_vision(v: &Value, model: &str) -> Option<bool> {
    let entry = v.get("data")?.as_array()?.iter().find(|e| e["id"] == model)?;
    let has_image = |p: &str| entry.pointer(p).and_then(Value::as_array).map(|a| a.iter().any(|m| m == "image"));
    has_image("/architecture/input_modalities")
        .or_else(|| has_image("/input_modalities"))
        .or_else(|| entry.pointer("/capabilities/vision").and_then(Value::as_bool))
}

// ---------------------------------------------------------------------------
// Context window detection
// ---------------------------------------------------------------------------

/// (base_url, model) -> the context window the server reported. Asked once
/// per app run, like the vision cache.
static CONTEXT_CACHE: LazyLock<Mutex<BTreeMap<(String, String), u32>>> = LazyLock::new(Default::default);

/// The context window a server reports for a model, if it reports one at
/// all. Tries the OpenAI-style `/models` list first (`context_length`, the
/// field OpenRouter and llama.cpp-based servers carry), then llama.cpp's
/// `/props` (`n_ctx`, the context the server actually allocated). None =
/// the server doesn't say; the loop falls back to its default window.
pub fn detect_context(m: &ResolvedModel) -> Option<u32> {
    let key = (m.base_url.clone(), m.model.clone());
    if let Some(v) = CONTEXT_CACHE.lock().unwrap().get(&key) {
        return Some(*v);
    }
    let found = probe_context(m);
    if let Some(v) = found {
        CONTEXT_CACHE.lock().unwrap().insert(key, v);
    }
    found
}

fn probe_context(m: &ResolvedModel) -> Option<u32> {
    let http = ureq::AgentBuilder::new().timeout(Duration::from_secs(5)).build();
    let auth = m.api_key.as_ref().map(|k| format!("Bearer {k}"));
    let get = |url: &str| -> Option<Value> {
        let mut req = http.get(url);
        if let Some(a) = &auth {
            req = req.set("Authorization", a);
        }
        req.call().ok()?.into_json().ok()
    };
    let base = m.base_url.trim_end_matches('/');
    let host = base.trim_end_matches("/v1");
    get(&format!("{base}/models"))
        .and_then(|v| models_list_context(&v, &m.model))
        .or_else(|| get(&format!("{host}/props")).and_then(|v| llamacpp_context(&v)))
}

/// An OpenAI-style `/models` list entry's `context_length`.
pub(super) fn models_list_context(v: &Value, model: &str) -> Option<u32> {
    let entry = v.get("data")?.as_array()?.iter().find(|e| e["id"] == model)?;
    as_u32(entry.get("context_length")?)
}

/// llama.cpp-style `/props`: the context the server allocated for the model.
pub(super) fn llamacpp_context(v: &Value) -> Option<u32> {
    as_u32(v.pointer("/default_generation_settings/n_ctx")?)
}

fn as_u32(v: &Value) -> Option<u32> {
    v.as_u64().and_then(|n| u32::try_from(n).ok())
}

/// A context limit named in an error body, for the servers that say it:
/// OpenAI and vLLM write "maximum context length is N tokens", others put
/// the number near "context length exceeded". Best effort: None just means
/// the loop keeps the window it assumed. Sizes under 512 are refused, so a
/// number that is really an HTTP code is not taken for a window.
pub fn context_limit_from_error(body: &str) -> Option<u32> {
    static PATTERNS: LazyLock<Vec<regex::Regex>> = LazyLock::new(|| {
        [r"(?i)maximum context length is\s+(\d+)", r"(?i)context (?:window|size|length)[^0-9]{0,12}?(\d{3,9})"]
            .iter()
            .map(|p| regex::Regex::new(p).expect("valid pattern"))
            .collect()
    });
    for re in PATTERNS.iter() {
        if let Some(n) = re.captures(body).and_then(|c| c.get(1)).and_then(|m| m.as_str().parse::<u32>().ok())
            && n >= 512
        {
            return Some(n);
        }
    }
    None
}

// ---------------------------------------------------------------------------
// Model discovery
// ---------------------------------------------------------------------------

/// The model ids a server offers, sorted. Tries the OpenAI-style
/// `{base_url}/models` first (OpenAI, OpenRouter, LM Studio, llama.cpp, vLLM,
/// recent Ollama), then Ollama's own `/api/tags`.
pub fn list_models(base_url: &str, api_key: Option<&str>) -> Result<Vec<String>> {
    let http = ureq::AgentBuilder::new().timeout(Duration::from_secs(5)).build();
    let base = base_url.trim_end_matches('/');
    let host = base.trim_end_matches("/v1");
    let get = |url: &str| -> Result<Value> {
        let mut req = http.get(url);
        if let Some(k) = api_key {
            req = req.set("Authorization", &format!("Bearer {k}"));
        }
        match req.call() {
            Ok(r) => Ok(r.into_json()?),
            Err(ureq::Error::Status(code, r)) => {
                let body = r.into_string().unwrap_or_default();
                bail!("GET {url}: HTTP {code} {}", body.chars().take(200).collect::<String>())
            }
            Err(e) => bail!("GET {url}: {e}"),
        }
    };
    let openai_url = format!("{base}/models");
    let first = get(&openai_url)
        .and_then(|v| parse_models_list(&v).ok_or_else(|| anyhow::anyhow!("GET {openai_url}: no `data` list")));
    let ids = match first {
        Ok(ids) if !ids.is_empty() => ids,
        Ok(_) | Err(_) if host != base => {
            let tags_url = format!("{host}/api/tags");
            match get(&tags_url).ok().and_then(|v| parse_ollama_tags(&v)) {
                Some(ids) => ids,
                None => first?,
            }
        }
        other => other?,
    };
    Ok(ids)
}

/// OpenAI-style `{"data": [{"id": "..."}]}`.
fn parse_models_list(v: &Value) -> Option<Vec<String>> {
    let ids = v.get("data")?.as_array()?.iter().filter_map(|e| e.get("id")?.as_str().map(String::from));
    Some(sorted(ids))
}

/// Ollama `/api/tags`: `{"models": [{"name": "qwen2.5-coder:14b"}]}`.
fn parse_ollama_tags(v: &Value) -> Option<Vec<String>> {
    let ids = v.get("models")?.as_array()?.iter().filter_map(|e| e.get("name")?.as_str().map(String::from));
    Some(sorted(ids))
}

fn sorted(ids: impl Iterator<Item = String>) -> Vec<String> {
    let mut v: Vec<String> = ids.collect();
    v.sort();
    v.dedup();
    v
}

/// Parse a server-sent-events stream of chat completion chunks.
///
/// Text arrives in `delta.content`. Tool calls arrive in pieces in
/// `delta.tool_calls[]`, keyed by `index`; their `arguments` strings must be
/// concatenated.
fn read_sse(reader: impl BufRead, on_delta: &mut dyn FnMut(Delta)) -> Result<ChatResponse> {
    let mut out = ChatResponse::default();
    for line in reader.lines() {
        // The connection dropped mid-reply: the server went away.
        let line =
            line.map_err(|e| ModelError::new(ModelErrorKind::Unreachable, format!("model stream broke: {e}")))?;
        let Some(data) = line.strip_prefix("data:") else { continue };
        let data = data.trim();
        if data == "[DONE]" {
            break;
        }
        let chunk: Value = serde_json::from_str(data)?;
        if let Some(err) = chunk.get("error") {
            let text = err.to_string();
            return Err(ModelError::from_response(format!("model error: {text}"), None, &text).into());
        }
        if let Some(u) = chunk.get("usage").filter(|u| !u.is_null()) {
            out.usage = Usage {
                prompt_tokens: u["prompt_tokens"].as_u64().unwrap_or(0),
                completion_tokens: u["completion_tokens"].as_u64().unwrap_or(0),
                cached_tokens: u.pointer("/prompt_tokens_details/cached_tokens").and_then(Value::as_u64).unwrap_or(0),
            };
        }
        let Some(delta) = chunk.pointer("/choices/0/delta") else { continue };

        // llama.cpp/Unsloth/vLLM use `reasoning_content`; OpenRouter uses `reasoning`.
        for key in ["reasoning_content", "reasoning"] {
            if let Some(t) = delta[key].as_str().filter(|s| !s.is_empty()) {
                on_delta(Delta::Thinking(t));
            }
        }
        if let Some(text) = delta["content"].as_str().filter(|s| !s.is_empty()) {
            out.text.push_str(text);
            on_delta(Delta::Text(text));
        }
        for (pos, tc) in delta["tool_calls"].as_array().into_iter().flatten().enumerate() {
            let i = tc["index"].as_u64().map(|i| i as usize).unwrap_or(pos);
            while out.tool_calls.len() <= i {
                out.tool_calls.push(ToolCall { id: String::new(), name: String::new(), arguments: String::new() });
            }
            let call = &mut out.tool_calls[i];
            if let Some(id) = tc["id"].as_str() {
                call.id = id.to_string();
            }
            if let Some(name) = tc.pointer("/function/name").and_then(Value::as_str) {
                call.name.push_str(name);
            }
            // Most servers stream a string; a few send a whole JSON object.
            match tc.pointer("/function/arguments") {
                Some(Value::String(s)) => call.arguments.push_str(s),
                Some(v @ Value::Object(_)) => call.arguments = v.to_string(),
                _ => {}
            }
        }
    }
    // Some local servers omit ids; the next request needs them to match up.
    for (i, c) in out.tool_calls.iter_mut().enumerate() {
        if c.id.is_empty() {
            c.id = format!("call_{i}");
        }
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;
    use std::io::{Read, Write};

    /// A resolved model for tests: everything unset but what the test names.
    fn resolved(base_url: &str, model: &str) -> ResolvedModel {
        ResolvedModel {
            name: "m".into(),
            base_url: base_url.into(),
            api_key: None,
            api_key_env: String::new(),
            model: model.into(),
            temperature: None,
            vision: None,
            context_tokens: None,
            top_p: None,
            seed: None,
            max_tokens: None,
            extra_body: BTreeMap::new(),
            max_concurrent: None,
            shares_gpu: false,
        }
    }

    #[test]
    fn reads_context_from_models_lists_and_props() {
        // The shape a llama.cpp-based server returns for /v1/models.
        let list = json!({"data": [
            {"id": "other", "context_length": 32768},
            {"id": "qwen4", "context_length": 256000}
        ]});
        assert_eq!(models_list_context(&list, "qwen4"), Some(256000));
        assert_eq!(models_list_context(&list, "missing"), None);
        let props = json!({"default_generation_settings": {"n_ctx": 16384}});
        assert_eq!(llamacpp_context(&props), Some(16384));
        assert_eq!(llamacpp_context(&json!({})), None);
    }

    #[test]
    fn reads_a_context_limit_from_error_bodies() {
        let openai = "This model's maximum context length is 8192 tokens. However, you requested about 9000 tokens in the prompt.";
        assert_eq!(context_limit_from_error(openai), Some(8192));
        let vllm = "This model's maximum context length is 4096 tokens. However, your messages result in 5000 tokens.";
        assert_eq!(context_limit_from_error(vllm), Some(4096));
        assert_eq!(context_limit_from_error("Context length exceeded (16384 tokens)"), Some(16384));
        // No number, or a number too small to be a window: nothing to learn.
        assert_eq!(context_limit_from_error("context length exceeded"), None);
        assert_eq!(context_limit_from_error("Context length exceeded (400)"), None);
    }

    #[test]
    fn sends_sampling_options_and_extra_body() {
        let mut m = resolved("http://x/v1", "the-model");
        m.temperature = Some(0.2);
        m.top_p = Some(0.95);
        m.seed = Some(7);
        m.max_tokens = Some(4096);
        m.extra_body.insert("reasoning".into(), json!({"effort": "high"}));
        m.extra_body.insert("model".into(), json!("overwrite-me"));
        let body = OpenAiCompat::new(m).request_body(&[Msg::User("hi".into())], &[]);
        assert_eq!(body["model"], json!("the-model"), "extra_body may not overwrite the model");
        // f32 config values travel as f64 in JSON, so compare near, not exact.
        assert!((body["temperature"].as_f64().unwrap() - 0.2).abs() < 1e-6);
        assert!((body["top_p"].as_f64().unwrap() - 0.95).abs() < 1e-6);
        assert_eq!(body["seed"], json!(7));
        assert_eq!(body["max_tokens"], json!(4096));
        assert_eq!(body["reasoning"], json!({"effort": "high"}));
    }

    #[test]
    fn detects_context_from_a_live_server() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(mut stream) = stream else { continue };
                let mut buf = [0u8; 1024];
                let _ = stream.read(&mut buf); // one request is enough to answer
                let body = r#"{"data": [{"id": "qwen4", "context_length": 256000}]}"#;
                let _ = write!(
                    stream,
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
            }
        });
        let m = resolved(&format!("http://{addr}/v1"), "qwen4");
        assert_eq!(detect_context(&m), Some(256000));
        // Cached: the second ask needs no server.
        assert_eq!(detect_context(&m), Some(256000));
    }

    #[test]
    fn parses_streamed_text_and_split_tool_call() {
        let stream = r#"data: {"choices":[{"delta":{"reasoning_content":"hmm, "}}]}
data: {"choices":[{"delta":{"content":"Let me "}}]}
data: {"choices":[{"delta":{"content":"look."}}]}

data: {"choices":[{"delta":{"tool_calls":[{"index":0,"id":"c1","function":{"name":"read_file","arguments":"{\"pa"}}]}}]}
data: {"choices":[{"delta":{"tool_calls":[{"index":0,"function":{"arguments":"th\":\"a.rs\"}"}}]}}]}
data: {"choices":[],"usage":{"prompt_tokens":10,"completion_tokens":5}}
data: [DONE]
"#;
        let (mut streamed, mut thought) = (String::new(), String::new());
        let r = read_sse(stream.as_bytes(), &mut |d| match d {
            Delta::Text(t) => streamed.push_str(t),
            Delta::Thinking(t) => thought.push_str(t),
        })
        .unwrap();
        assert_eq!(streamed, "Let me look.");
        assert_eq!(thought, "hmm, ");
        assert_eq!(r.text, "Let me look.");
        assert_eq!(r.tool_calls.len(), 1);
        assert_eq!(r.tool_calls[0].name, "read_file");
        assert_eq!(r.tool_calls[0].arguments, r#"{"path":"a.rs"}"#);
        assert_eq!(r.usage.completion_tokens, 5);
        assert_eq!(r.usage.cached_tokens, 0);
    }

    #[test]
    fn cached_prompt_tokens_are_read_from_the_usage_details() {
        let stream = r#"data: {"choices":[{"delta":{"content":"ok"}}]}
data: {"choices":[],"usage":{"prompt_tokens":1200,"completion_tokens":3,"prompt_tokens_details":{"cached_tokens":1024}}}
data: [DONE]
"#;
        let r = read_sse(stream.as_bytes(), &mut |_| {}).unwrap();
        assert_eq!((r.usage.prompt_tokens, r.usage.cached_tokens), (1200, 1024));
    }

    #[test]
    fn images_become_content_parts() {
        let v = msg_to_json(&Msg::UserImages { text: "shot".into(), images: vec![vec![1, 2, 3]] });
        assert_eq!(v["content"][0]["text"], "shot");
        assert_eq!(v["content"][1]["image_url"]["url"], "data:image/png;base64,AQID");
        let plain = without_images(&[Msg::UserImages { text: "shot".into(), images: vec![vec![1]] }]);
        assert!(matches!(&plain[0], Msg::User(t) if t.starts_with("shot [image not shown")));
    }

    #[test]
    fn reads_vision_capabilities() {
        assert_eq!(ollama_vision(&json!({"capabilities":["completion","vision"]})), Some(true));
        assert_eq!(ollama_vision(&json!({"capabilities":["completion","tools"]})), Some(false));
        assert_eq!(ollama_vision(&json!({"error":"model not found"})), None);
        assert_eq!(lmstudio_vision(&json!({"id":"qwen2-vl","type":"vlm"})), Some(true));
        assert_eq!(lmstudio_vision(&json!({"id":"qwen","type":"llm"})), Some(false));
        assert_eq!(llamacpp_vision(&json!({"modalities":{"vision":true,"audio":false}})), Some(true));
        assert_eq!(llamacpp_vision(&json!({"modalities":{"vision":false}})), Some(false));
        assert_eq!(llamacpp_vision(&json!({"detail":"API endpoint not found"})), None);
        let list = json!({"data":[
            {"id":"a/text","architecture":{"input_modalities":["text"]}},
            {"id":"a/vl","architecture":{"input_modalities":["text","image"]}},
            {"id":"plain"}
        ]});
        assert_eq!(models_list_vision(&list, "a/vl"), Some(true));
        assert_eq!(models_list_vision(&list, "a/text"), Some(false));
        assert_eq!(models_list_vision(&list, "plain"), None);
        assert_eq!(models_list_vision(&list, "missing"), None);
    }

    #[test]
    fn a_call_cut_off_halfway_is_not_sent_back() {
        for (wrote, sent) in [(r#"{"path":"a.rs"}"#, r#"{"path":"a.rs"}"#), (r#"{"path":"a"#, "{}"), ("", "{}")] {
            let call = ToolCall { id: "c1".into(), name: "read_file".into(), arguments: wrote.into() };
            let msg = msg_to_json(&Msg::Assistant { text: String::new(), tool_calls: vec![call] });
            assert_eq!(msg["tool_calls"][0]["function"]["arguments"], sent);
        }
    }

    #[test]
    fn fills_missing_ids_and_object_arguments() {
        let stream = r#"data: {"choices":[{"delta":{"tool_calls":[{"function":{"name":"approve","arguments":{"notes":"ok"}}}]}}]}
data: [DONE]
"#;
        let r = read_sse(stream.as_bytes(), &mut |_: Delta| {}).unwrap();
        assert_eq!(r.tool_calls[0].id, "call_0");
        assert_eq!(r.tool_calls[0].arguments, r#"{"notes":"ok"}"#);
    }

    #[test]
    fn parses_model_lists() {
        let openai = json!({"object": "list", "data": [{"id": "b"}, {"id": "a"}, {"id": "a"}, {"x": 1}]});
        assert_eq!(parse_models_list(&openai).unwrap(), vec!["a", "b"]);
        let ollama = json!({"models": [{"name": "qwen2.5-coder:14b"}, {"name": "llama3:8b"}]});
        assert_eq!(parse_ollama_tags(&ollama).unwrap(), vec!["llama3:8b", "qwen2.5-coder:14b"]);
        assert!(parse_models_list(&ollama).is_none());
    }
}
