//! Asks a server to make one asset: a request in, a file's bytes out.
//!
//! Images use the OpenAI images API (`POST /v1/images/generations`), which
//! most local image servers speak. Changing an image goes through its edits
//! route or Unsloth Studio's own API. Not every server or model can; for those
//! it is drawn again from its description.

use std::fmt;
use std::sync::OnceLock;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use base64::Engine;
use base64::engine::general_purpose::STANDARD as BASE64;
use serde_json::{Value, json};

use super::picture::{self, BACKDROP};
use crate::llm::ModelServer;
use crate::llm::residency::{call, host_of};

/// The first image also loads the model from disk.
const MAKE_TIMEOUT: Duration = Duration::from_secs(300);
const ASK_TIMEOUT: Duration = Duration::from_secs(60);

/// One image to make.
#[derive(Clone, Debug, PartialEq)]
pub struct Ask {
    pub prompt: String,
    /// In pixels. See [`render_size`] for sizes image models accept.
    pub width: u32,
    pub height: u32,
    pub seed: u32,
    /// Nothing behind the subject. How to ask for that depends on the model,
    /// so the prompt says nothing about the background.
    pub clear: bool,
}

/// How a model draws a picture without a background.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Clear {
    /// Qwen-Image-2.1: real transparency, when the prompt says so in the words
    /// it was trained on.
    Words,
    /// OpenAI's models: real transparency, as a setting.
    Setting,
    /// The others: on a flat colour that `picture` takes out.
    Backdrop,
}

impl Clear {
    fn of(model: &str) -> Self {
        let m = model.to_lowercase().replace('_', "-");
        if m.contains("qwen-image-2.1") {
            Clear::Words
        } else if m.contains("gpt-image") {
            Clear::Setting
        } else {
            Clear::Backdrop
        }
    }

    /// The whole prompt for a new picture.
    fn draw(self, prompt: &str) -> String {
        const ALONE: &str =
            "One single subject, whole and centred with empty space around it. No shadow, no ground, no text.";
        let prompt = prompt.trim();
        match self {
            Clear::Words => format!(
                "This is an RGBA image with transparency. {prompt} {ALONE} The image has alpha channel and the \
                 background is transparent."
            ),
            Clear::Setting => format!("{prompt} {ALONE} The background is transparent."),
            Clear::Backdrop => format!("{prompt} {BACKDROP}"),
        }
    }

    /// The same for changing one.
    fn change(self, prompt: &str) -> String {
        let prompt = prompt.trim();
        match self {
            Clear::Words => format!(
                "This is an RGBA image with transparency. {prompt} The image has alpha channel and the background \
                 stays transparent."
            ),
            Clear::Setting => format!("{prompt} Keep the background transparent."),
            Clear::Backdrop => format!("{prompt} Keep the flat plain magenta background."),
        }
    }
}

/// Why there is no image.
#[derive(Clone, Debug, PartialEq)]
pub enum MakeError {
    /// The server can't be reached or stopped answering: nothing else will work either.
    Down(String),
    /// The graphics card is full.
    OutOfMemory(String),
    /// The server said no to this one.
    Refused(String),
}

impl fmt::Display for MakeError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let (MakeError::Down(m) | MakeError::OutOfMemory(m) | MakeError::Refused(m)) = self;
        f.write_str(m)
    }
}

impl std::error::Error for MakeError {}

/// Something that makes assets.
pub trait AssetMaker: Send + Sync {
    /// Make one from its description.
    fn make(&self, ask: &Ask) -> Result<Vec<u8>, MakeError>;

    /// Change one thing about `source`; the prompt says what. None = this
    /// server or model can't edit.
    fn edit(&self, _source: &[u8], _ask: &Ask) -> Result<Option<Vec<u8>>, MakeError> {
        Ok(None)
    }

    /// Take the model out of memory. False = the server has no call for it.
    fn unload(&self) -> Result<bool, MakeError> {
        Ok(false)
    }
}

/// An image model behind the OpenAI images API.
pub struct ImageServer {
    server: ModelServer,
    host: String,
    /// Unsloth Studio: its own API also edits and unloads.
    unsloth: OnceLock<bool>,
    /// It was asked for real transparency and drew a background.
    opaque: AtomicBool,
}

impl ImageServer {
    pub fn new(server: ModelServer) -> Self {
        let host = host_of(&server.base_url);
        Self { server, host, unsloth: OnceLock::new(), opaque: AtomicBool::new(false) }
    }

    fn clear(&self) -> Clear {
        if self.opaque.load(Ordering::Relaxed) { Clear::Backdrop } else { Clear::of(&self.server.model) }
    }

    /// Is this Unsloth Studio, which edits images through a route of its own?
    /// Only a real answer is remembered. Studio took nine seconds for its list
    /// of models once, and with a shorter wait it passed for another server
    /// that can't edit.
    fn unsloth(&self) -> bool {
        if let Some(known) = self.unsloth.get() {
            return *known;
        }
        let key = self.server.api_key.as_deref();
        match call(&format!("{}/v1/models", self.host), key, None, Duration::from_secs(30)) {
            Ok((200, v)) => *self.unsloth.get_or_init(|| v["data"][0]["owned_by"] == "unsloth-studio"),
            _ => false,
        }
    }

    fn post(&self, path: &str, body: Value) -> Result<Value, MakeError> {
        let url = format!("{}{path}", self.host);
        match call(&url, self.server.api_key.as_deref(), Some(body), MAKE_TIMEOUT) {
            Err(e) => {
                // The error names the whole address, sometimes twice.
                let why = e.to_string().replace(&format!("{url}: "), "");
                Err(MakeError::Down(format!("The image server at {} didn't answer: {why}", self.host)))
            }
            Ok((200..=299, v)) => Ok(v),
            Ok((code, v)) => Err(classify(code, &v, &self.server)),
        }
    }

    /// `POST /v1/images/edits`, which takes a form with a file. Servers without
    /// it answer in many ways, so any refusal means "can't".
    fn standard_edit(&self, source: &[u8], ask: &Ask) -> Result<Option<Vec<u8>>, MakeError> {
        const LINE: &str = "dibber-form-7d1f0c52a94e";
        let mut form = vec![];
        let size = format!("{}x{}", ask.width, ask.height);
        let mut fields =
            vec![("model", self.server.model.as_str()), ("prompt", &ask.prompt), ("size", &size), ("n", "1")];
        if ask.clear && self.clear() == Clear::Setting {
            fields.extend([("background", "transparent"), ("output_format", "png")]);
        }
        for (name, value) in fields {
            let head = format!("--{LINE}\r\nContent-Disposition: form-data; name=\"{name}\"\r\n\r\n{value}\r\n");
            form.extend(head.into_bytes());
        }
        let head = format!(
            "--{LINE}\r\nContent-Disposition: form-data; name=\"image[]\"; filename=\"image.png\"\r\n\
             Content-Type: image/png\r\n\r\n"
        );
        form.extend(head.into_bytes());
        form.extend(source);
        form.extend(format!("\r\n--{LINE}--\r\n").into_bytes());
        let mut req = ureq::AgentBuilder::new()
            .timeout(MAKE_TIMEOUT)
            .build()
            .post(&format!("{}/v1/images/edits", self.host))
            .set("Content-Type", &format!("multipart/form-data; boundary={LINE}"));
        if let Some(k) = self.server.api_key.as_deref() {
            req = req.set("Authorization", &format!("Bearer {k}"));
        }
        match req.send_bytes(&form) {
            Ok(r) => {
                let v: Value = r.into_json().unwrap_or_default();
                Ok(self.picture(&v["data"][0]).ok())
            }
            Err(ureq::Error::Status(code, r)) => {
                let said = r.into_string().unwrap_or_default();
                let body = serde_json::from_str(&said).unwrap_or(Value::String(said));
                match classify(code, &body, &self.server) {
                    MakeError::Refused(_) => Ok(None),
                    e => Err(e),
                }
            }
            Err(e) => Err(MakeError::Down(format!("The image server at {} didn't answer: {e}", self.host))),
        }
    }

    /// The picture in an answer: inline, or behind a url.
    fn picture(&self, v: &Value) -> Result<Vec<u8>, MakeError> {
        if let Some(b64) = v["b64_json"].as_str() {
            let b64 = b64.rsplit(',').next().unwrap_or(b64); // some send a data url
            return BASE64
                .decode(b64)
                .map_err(|e| MakeError::Refused(format!("The image server sent an image that can't be read: {e}")));
        }
        let Some(url) = v["url"].as_str() else {
            return Err(MakeError::Refused("The image server answered without an image.".into()));
        };
        let ours = url.starts_with('/');
        let full = if ours { format!("{}{url}", self.host) } else { url.to_string() };
        let mut req = ureq::AgentBuilder::new().timeout(ASK_TIMEOUT).build().get(&full);
        // The key only goes to the server it belongs to.
        if let Some(k) = self.server.api_key.as_deref().filter(|_| ours) {
            req = req.set("Authorization", &format!("Bearer {k}"));
        }
        let mut bytes = vec![];
        req.call().map_err(|e| MakeError::Refused(format!("The finished image couldn't be fetched: {e}"))).and_then(
            |r| {
                std::io::Read::read_to_end(&mut std::io::Read::take(r.into_reader(), 64 << 20), &mut bytes)
                    .map_err(|e| MakeError::Refused(format!("The finished image couldn't be fetched: {e}")))
            },
        )?;
        Ok(bytes)
    }

    fn draw(&self, ask: &Ask) -> Result<Vec<u8>, MakeError> {
        let mut standard = json!({
            "model": self.server.model,
            "prompt": ask.prompt,
            "size": format!("{}x{}", ask.width, ask.height),
            "n": 1,
        });
        if ask.clear && self.clear() == Clear::Setting {
            standard["background"] = json!("transparent");
            standard["output_format"] = json!("png");
        }
        let mut full = standard.clone();
        full["response_format"] = json!("b64_json");
        full["seed"] = json!(ask.seed);
        let v = match self.post("/v1/images/generations", full) {
            // Stricter servers refuse the two fields they don't know.
            Err(MakeError::Refused(m)) if m.contains("seed") || m.contains("response_format") => {
                self.post("/v1/images/generations", standard)?
            }
            other => other?,
        };
        self.picture(&v["data"][0])
    }
}

impl AssetMaker for ImageServer {
    fn make(&self, ask: &Ask) -> Result<Vec<u8>, MakeError> {
        if !ask.clear {
            return self.draw(ask);
        }
        let way = self.clear();
        let made = self.draw(&Ask { prompt: way.draw(&ask.prompt), ..ask.clone() })?;
        if way == Clear::Backdrop || picture::is_clear(&made) {
            return Ok(made);
        }
        // The server or this build of the model doesn't do it after all.
        self.opaque.store(true, Ordering::Relaxed);
        self.draw(&Ask { prompt: Clear::Backdrop.draw(&ask.prompt), ..ask.clone() })
    }

    fn edit(&self, source: &[u8], ask: &Ask) -> Result<Option<Vec<u8>>, MakeError> {
        let (mut ask, mut source) = (ask.clone(), source.to_vec());
        if ask.clear {
            // A drawing on the backdrop, from another model or an older pass, keeps it.
            let clear = picture::is_clear(&source);
            let way = if clear { self.clear() } else { Clear::Backdrop };
            if clear && way == Clear::Backdrop {
                source = picture::on_backdrop(&source).unwrap_or(source);
            }
            ask.prompt = way.change(&ask.prompt);
            ask.clear = way != Clear::Backdrop;
        }
        let (ask, source) = (&ask, &source[..]);
        if !self.unsloth() {
            return self.standard_edit(source, ask);
        }
        // Which of the two a model takes depends on its family: FLUX.2 klein
        // refuses `edit` and follows the same instruction as `reference`.
        for workflow in ["edit", "reference"] {
            let body = json!({
                "prompt": ask.prompt,
                "init_image": BASE64.encode(source),
                "workflow": workflow,
                "width": ask.width,
                "height": ask.height,
                "seed": ask.seed,
            });
            let mut answer = self.post("/api/inference/images/generate", body.clone());
            // Only the OpenAI route loads the model by itself, so the smallest
            // image it makes comes first when a pass starts with an edit.
            if matches!(&answer, Err(MakeError::Refused(m)) if m.contains("model is loaded")) {
                self.make(&Ask {
                    prompt: "A plain grey square".into(),
                    width: 256,
                    height: 256,
                    seed: 1,
                    clear: false,
                })?;
                answer = self.post("/api/inference/images/generate", body);
            }
            match answer {
                Ok(v) => return self.picture(&v["images"][0]).map(Some),
                Err(MakeError::Refused(m)) if m.contains("not supported") => {}
                Err(e) => return Err(e),
            }
        }
        Ok(None)
    }

    fn unload(&self) -> Result<bool, MakeError> {
        if !self.unsloth() {
            return Ok(false);
        }
        self.post("/api/inference/images/unload", json!({})).map(|_| true)
    }
}

fn classify(code: u16, body: &Value, server: &ModelServer) -> MakeError {
    let said = [&body["error"]["message"], &body["detail"], &body["error"], &body["message"]]
        .iter()
        .find_map(|v| v.as_str())
        .map_or_else(|| body.to_string(), String::from);
    let said: String = said.chars().take(400).collect();
    let lower = said.to_lowercase();
    if lower.contains("out of memory") || lower.contains("not enough memory") || lower.contains("insufficient memory") {
        return MakeError::OutOfMemory(format!("The graphics card ran out of memory: {said}"));
    }
    match code {
        401 | 403 if server.api_key_env.is_empty() => {
            MakeError::Refused("The image server wants an API key. Name its environment variable in Settings.".into())
        }
        401 | 403 => MakeError::Refused(format!("The image server refused the API key in {}.", server.api_key_env)),
        502..=504 => MakeError::Down(format!("The image server isn't ready: HTTP {code} {said}")),
        _ => MakeError::Refused(format!("The image server said no: HTTP {code} {said}")),
    }
}

/// The size to ask an image model for when `width` x `height` is wanted.
/// Models draw best near 1024 pixels and want multiples of 16, so small art
/// is made large and scaled down afterwards.
pub fn render_size(width: u32, height: u32) -> (u32, u32) {
    let (w, h) = (width.max(1) as f64, height.max(1) as f64);
    let scale = w.max(h).clamp(1024.0, 2048.0) / w.max(h);
    let fit = |v: f64| (((v * scale / 16.0).round() * 16.0) as u32).clamp(256, 2048);
    (fit(w), fit(h))
}

/// The ids of a server's image models. Servers mark them differently, so one
/// that doesn't mark them is judged by the model's name.
pub fn list_image_models(base_url: &str, api_key: Option<&str>) -> anyhow::Result<Vec<String>> {
    let url = format!("{}/models", base_url.trim_end_matches('/'));
    let (code, v) = call(&url, api_key, None, Duration::from_secs(5))?;
    if code != 200 {
        anyhow::bail!("{url} answered HTTP {code}");
    }
    let mut ids: Vec<String> = v["data"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|m| makes_images(m))
        .filter_map(|m| m["id"].as_str().map(String::from))
        .collect();
    ids.sort();
    Ok(ids)
}

fn makes_images(m: &Value) -> bool {
    if let Some(task) = m["task"].as_str() {
        return task == "text-to-image";
    }
    if let Some(out) = m["architecture"]["output_modalities"].as_array() {
        return out.iter().any(|o| o == "image");
    }
    let id = m["id"].as_str().unwrap_or("").to_lowercase();
    ["flux", "stable-diffusion", "sdxl", "dall-e", "gpt-image", "qwen-image", "z-image"].iter().any(|n| id.contains(n))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::llm::fake_http::{FakeHttp, Reply};

    fn server(url: &str) -> ModelServer {
        ModelServer {
            name: "klein".into(),
            model: "klein".into(),
            base_url: format!("{url}/v1"),
            api_key: Some("k".into()),
            api_key_env: "IMG_KEY".into(),
        }
    }

    fn ask() -> Ask {
        Ask { prompt: "a red barrel".into(), width: 1024, height: 512, seed: 7, clear: false }
    }

    fn unsloth_models() -> Reply {
        Reply::json(json!({ "data": [{ "id": "klein", "owned_by": "unsloth-studio" }] }))
    }

    #[test]
    fn makes_an_image_and_falls_back_to_the_standard_fields() {
        let http = FakeHttp::start(|_, path, body| match path {
            "/v1/images/generations" if body.get("seed").is_some() => {
                Reply::status(400, r#"{"error": {"message": "Unknown parameter: 'seed'"}}"#)
            }
            "/v1/images/generations" => {
                assert_eq!((&body["size"], &body["model"]), (&json!("1024x512"), &json!("klein")));
                Reply::json(json!({ "data": [{ "b64_json": BASE64.encode("png") }] }))
            }
            _ => Reply::status(404, ""),
        });
        let s = ImageServer::new(server(&http.url));
        assert_eq!(s.make(&ask()).unwrap(), b"png");
        assert_eq!(s.edit(b"x", &ask()).unwrap(), None, "a server without the edits route");
        assert!(!s.unload().unwrap());
    }

    /// One that is clear at the left, and one that isn't.
    fn drawings() -> [Vec<u8>; 2] {
        [0, 255].map(|left| {
            let img = image::RgbaImage::from_fn(8, 8, |x, _| image::Rgba([9, 200, 9, if x < 4 { left } else { 255 }]));
            let mut out = std::io::Cursor::new(vec![]);
            img.write_to(&mut out, image::ImageFormat::Png).unwrap();
            out.into_inner()
        })
    }

    fn named(url: &str, model: &str) -> ImageServer {
        ImageServer::new(ModelServer { model: model.into(), ..server(url) })
    }

    #[test]
    fn real_transparency_is_asked_for_the_way_the_model_knows() {
        let [clear, _] = drawings();
        let http = FakeHttp::start(move |_, _, body| {
            let prompt = body["prompt"].as_str().unwrap();
            let words = prompt.starts_with("This is an RGBA image with transparency. a red barrel");
            let setting = body["background"] == "transparent";
            let pink = prompt.contains("magenta");
            let wants = match body["model"].as_str().unwrap() {
                "unsloth/Qwen-Image-2.1-FP8" => (true, false, false),
                "gpt-image-2.6-flare" => (false, true, false),
                _ => (false, false, true),
            };
            assert_eq!((words, setting, pink), wants);
            Reply::json(json!({ "data": [{ "b64_json": BASE64.encode(&clear) }] }))
        });
        for model in ["unsloth/Qwen-Image-2.1-FP8", "gpt-image-2.6-flare", "klein"] {
            named(&http.url, model).make(&Ask { clear: true, ..ask() }).unwrap();
        }
    }

    #[test]
    fn a_model_that_draws_a_background_anyway_gets_the_backdrop() {
        let [_, solid] = drawings();
        let asked = std::sync::Arc::new(std::sync::Mutex::new(vec![]));
        let (log, b64) = (asked.clone(), BASE64.encode(&solid));
        let http = FakeHttp::start(move |_, _, body| {
            log.lock().unwrap().push(body["prompt"].as_str().unwrap().contains("magenta"));
            Reply::json(json!({ "data": [{ "b64_json": b64 }] }))
        });
        let s = named(&http.url, "qwen-image-2.1");
        (0..2).for_each(|_| assert_eq!(s.make(&Ask { clear: true, ..ask() }).unwrap(), solid));
        assert_eq!(*asked.lock().unwrap(), [false, true, true], "found out once");
    }

    #[test]
    fn a_clear_picture_goes_on_the_backdrop_for_a_model_without_transparency() {
        let [clear, _] = drawings();
        let http = FakeHttp::start(|_, path, body| match path {
            "/v1/models" => unsloth_models(),
            "/api/inference/images/generate" => {
                let sent = BASE64.decode(body["init_image"].as_str().unwrap()).unwrap();
                let words = body["prompt"].as_str().unwrap().contains("transparent");
                let said = format!("{} {words}", picture::is_clear(&sent));
                Reply::json(json!({ "images": [{ "b64_json": BASE64.encode(said) }] }))
            }
            _ => Reply::status(404, ""),
        });
        let edit = |model: &str| named(&http.url, model).edit(&clear, &Ask { clear: true, ..ask() }).unwrap().unwrap();
        assert_eq!((edit("klein"), edit("Qwen-Image-2.1-FP8")), (b"false false".to_vec(), b"true true".to_vec()));
    }

    #[test]
    fn edits_through_the_standard_route_where_there_is_one() {
        let http = FakeHttp::start(|_, path, _| match path {
            "/v1/images/edits" => Reply::json(json!({ "data": [{ "b64_json": BASE64.encode("after") }] })),
            _ => Reply::status(404, ""),
        });
        assert_eq!(ImageServer::new(server(&http.url)).edit(b"before", &ask()).unwrap().unwrap(), b"after");
    }

    #[test]
    fn edits_with_whichever_workflow_the_model_takes() {
        let http = FakeHttp::start(|_, path, body| match path {
            "/v1/models" => unsloth_models(),
            "/api/inference/images/generate" if body["workflow"] == "edit" => Reply::status(
                400,
                r#"{"detail": "Instruction editing is not supported for the 'klein' model family."}"#,
            ),
            "/api/inference/images/generate" => {
                assert_eq!(body["init_image"], json!(BASE64.encode("before")));
                Reply::json(json!({ "images": [{ "url": "/img/1" }] }))
            }
            "/img/1" => Reply::status(200, "after"),
            "/api/inference/images/unload" => Reply::json(json!({ "loaded": false })),
            _ => Reply::status(404, ""),
        });
        let s = ImageServer::new(server(&http.url));
        assert_eq!(s.edit(b"before", &ask()).unwrap().unwrap(), b"after");
        assert!(s.unload().unwrap());
    }

    #[test]
    fn no_answer_about_the_server_is_not_remembered() {
        let busy = std::sync::atomic::AtomicBool::new(true);
        let http = FakeHttp::start(move |_, path, _| match path {
            "/v1/models" if busy.swap(false, std::sync::atomic::Ordering::SeqCst) => Reply::status(503, ""),
            "/v1/models" => unsloth_models(),
            _ => Reply::status(404, ""),
        });
        let s = ImageServer::new(server(&http.url));
        assert_eq!((s.unsloth(), s.unsloth(), s.unsloth()), (false, true, true));
    }

    #[test]
    fn an_edit_loads_the_model_first_when_it_must() {
        let loaded = std::sync::atomic::AtomicBool::new(false);
        let http = FakeHttp::start(move |_, path, _| match path {
            "/v1/models" => unsloth_models(),
            "/v1/images/generations" => {
                loaded.store(true, std::sync::atomic::Ordering::SeqCst);
                Reply::json(json!({ "data": [{ "b64_json": BASE64.encode("warm-up") }] }))
            }
            "/api/inference/images/generate" if !loaded.load(std::sync::atomic::Ordering::SeqCst) => {
                Reply::status(409, r#"{"detail": "No diffusion model is loaded."}"#)
            }
            "/api/inference/images/generate" => {
                Reply::json(json!({ "images": [{ "b64_json": BASE64.encode("after") }] }))
            }
            _ => Reply::status(404, ""),
        });
        assert_eq!(ImageServer::new(server(&http.url)).edit(b"before", &ask()).unwrap().unwrap(), b"after");
    }

    #[test]
    fn failures_say_what_to_do_next() {
        let fail = |code: u16, body: &'static str| {
            let http = FakeHttp::start(move |_, _, _| Reply::status(code, body));
            ImageServer::new(server(&http.url)).make(&ask()).unwrap_err()
        };
        assert!(matches!(fail(500, r#"{"detail": "CUDA out of memory"}"#), MakeError::OutOfMemory(_)));
        assert!(matches!(fail(503, "loading"), MakeError::Down(_)));
        assert!(matches!(fail(400, r#"{"detail": "bad size"}"#), MakeError::Refused(m) if m.contains("bad size")));
        assert!(matches!(fail(401, "{}"), MakeError::Refused(m) if m.contains("IMG_KEY")));
        let gone = {
            let http = FakeHttp::start(|_, _, _| Reply::status(404, ""));
            server(&http.url)
        };
        assert!(matches!(ImageServer::new(gone).make(&ask()), Err(MakeError::Down(_))));
    }

    #[test]
    fn small_art_is_drawn_large() {
        assert_eq!(render_size(64, 64), (1024, 1024));
        assert_eq!(render_size(1280, 720), (1280, 720));
        assert_eq!(render_size(4000, 2000), (2048, 1024));
        assert_eq!(render_size(1000, 50), (1024, 256), "thinner than models draw");
    }

    #[test]
    fn finds_the_image_models() {
        let http = FakeHttp::start(|_, _, _| {
            Reply::json(json!({ "data": [
                { "id": "qwen-chat", "task": "text-generation" },
                { "id": "klein", "task": "text-to-image" },
                { "id": "banana", "architecture": { "output_modalities": ["image", "text"] } },
                { "id": "FLUX.1-dev" },
                { "id": "llama" },
            ] }))
        });
        assert_eq!(list_image_models(&format!("{}/v1", http.url), None).unwrap(), ["FLUX.1-dev", "banana", "klein"]);
    }
}
