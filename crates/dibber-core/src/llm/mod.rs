//! Provider-neutral chat types plus the `Provider` trait.
//!
//! The agent loop only speaks these types. Each backend (OpenAI-compatible
//! today, maybe native Anthropic later) converts them to its wire format.

pub mod discover;
#[cfg(test)]
pub(crate) mod fake_http;
pub mod gate;
pub mod gpu;
pub mod openai;
pub mod residency;

pub use gate::Permit;

use std::collections::VecDeque;
use std::sync::Mutex;

use anyhow::{Result, bail};
use serde::{Deserialize, Serialize};
use serde_json::Value;

/// One message in a conversation with a model.
#[derive(Clone, Debug, PartialEq)]
pub enum Msg {
    System(String),
    User(String),
    /// A user turn carrying PNG screenshots (only sent to models with vision).
    UserImages {
        text: String,
        images: Vec<Vec<u8>>,
    },
    Assistant {
        text: String,
        tool_calls: Vec<ToolCall>,
    },
    Tool {
        call_id: String,
        content: String,
    },
}

/// A tool call the model made.
#[derive(Clone, Debug, PartialEq)]
pub struct ToolCall {
    pub id: String,
    pub name: String,
    /// Raw JSON text, exactly as the model produced it.
    pub arguments: String,
}

/// A tool the model may call: name, description and argument schema.
#[derive(Clone, Debug)]
pub struct ToolSpec {
    pub name: String,
    pub description: String,
    /// JSON Schema for the arguments object.
    pub parameters: Value,
}

/// Token counts for a model call.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Usage {
    pub prompt_tokens: u64,
    pub completion_tokens: u64,
    /// Of `prompt_tokens`, how many the server reused from its prompt cache
    /// (`usage.prompt_tokens_details.cached_tokens`); 0 when it doesn't say.
    #[serde(default)]
    pub cached_tokens: u64,
}

/// The model's answer to one chat call: text, tool calls and usage.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct ChatResponse {
    pub text: String,
    pub tool_calls: Vec<ToolCall>,
    pub usage: Usage,
}

/// A streamed piece of a reply.
#[derive(Clone, Copy, Debug)]
pub enum Delta<'a> {
    /// Visible answer text.
    Text(&'a str),
    /// Reasoning models' thinking (`reasoning_content`). Shown live, never sent back.
    Thinking(&'a str),
}

/// What went wrong with a model call, sorted by what to do about it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ModelErrorKind {
    /// Server down, restarting, loading the model, or overloaded: wait and retry.
    Unreachable,
    /// The API key was refused (401/403).
    Auth,
    /// The server doesn't have this model.
    UnknownModel,
    /// The conversation no longer fits the model's context window.
    ContextTooLong,
    /// The server is fine, but it couldn't read a tool call: ask again.
    BadToolCall,
    /// Any other refusal (a bad request...): retrying won't help.
    Other,
    /// No model is set up yet (first run): the human picks one.
    NotConfigured,
}

/// A failed model call. Travels inside `anyhow::Error`; callers that care
/// use `ModelError::kind_of`.
#[derive(Clone, Debug)]
pub struct ModelError {
    pub kind: ModelErrorKind,
    pub message: String,
}

impl ModelError {
    /// An error of the given kind with a message.
    pub fn new(kind: ModelErrorKind, message: impl Into<String>) -> Self {
        Self { kind, message: message.into() }
    }

    /// An HTTP (or in-stream) error, classified from its status and body.
    pub fn from_response(message: impl Into<String>, status: Option<u16>, body: &str) -> Self {
        Self::new(classify(status, body), message)
    }

    /// The kind of a model error, if `e` is one.
    pub fn kind_of(e: &anyhow::Error) -> Option<ModelErrorKind> {
        e.downcast_ref::<ModelError>().map(|m| m.kind)
    }
}

impl std::fmt::Display for ModelError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for ModelError {}

/// Sort a failure into a `ModelErrorKind` from the HTTP status (None = it
/// came in the stream or without a status) and the response body. Local
/// servers phrase these differently, so the body is matched generously.
pub fn classify(status: Option<u16>, body: &str) -> ModelErrorKind {
    use ModelErrorKind::*;
    let body = body.to_lowercase();
    let has = |phrases: &[&str]| phrases.iter().any(|p| body.contains(p));
    // llama.cpp, Ollama, LM Studio: "the model is still loading" (often a 503).
    if has(&["loading model", "model is loading", "model loading", "still loading", "currently loading"]) {
        return Unreachable;
    }
    // llama.cpp answers 500 when a call's arguments are cut off or garbled.
    if has(&["failed to parse tool call"]) {
        return BadToolCall;
    }
    match status {
        Some(401 | 403) => return Auth,
        Some(429 | 500..=599) => return Unreachable,
        _ => {}
    }
    if matches!(status, None | Some(400 | 413 | 422))
        && has(&[
            "context length",
            "context window",
            "context size",
            "context_length",
            "maximum context",
            "exceeds the available context",
            "too many tokens",
            "prompt is too long",
            "prompt too long",
            "reduce the length",
            "n_ctx",
        ])
    {
        return ContextTooLong;
    }
    let missing = has(&["model not found", "does not exist", "no such model", "unknown model", "model_not_found"]);
    match status {
        Some(404) => UnknownModel,
        Some(400..=499) if missing => UnknownModel,
        None if missing => UnknownModel,
        Some(400..=499) => Other,
        _ => Unreachable,
    }
}

/// Where a model lives, for checking on it when calls fail.
#[derive(Clone, Debug)]
pub struct ModelServer {
    /// The model's name in config.
    pub name: String,
    /// The id the server knows it by.
    pub model: String,
    pub base_url: String,
    pub api_key: Option<String>,
    /// Name of the env var holding the key (empty = none needed).
    pub api_key_env: String,
}

/// A source of model answers; the OpenAI-compatible client and the test double both implement it.
pub trait Provider: Send + Sync {
    /// One model call. Streams text and thinking through `on_delta` as it arrives.
    fn chat(&self, msgs: &[Msg], tools: &[ToolSpec], on_delta: &mut dyn FnMut(Delta)) -> Result<ChatResponse>;

    /// Wait for the right to make a request: the server may take only so many
    /// at once (`max_concurrent`), or an asset pass may have the graphics
    /// card (`gpu.rs`). The caller holds the permit for the
    /// whole `chat`. `on_wait(note)` is called when waiting starts and about
    /// every 30 s after; `cancelled` is polled. None = cancelled while waiting.
    fn acquire(&self, _cancelled: &dyn Fn() -> bool, _on_wait: &mut dyn FnMut(&str)) -> Option<Permit> {
        Some(Permit::unlimited())
    }

    /// For logs and metrics.
    fn model_name(&self) -> String;

    /// Can this model read images? If not, agents get text reports only.
    fn vision(&self) -> bool {
        false
    }

    /// The context window in tokens, if known (config `context_tokens`).
    fn context_tokens(&self) -> Option<u32> {
        None
    }

    /// The server behind this model, if it is a remote one that can be probed.
    fn server(&self) -> Option<ModelServer> {
        None
    }
}

/// A fake model that replays canned responses. Used for deterministic tests
/// of the loop, and handy for trying UI flows without a GPU.
pub struct ScriptedProvider {
    replies: Mutex<VecDeque<Result<ChatResponse, ModelError>>>,
    /// Pretend to be a vision model.
    pub vision: bool,
    /// Pretend to have this context window.
    pub context_tokens: Option<u32>,
    /// Every message list it was called with, for tests to inspect.
    pub seen: Mutex<Vec<Vec<Msg>>>,
    /// The tool names offered on each call.
    pub tools_seen: Mutex<Vec<Vec<String>>>,
}

impl ScriptedProvider {
    /// A provider that replays `replies` in order, for tests.
    pub fn new(replies: Vec<ChatResponse>) -> Self {
        Self::with_steps(replies.into_iter().map(Ok).collect())
    }

    /// Like `new`, but a step may be a failed call (see `fail`).
    pub fn with_steps(steps: Vec<Result<ChatResponse, ModelError>>) -> Self {
        Self {
            replies: Mutex::new(steps.into()),
            vision: false,
            context_tokens: None,
            seen: Mutex::new(vec![]),
            tools_seen: Mutex::new(vec![]),
        }
    }

    /// A reply that calls one tool.
    pub fn call(name: &str, args: Value) -> ChatResponse {
        ChatResponse {
            text: String::new(),
            tool_calls: vec![ToolCall { id: format!("call_{name}"), name: name.into(), arguments: args.to_string() }],
            usage: Usage::default(),
        }
    }

    /// A step where the model call fails.
    pub fn fail(kind: ModelErrorKind, message: &str) -> Result<ChatResponse, ModelError> {
        Err(ModelError::new(kind, message))
    }

    /// A reply with plain text and no tool call.
    pub fn say(text: &str) -> ChatResponse {
        ChatResponse { text: text.into(), ..Default::default() }
    }
}

impl Provider for ScriptedProvider {
    fn chat(&self, msgs: &[Msg], tools: &[ToolSpec], on_delta: &mut dyn FnMut(Delta)) -> Result<ChatResponse> {
        self.seen.lock().unwrap().push(msgs.to_vec());
        self.tools_seen.lock().unwrap().push(tools.iter().map(|t| t.name.clone()).collect());
        let Some(r) = self.replies.lock().unwrap().pop_front() else {
            bail!("scripted provider ran out of replies");
        };
        let r = r?;
        if !r.text.is_empty() {
            on_delta(Delta::Text(&r.text));
        }
        Ok(r)
    }

    fn model_name(&self) -> String {
        "scripted".into()
    }

    fn vision(&self) -> bool {
        self.vision
    }

    fn context_tokens(&self) -> Option<u32> {
        self.context_tokens
    }
}

#[cfg(test)]
mod tests {
    use super::ModelErrorKind::*;
    use super::*;

    #[test]
    fn classifies_realistic_failures() {
        let cases = [
            (Some(503), r#"{"error":{"message":"Loading model","type":"unavailable_error","code":503}}"#, Unreachable),
            (Some(500), "internal server error", Unreachable),
            (
                Some(500),
                r#"{"error":{"code":500,"message":"Failed to parse tool call arguments as JSON: [json.exception.parse_error.101]"}}"#,
                BadToolCall,
            ),
            (Some(502), "<html>Bad Gateway</html>", Unreachable),
            (Some(429), r#"{"error":{"message":"Rate limit reached"}}"#, Unreachable),
            (Some(200), r#"{"error":"model is loading, try again"}"#, Unreachable),
            (None, r#"{"message":"Loading model","code":503}"#, Unreachable),
            (None, "something odd", Unreachable),
            (Some(401), r#"{"error":{"message":"Incorrect API key provided"}}"#, Auth),
            (Some(403), "forbidden", Auth),
            (Some(404), r#"{"error":{"message":"model 'qwen' not found, try pulling it first"}}"#, UnknownModel),
            (Some(400), r#"{"error":{"message":"The model `gpt-9` does not exist"}}"#, UnknownModel),
            (None, "model not found", UnknownModel),
            (
                Some(400),
                r#"{"error":{"code":400,"message":"the request exceeds the available context size, try increasing it","type":"exceed_context_size_error"}}"#,
                ContextTooLong,
            ),
            (
                Some(400),
                r#"{"error":{"message":"This model's maximum context length is 8192 tokens","code":"context_length_exceeded"}}"#,
                ContextTooLong,
            ),
            (Some(413), "Request Entity Too Large: prompt is too long", ContextTooLong),
            (Some(400), "too many tokens in the request", ContextTooLong),
            (None, "Input exceeds the context window of this model", ContextTooLong),
            (Some(400), r#"{"error":{"message":"Invalid value for 'temperature'"}}"#, Other),
            (Some(422), "unprocessable", Other),
        ];
        for (status, body, want) in cases {
            assert_eq!(classify(status, body), want, "{status:?} {body}");
        }
    }

    #[test]
    fn model_errors_survive_anyhow() {
        let e: anyhow::Error = ModelError::new(Auth, "refused").into();
        assert_eq!(ModelError::kind_of(&e), Some(Auth));
        assert_eq!(ModelError::kind_of(&anyhow::anyhow!("plain")), None);
    }
}
