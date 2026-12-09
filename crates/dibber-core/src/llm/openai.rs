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
    gate,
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
        body
    }
}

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
                            "function": { "name": c.name, "arguments": c.arguments }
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
                return Err(ModelError::from_response(
                    format!("{url} returned HTTP {code}: {body}"),
                    Some(code),
                    &body,
                )
                .into());
            }
            // Connection refused, DNS, timeout: the server isn't there (yet).
            Err(e) => return Err(ModelError::new(ModelErrorKind::Unreachable, format!("{url}: {e}")).into()),
        };
        read_sse(BufReader::new(resp.into_reader()), on_delta)
    }

    fn acquire(&self, cancelled: &dyn Fn() -> bool, on_wait: &mut dyn FnMut(&str)) -> Option<Permit> {
        let Some(limit) = self.model.max_concurrent else { return Some(Permit::unlimited()) };
        let note = format!("waiting for a free slot on {}", self.model.base_url);
        gate::gate_for(&self.model.base_url, limit as usize).acquire(cancelled, &mut || on_wait(&note))
    }

    fn model_name(&self) -> String {
        self.model.name.clone()
    }

    fn vision(&self) -> bool {
        !self.images_refused.load(Ordering::Relaxed)
            && *self.vision.get_or_init(|| self.model.vision.unwrap_or_else(|| detect_vision(&self.model)))
    }

    fn context_tokens(&self) -> Option<u32> {
        self.model.context_tokens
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
