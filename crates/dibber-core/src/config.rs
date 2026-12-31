//! Configuration.
//!
//! - Global: `~/.dibber/config.toml` holds providers, models, tiers, the default
//!   model per role (`[roles]`), and the project list.
//! - Project: `<repo>/.dibber/project.toml` holds the process knobs for one repo.
//!
//! Model routing for a role: the ticket's own tier (escalation), else the
//! project's `[roles]` tier, else the global `[roles]` model, else tier `local`.
//!
//! Every field has a default, so an empty file is a valid config.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};

use crate::autonomy::Autonomy;
use crate::llm::discover::FoundModel;
use crate::llm::residency::on_this_machine;
use crate::llm::{ModelError, ModelErrorKind, ModelServer};
use crate::tdd::TddConfig;

/// What the human sees while no model is set up.
pub const NOT_CONFIGURED: &str = "Pick a model to get started.";

use crate::workflow::{Role, Rules};
/// A value for `ProjectConfig::set_in_table` (so the app needs no toml crate).
pub use toml_edit::Value as TomlValue;

/// Name of the folder in each repo that holds Dibber's own state.
pub const DIBBER_DIR: &str = ".dibber";

/// `~/.dibber`, or `$DIBBER_HOME` if set (handy for trying things in a sandbox).
pub fn dibber_home() -> PathBuf {
    if let Some(dir) = std::env::var_os("DIBBER_HOME") {
        return PathBuf::from(dir);
    }
    dirs::home_dir().unwrap_or_else(|| PathBuf::from(".")).join(DIBBER_DIR)
}

// ---------------------------------------------------------------------------
// Global
// ---------------------------------------------------------------------------

/// The user-wide settings in `~/.dibber/config.toml`: providers, models and projects.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
#[serde(default)]
pub struct GlobalConfig {
    pub providers: BTreeMap<String, ProviderConfig>,
    pub models: BTreeMap<String, ModelConfig>,
    /// Tier name -> model name. Roles and tickets ask for tiers, never models.
    pub tiers: BTreeMap<String, String>,
    /// Role name -> what the role runs: a model name, or a model plus the
    /// sampling it uses. Edited from Settings.
    pub roles: BTreeMap<String, RoleChoice>,
    pub projects: Vec<ProjectRef>,
    pub notify: NotifyConfig,
    pub updates: UpdateConfig,
    /// Light, dark, or follow the OS (`[appearance]`).
    pub appearance: AppearanceConfig,
    /// The model that makes images (`[assets]`).
    pub assets: AssetsConfig,
}

/// Who makes the images a project needs (`[assets]` in `~/.dibber/config.toml`).
/// Without an image model nothing changes: agents work without generated art.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Default)]
#[serde(default)]
pub struct AssetsConfig {
    /// The provider that serves the image model (a name in `[providers]`).
    #[serde(skip_serializing_if = "String::is_empty")]
    pub image_provider: String,
    /// The image model, as that server names it. Empty = none.
    #[serde(skip_serializing_if = "String::is_empty")]
    pub image_model: String,
    /// Take turns: unload the chat model, make every image that is ready, then
    /// bring the chat model back. Unset = when both run on this machine.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub batch: Option<bool>,
}

/// How the window looks (`[appearance]` in `~/.dibber/config.toml`).
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Default)]
#[serde(default)]
pub struct AppearanceConfig {
    pub theme: ThemeChoice,
}

/// Which theme the app uses: the OS's choice by default.
#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq, Default)]
#[serde(rename_all = "lowercase")]
pub enum ThemeChoice {
    #[default]
    System,
    Light,
    Dark,
}

impl ThemeChoice {
    pub const ALL: [ThemeChoice; 3] = [ThemeChoice::System, ThemeChoice::Light, ThemeChoice::Dark];

    pub fn label(self) -> &'static str {
        match self {
            ThemeChoice::System => "Match system",
            ThemeChoice::Light => "Light",
            ThemeChoice::Dark => "Dark",
        }
    }
}

/// New-version checks (`[updates]` in `~/.dibber/config.toml`). Dibber never
/// installs on its own: it tells you, and you click Update (see `update.rs`).
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
#[serde(default)]
pub struct UpdateConfig {
    /// Look for a new version at startup and once a day.
    pub check: bool,
    /// Offer pre-releases (betas, release candidates) too.
    pub prereleases: bool,
    /// Env var holding a GitHub token, sent only to the GitHub API. Unset is
    /// fine for a public repo; a private one needs it.
    pub token_env: String,
}

impl Default for UpdateConfig {
    fn default() -> Self {
        Self { check: true, prereleases: false, token_env: "GITHUB_TOKEN".into() }
    }
}

impl UpdateConfig {
    /// The token, if its env var is set.
    pub fn token(&self) -> Option<String> {
        let name = self.token_env.trim();
        if name.is_empty() { None } else { read_env(name) }
    }
}

/// OS notifications (`[notify]` in `~/.dibber/config.toml`).
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Default)]
#[serde(default)]
pub struct NotifyConfig {
    /// Local time range with no notifications, e.g. "22:00-08:00" (may wrap
    /// midnight). Empty = never quiet. Urgent news still comes through: a
    /// decision that holds up other work while that project's agents idle.
    pub quiet_hours: String,
    /// Office hours: local times when routine news goes out as one batch,
    /// e.g. ["09:30", "16:00"]. Between them it waits, so you check in on
    /// purpose instead of being pulled back all day. Urgent news still comes
    /// through. Empty = send news as it comes.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub office_hours: Vec<String>,
}

impl NotifyConfig {
    /// Did an office-hours time pass in `(since, now]`? Unreadable times are skipped.
    pub fn office_due(&self, since: chrono::NaiveDateTime, now: chrono::NaiveDateTime) -> bool {
        // A gap of more than a day (the laptop slept) still only needs one batch.
        let days = (now.date() - since.date()).num_days().clamp(0, 1);
        self.office_hours.iter().filter_map(|s| chrono::NaiveTime::parse_from_str(s.trim(), "%H:%M").ok()).any(|t| {
            (0..=days).any(|d| {
                let at = (now.date() - chrono::Duration::days(days - d)).and_time(t);
                at > since && at <= now
            })
        })
    }

    /// Does routine news wait for office hours?
    pub fn has_office_hours(&self) -> bool {
        self.office_hours.iter().any(|s| chrono::NaiveTime::parse_from_str(s.trim(), "%H:%M").is_ok())
    }

    /// Is `at` inside the quiet hours? An unreadable range is never quiet.
    pub fn is_quiet(&self, at: chrono::NaiveTime) -> bool {
        let Some((from, to)) = self.quiet_hours.split_once('-') else { return false };
        let parse = |s: &str| chrono::NaiveTime::parse_from_str(s.trim(), "%H:%M").ok();
        let (Some(from), Some(to)) = (parse(from), parse(to)) else { return false };
        if from <= to { at >= from && at < to } else { at >= from || at < to }
    }
}

/// How to reach a model server (URL and the env var holding its key).
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct ProviderConfig {
    /// OpenAI-compatible base URL, e.g. `http://localhost:11434/v1`.
    pub base_url: String,
    /// Name of the env var holding the API key. Empty = no auth (local).
    #[serde(default)]
    pub api_key_env: String,
    /// Most requests in flight to this server at once. Unset = unlimited. Set
    /// it to 1 for a local server with one slot (llama.cpp, LM Studio) so
    /// parallel agents queue instead of timing out.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_concurrent: Option<u32>,
}

/// A named model: which provider serves it and its limits.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct ModelConfig {
    pub provider: String,
    pub model: String,
    /// Can the model read images (screenshots)? Unset = ask the server once
    /// (see `llm::openai::detect_vision`); set it to skip or override that.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub vision: Option<bool>,
    /// The model's context window in tokens. Unset = ask the server (see
    /// `llm::openai::detect_context`), else assume 128k. Small windows make
    /// the loop elide old tool output sooner (`agent.rs`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub context_tokens: Option<u32>,
    /// A cap on the reply length in tokens. Unset = the server's default.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_tokens: Option<u32>,
    /// Sent in the request body as written, for a server's own knobs the
    /// OpenAI format doesn't name, such as a reasoning effort or a
    /// keep-alive. Plain values only. The fields the request needs are
    /// never overwritten (`llm::openai`).
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub extra_body: BTreeMap<String, toml::Value>,
    /// What the model costs, per million tokens. Parsed and kept, but nothing
    /// reads it until budgets exist.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub price: Option<Price>,
}

/// What a role runs: just a model, or a model plus the sampling it uses.
/// The string form (`coder = "qwen4"`) and the table form both parse.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum RoleChoice {
    Model(String),
    Full {
        #[serde(default)]
        model: Option<String>,
        #[serde(default)]
        temperature: Option<f32>,
        #[serde(default)]
        top_p: Option<f32>,
        #[serde(default)]
        seed: Option<i64>,
    },
}

impl RoleChoice {
    /// The model the role names, if it names one.
    pub fn model_name(&self) -> Option<&str> {
        match self {
            RoleChoice::Model(m) => Some(m),
            RoleChoice::Full { model, .. } => model.as_deref(),
        }
    }
}

/// Prices per million tokens, in whatever currency the user thinks in.
#[derive(Serialize, Deserialize, Clone, Debug, Default, PartialEq)]
pub struct Price {
    #[serde(default)]
    pub input: f64,
    #[serde(default)]
    pub output: f64,
    /// Input tokens served from the prompt cache. Unset = same as `input`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cached: Option<f64>,
}

/// A project Dibber knows about: its name and where it lives.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct ProjectRef {
    pub name: String,
    pub path: PathBuf,
}

/// No providers, models or tiers: the first-run card finds a local server and
/// lets the human pick a model (`llm::discover`, `GlobalConfig::choose_model`).
/// Nothing is guessed, so no model name goes stale in this file.
impl Default for GlobalConfig {
    fn default() -> Self {
        Self {
            providers: BTreeMap::new(),
            models: BTreeMap::new(),
            tiers: BTreeMap::new(),
            roles: BTreeMap::new(),
            projects: vec![],
            notify: NotifyConfig::default(),
            updates: UpdateConfig::default(),
            appearance: AppearanceConfig::default(),
            assets: AssetsConfig::default(),
        }
    }
}

/// A fully resolved model: everything an LLM client needs.
#[derive(Clone, Debug, PartialEq)]
pub struct ResolvedModel {
    pub name: String,
    pub base_url: String,
    pub api_key: Option<String>,
    /// Name of the env var the key came from (empty = none needed).
    pub api_key_env: String,
    pub model: String,
    pub temperature: Option<f32>,
    pub vision: Option<bool>,
    pub context_tokens: Option<u32>,
    pub top_p: Option<f32>,
    pub seed: Option<i64>,
    pub max_tokens: Option<u32>,
    /// The model's `extra_body`, as JSON values ready to send.
    pub extra_body: BTreeMap<String, serde_json::Value>,
    /// The provider's `max_concurrent`.
    pub max_concurrent: Option<u32>,
    /// It takes turns with the image model on one graphics card (`llm::gpu`).
    pub shares_gpu: bool,
}

/// One config value as the JSON the request body carries. Dates go as
/// strings; everything else maps one to one.
fn json_of(v: &toml::Value) -> serde_json::Value {
    match v {
        toml::Value::String(s) => serde_json::Value::String(s.clone()),
        toml::Value::Integer(i) => serde_json::Value::from(*i),
        toml::Value::Float(f) => serde_json::Value::from(*f),
        toml::Value::Boolean(b) => serde_json::Value::from(*b),
        toml::Value::Datetime(d) => serde_json::Value::String(d.to_string()),
        toml::Value::Array(items) => serde_json::Value::Array(items.iter().map(json_of).collect()),
        toml::Value::Table(t) => serde_json::Value::Object(t.iter().map(|(k, v)| (k.clone(), json_of(v))).collect()),
    }
}

impl GlobalConfig {
    /// Where the user-wide config file lives.
    pub fn path() -> PathBuf {
        dibber_home().join("config.toml")
    }

    /// Load `~/.dibber/config.toml`, writing the defaults on first run.
    pub fn load_or_init() -> Result<Self> {
        let path = Self::path();
        if !path.exists() {
            let cfg = Self::default();
            cfg.save()?;
            return Ok(cfg);
        }
        Self::load_from(&path)
    }

    /// Load the config from a given path.
    pub fn load_from(path: &Path) -> Result<Self> {
        let text = std::fs::read_to_string(path).with_context(|| format!("reading {}", path.display()))?;
        toml::from_str(&text).with_context(|| format!("parsing {}", path.display()))
    }

    /// Write the config back to disk.
    pub fn save(&self) -> Result<()> {
        let path = Self::path();
        std::fs::create_dir_all(path.parent().unwrap())?;
        std::fs::write(&path, toml::to_string_pretty(self)?)?;
        Ok(())
    }

    /// Forget a project (its files stay). True if it was registered.
    pub fn remove_project(&mut self, path: &Path) -> bool {
        let before = self.projects.len();
        self.projects.retain(|p| p.path != path);
        self.projects.len() != before
    }

    /// The env var names that hold provider API keys: removed from the
    /// environment of agents' commands (see `envscrub.rs`).
    pub fn secret_env_names(&self) -> std::collections::BTreeSet<String> {
        self.providers.values().map(|p| p.api_key_env.trim().to_string()).filter(|n| !n.is_empty()).collect()
    }

    /// tier name -> model -> provider, with the API key read from the env.
    /// A project's `[tiers]` entries win over the global ones.
    pub fn resolve_tier(&self, tier: &str, project: Option<&ProjectConfig>) -> Result<ResolvedModel> {
        if self.models.is_empty() {
            return Err(ModelError::new(ModelErrorKind::NotConfigured, NOT_CONFIGURED).into());
        }
        let model_name = project
            .and_then(|p| p.tiers.get(tier))
            .or_else(|| self.tiers.get(tier))
            .with_context(|| format!("no tier '{tier}' in [tiers]"))?;
        self.resolve_model(model_name).with_context(|| format!("tier '{tier}' points at model '{model_name}'"))
    }

    /// First-run setup: a model on a local server, used for tiers `local` and
    /// `strong`. The provider is named after the server kind. Keeps anything
    /// else already in the config; no secrets are involved (local servers).
    pub fn choose_model(&mut self, kind: &str, base_url: &str, model: &FoundModel) {
        let provider = self.providers.entry(kind.to_string()).or_insert_with(|| ProviderConfig {
            base_url: String::new(),
            api_key_env: String::new(),
            max_concurrent: None,
        });
        provider.base_url = base_url.to_string();
        let name = format!("{kind}-{}", model.id);
        self.models.insert(
            name.clone(),
            ModelConfig {
                provider: kind.to_string(),
                model: model.id.clone(),
                vision: model.vision,
                context_tokens: model.context_tokens,
                max_tokens: None,
                extra_body: BTreeMap::new(),
                price: None,
            },
        );
        for tier in ["local", "strong"] {
            self.tiers.insert(tier.into(), name.clone());
        }
    }

    /// The model a role runs on. Order: the ticket's own tier (set by
    /// escalation), the project's `[roles]` tier, the global `[roles]` model,
    /// and finally tier `local`.
    pub fn resolve_for_role(
        &self,
        role: Role,
        ticket_tier: Option<&str>,
        project: Option<&ProjectConfig>,
    ) -> Result<ResolvedModel> {
        let choice = self.roles.get(role.as_str());
        let named = choice.and_then(|c| c.model_name().map(str::to_string));
        let mut m = if let Some(tier) = ticket_tier {
            self.resolve_tier(tier, project)?
        } else if let Some(tier) = project.and_then(|p| p.role_tier(role)) {
            self.resolve_tier(tier, project)?
        } else if let Some(name) = named {
            self.resolve_model(&name).with_context(|| format!("[roles] {} points at model '{name}'", role.as_str()))?
        } else {
            self.resolve_tier("local", project)?
        };
        // The role's sampling wins over whatever the model carries, so a
        // ticket that escalates to another model keeps the role's voice.
        if let Some(RoleChoice::Full { temperature, top_p, seed, .. }) = choice {
            if let Some(t) = temperature {
                m.temperature = Some(*t);
            }
            if let Some(p) = top_p {
                m.top_p = Some(*p);
            }
            if let Some(s) = seed {
                m.seed = Some(*s);
            }
        }
        Ok(m)
    }

    /// model name -> provider, with the API key read from the env.
    pub fn resolve_model(&self, model_name: &str) -> Result<ResolvedModel> {
        let m = self.models.get(model_name).with_context(|| format!("unknown model '{model_name}'"))?;
        let p = self
            .providers
            .get(&m.provider)
            .with_context(|| format!("model '{model_name}' uses unknown provider '{}'", m.provider))?;
        let api_key = self.provider_key(&m.provider)?;
        Ok(ResolvedModel {
            name: model_name.to_string(),
            base_url: p.base_url.trim_end_matches('/').to_string(),
            api_key,
            api_key_env: p.api_key_env.clone(),
            model: m.model.clone(),
            // Sampling starts empty: a role's overrides fill it in.
            temperature: None,
            vision: m.vision,
            context_tokens: m.context_tokens,
            top_p: None,
            seed: None,
            max_tokens: m.max_tokens,
            extra_body: m.extra_body.iter().map(|(k, v)| (k.clone(), json_of(v))).collect(),
            max_concurrent: p.max_concurrent,
            shares_gpu: self.batches_assets() && on_this_machine(&p.base_url),
        })
    }

    /// The server and model that make images, or None when none is picked.
    pub fn image_server(&self) -> Result<Option<ModelServer>> {
        let a = &self.assets;
        if a.image_model.trim().is_empty() {
            return Ok(None);
        }
        let p = self
            .providers
            .get(&a.image_provider)
            .with_context(|| format!("[assets] uses unknown provider '{}'", a.image_provider))?;
        Ok(Some(ModelServer {
            name: a.image_model.clone(),
            model: a.image_model.clone(),
            base_url: p.base_url.trim_end_matches('/').to_string(),
            api_key: self.provider_key(&a.image_provider)?,
            api_key_env: p.api_key_env.clone(),
        }))
    }

    /// Do images and chat take turns? What the config says, else yes when
    /// the image model and any chat model run on this machine.
    pub fn batches_assets(&self) -> bool {
        let a = &self.assets;
        let Some(p) = self.providers.get(&a.image_provider).filter(|_| !a.image_model.trim().is_empty()) else {
            return false;
        };
        a.batch.unwrap_or_else(|| on_this_machine(&p.base_url) && !self.local_chats().is_empty())
    }

    /// The chat models on this machine that a tier or role uses: what an asset
    /// pass unloads first.
    pub fn local_chat_models(&self) -> Vec<ModelServer> {
        let server = |(name, m): (&str, &ModelConfig)| {
            let p = self.providers.get(&m.provider)?;
            Some(ModelServer {
                name: name.to_string(),
                model: m.model.clone(),
                base_url: p.base_url.trim_end_matches('/').to_string(),
                api_key: self.provider_key(&m.provider).ok().flatten(),
                api_key_env: p.api_key_env.clone(),
            })
        };
        self.local_chats().into_iter().filter_map(server).collect()
    }

    /// Their names and config, one per model on a server.
    fn local_chats(&self) -> Vec<(&str, &ModelConfig)> {
        let used = self.tiers.values().map(String::as_str).chain(self.roles.values().filter_map(|c| c.model_name()));
        let used: std::collections::BTreeSet<&str> = used.collect();
        let mut found: Vec<(&str, &ModelConfig)> = vec![];
        for name in used {
            let Some(m) = self.models.get(name) else { continue };
            let Some(p) = self.providers.get(&m.provider) else { continue };
            let listed = found.iter().any(|(_, f)| f.provider == m.provider && f.model == m.model);
            if !listed && on_this_machine(&p.base_url) {
                found.push((name, m));
            }
        }
        found
    }

    /// A provider's API key: `Ok(None)` when it needs none, an error when its
    /// env var isn't set.
    pub fn provider_key(&self, provider: &str) -> Result<Option<String>> {
        let p = self.providers.get(provider).with_context(|| format!("unknown provider '{provider}'"))?;
        if p.api_key_env.is_empty() {
            return Ok(None);
        }
        read_env(&p.api_key_env).map(Some).with_context(|| {
            format!("provider '{provider}' needs env var {} (set it, then Resume or Retry)", p.api_key_env)
        })
    }

    /// Problems that would make a run fail: dangling model/provider names.
    pub fn validate(&self) -> Vec<String> {
        let mut out = vec![];
        for (name, m) in &self.models {
            if !self.providers.contains_key(&m.provider) {
                out.push(format!("model '{name}' uses unknown provider '{}'", m.provider));
            }
        }
        for (tier, m) in &self.tiers {
            if !self.models.contains_key(m) {
                out.push(format!("tier '{tier}' points at unknown model '{m}'"));
            }
        }
        for (role, c) in &self.roles {
            if let Some(m) = c.model_name()
                && !self.models.contains_key(m)
            {
                out.push(format!("role '{role}' points at unknown model '{m}'"));
            }
        }
        let a = &self.assets;
        if !a.image_model.is_empty() && !self.providers.contains_key(&a.image_provider) {
            out.push(format!("the image model uses unknown provider '{}'", a.image_provider));
        }
        out
    }
}

/// Read an env var. On Windows, fall back to the user's saved environment
/// (HKCU\Environment): apps started from an old terminal or editor don't see
/// variables set after that terminal was opened.
pub fn read_env(name: &str) -> Option<String> {
    if let Ok(v) = std::env::var(name)
        && !v.is_empty()
    {
        return Some(v);
    }
    if cfg!(windows) {
        let out = crate::proc::command("reg").args(["query", r"HKCU\Environment", "/v", name]).output().ok()?;
        let text = String::from_utf8_lossy(&out.stdout);
        // Line looks like: "    NAME    REG_SZ    value"
        for line in text.lines() {
            let mut parts = line.split_whitespace();
            if parts.next() == Some(name) && parts.next().is_some_and(|t| t.starts_with("REG_")) {
                let value = parts.collect::<Vec<_>>().join(" ");
                if !value.is_empty() {
                    return Some(value);
                }
            }
        }
    }
    None
}

// ---------------------------------------------------------------------------
// Project
// ---------------------------------------------------------------------------

/// Where finished work goes: local merges or GitHub pull requests.
#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq, Default)]
#[serde(rename_all = "snake_case")]
pub enum MergeMode {
    /// GitHub PRs once a remote and `gh` are ready, local merges until then
    /// (see `setup.rs`).
    #[default]
    Auto,
    /// Always merge into the local base branch.
    Local,
    /// Only via GitHub PRs: code work waits until GitHub is set up.
    GithubPr,
}

/// How the coder edits files (`edit_mode` in project.toml).
#[derive(Serialize, Deserialize, Clone, Copy, Debug, Default, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum EditMode {
    /// `edit_file` replaces an exact snippet (`old_text` -> `new_text`).
    #[default]
    Replace,
    /// `read_file` tags lines `12:a3f`; `edit_file` edits by those anchors.
    Hashline,
}

impl EditMode {
    pub fn as_str(self) -> &'static str {
        match self {
            EditMode::Replace => "replace",
            EditMode::Hashline => "hashline",
        }
    }
}

/// How a long run makes room (`compaction` in project.toml).
#[derive(Serialize, Deserialize, Clone, Copy, Debug, Default, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum Compaction {
    /// Sum up the older turns (goal, progress, decisions, next steps, files),
    /// keep the recent ones; cut old output if the summary fails.
    #[default]
    Summary,
    /// Only cut old tool output.
    Elide,
}

/// One `[[lsp]]` entry: a language server and the files it covers.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
#[serde(default)]
pub struct LspServer {
    /// How to start it, speaking LSP on stdin/stdout, e.g.
    /// `["typescript-language-server", "--stdio"]`.
    pub command: Vec<String>,
    /// Globs of the files it covers, e.g. `["*.ts", "*.tsx"]`.
    pub files: Vec<String>,
    /// The LSP `languageId` for those files. Empty = the file's extension.
    pub language: String,
    /// How long an edit waits for the server's report, in milliseconds.
    pub wait_ms: u64,
}

impl Default for LspServer {
    fn default() -> Self {
        Self { command: vec![], files: vec![], language: String::new(), wait_ms: 5000 }
    }
}

/// A project's settings from `.dibber/project.toml`.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
#[serde(default)]
pub struct ProjectConfig {
    pub base_branch: String,
    pub merge: MergeMode,
    /// Settings for `merge = "github_pr"`.
    pub github: Github,
    pub max_parallel: usize,
    pub max_review_rounds: u32,
    /// Times a branch that no longer merges goes back to the coder before
    /// you're asked (each time after Dibber tried merging the base itself).
    pub max_merge_attempts: u32,
    /// Default turn budget for an agent run.
    pub max_agent_turns: u32,
    /// How the coder edits files: `replace` (exact old text -> new text) or
    /// `hashline` (line anchors from `read_file`, see `tools/hashline.rs`).
    pub edit_mode: EditMode,
    /// How a long run makes room in the model's context window: `summary`
    /// (the model sums up the run so far, see `agent::compact`) or `elide`
    /// (old tool output is cut, nothing else).
    pub compaction: Compaction,
    /// Language servers whose diagnostics the coder sees after each edit
    /// (`[[lsp]]`, see `tools/lsp.rs`). Empty = none.
    pub lsp: Vec<LspServer>,
    /// Per-role turn budgets (role -> turns); missing roles use `max_agent_turns`.
    pub max_turns: BTreeMap<String, u32>,
    /// Commit `.dibber/` changes on the base branch after every transition.
    pub auto_commit: bool,
    /// A run that sends nothing (no model output, no tool activity) for this
    /// long is stopped and handed to the human. Keep it above the longest
    /// single command (`run_command` allows up to 10 minutes).
    pub stall_secs: u64,
    /// When `run_command` checks in on a command still running, if it has no
    /// history here (a known command checks in at ~3x its usual time). The
    /// agent then sees what it is doing and decides to keep waiting or stop it.
    pub command_check_in_secs: u64,
    /// Role -> tier. Overrides the global `[roles]` model for this project.
    pub roles: BTreeMap<String, String>,
    /// Optional tier -> model overrides for this project (else global `[tiers]`).
    pub tiers: BTreeMap<String, String>,
    /// Commands that prove the code works (e.g. `cargo test`, `npm test`).
    /// Coder runs them before submitting; reviewer re-runs them.
    pub checks: Vec<String>,
    /// Formatter commands (e.g. `ruff format .`, `npx biome format --write .`).
    /// A fix step, not a gate: Dibber runs them after the coder's edits and
    /// before the checks, so the model never spends turns on whitespace and
    /// diffs stay clean. A failing formatter is ignored (the checks judge).
    pub format: Vec<String>,
    /// How `run_command` invokes a command line, e.g. `["sh", "-c"]`.
    /// Empty = OS default (`cmd /C` on Windows, `sh -c` elsewhere).
    pub shell: Vec<String>,
    pub tiering: Tiering,
    pub forecast: ForecastConfig,
    pub priority: PriorityConfig,
    pub docs: Docs,
    /// How to run the app so agents can look at it in a browser.
    pub preview: Preview,
    /// Which specs and merges Dibber approves for you (see `autonomy.rs`).
    pub autonomy: Autonomy,
    /// The red-green proof of the coder's tests (see `tdd.rs`).
    pub tdd: TddConfig,
    /// Agents searching and reading the web (see `web.rs`).
    pub web: WebConfig,
    /// The environment agents' commands run with (see `envscrub.rs`).
    pub env: EnvConfig,
    /// Which hosts a ticket's containers may reach (see `egress.rs`). Off by default.
    pub egress: EgressConfig,
    /// How a ticket's container gets its files (see `volume.rs`).
    pub toolchain: ToolchainConfig,
    /// Skills this project switched off, and how the skillsmith judges them.
    pub skills: SkillsConfig,
    /// Backing services (databases, queues…) run in Docker for each ticket
    /// (see `services.rs`). Empty = Dibber never touches Docker.
    pub services: BTreeMap<String, ServiceConfig>,
    /// Whether the one-time setup run (checks, preview, services, AGENTS.md)
    /// has been offered (see `onboarding.rs`).
    pub onboarding: Onboarding,
}

/// `[onboarding]`: when the setup run last happened, and what the base branch
/// looked like then. The run starts again by itself when the project's setup
/// files change (see `onboarding::due`); delete `fingerprint` to run it again.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Default)]
#[serde(default)]
pub struct Onboarding {
    /// The day the setup run last finished (for you to read).
    pub done: String,
    /// `onboarding::Fingerprint::hash` of the base branch the run looked at.
    #[serde(skip_serializing_if = "String::is_empty")]
    pub fingerprint: String,
}

/// One backing service, e.g. `[services.db]`, run as a Docker container.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
#[serde(default)]
pub struct ServiceConfig {
    /// Docker image with a pinned tag, e.g. `postgres:<version>`. Look the
    /// current version up; don't guess it.
    pub image: String,
    /// The port the service listens on inside the container. Dibber maps it
    /// to a free port on 127.0.0.1, given to `expose` as `{port}`.
    pub port: Option<u16>,
    /// Container environment. A value `$NAME` is read from your environment
    /// variable NAME (for secrets; never written to disk).
    pub env: BTreeMap<String, String>,
    /// A command run inside the container that succeeds once the service is
    /// ready, e.g. `pg_isready -U postgres`. Empty = wait until the port accepts.
    pub ready: String,
    /// Environment variables for agents' commands, checks and the app, e.g.
    /// `DATABASE_URL = "postgres://postgres:pw@127.0.0.1:{port}/app"`.
    pub expose: BTreeMap<String, String>,
    /// `ticket`: each ticket gets its own copy (parallel-safe). `project`:
    /// one copy everyone shares.
    pub scope: ServiceScope,
    /// Extra `docker run` arguments placed before the image, e.g. `["--tmpfs", "/var/lib/postgresql/data"]`.
    pub args: Vec<String>,
    /// Arguments after the image (the container's command), if it needs any.
    pub command: Vec<String>,
    pub ready_timeout_secs: u64,
}

impl Default for ServiceConfig {
    fn default() -> Self {
        Self {
            image: String::new(),
            port: None,
            env: BTreeMap::new(),
            ready: String::new(),
            expose: BTreeMap::new(),
            scope: ServiceScope::Ticket,
            args: vec![],
            command: vec![],
            ready_timeout_secs: 90,
        }
    }
}

/// Whether a backing service is shared by the project or per ticket.
#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq, Default)]
#[serde(rename_all = "snake_case")]
pub enum ServiceScope {
    #[default]
    Ticket,
    Project,
}

/// How skills are offered and judged (see `skills.rs`, `skillsmith.rs`).
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
#[serde(default)]
pub struct SkillsConfig {
    /// Built-in or `~/.dibber` skills this project doesn't offer its agents.
    pub disabled: Vec<String>,
    /// A new skill is on trial for this many runs it is offered in.
    pub trial_runs: u32,
    /// Offered in this many runs and never loaded: flagged as unused.
    pub unused_after: u32,
}

impl Default for SkillsConfig {
    fn default() -> Self {
        Self { disabled: vec![], trial_runs: 15, unused_after: 20 }
    }
}

/// `[env]`: what agents' commands (and checks, the app) may see of Dibber's
/// environment. Secrets (API keys, tokens, passwords) are removed from it;
/// see `envscrub.rs` for the rules.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Default)]
#[serde(default)]
pub struct EnvConfig {
    /// Variable names to keep even though they look secret, e.g.
    /// `pass = ["NPM_TOKEN"]` for a project whose install needs it.
    pub pass: Vec<String>,
}

/// `[egress]`: with Docker and a dev container, limit what a ticket's
/// containers can reach to package registries and `allow` (see `egress.rs`).
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Default)]
#[serde(default)]
pub struct EgressConfig {
    /// Off by default: containers reach the whole network, as before.
    pub enabled: bool,
    /// Hosts to allow besides the registries found from the project's
    /// manifests: `example.com` or `*.example.com` (subdomains only).
    pub allow: Vec<String>,
}

/// `[toolchain]`: how a ticket's container gets its files.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Default)]
#[serde(default)]
pub struct ToolchainConfig {
    pub mount: Mount,
}

/// `[toolchain] mount`. Docker Desktop on Windows serves a bind mount of an
/// NTFS folder slowly and without file-change events, so there the container
/// works on a named volume that Dibber syncs with the worktree (`volume.rs`).
/// Neither way gives `git` inside the container a repository: a worktree's
/// `.git` file points at a host path. Dibber does git on the host.
#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Default)]
#[serde(rename_all = "lowercase")]
pub enum Mount {
    /// A volume on Windows, a bind mount elsewhere.
    #[default]
    Auto,
    /// Always a synced volume.
    Volume,
    /// Always a bind mount of the worktree.
    Bind,
}

impl ToolchainConfig {
    /// Should containers work on a synced volume rather than a bind mount?
    pub fn volume(&self) -> bool {
        match self.mount {
            Mount::Auto => cfg!(windows),
            Mount::Volume => true,
            Mount::Bind => false,
        }
    }
}

/// Web research for agents. On by default; it needs no keys or setup.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
#[serde(default)]
pub struct WebConfig {
    /// Give agents `web_search` and `fetch_url`. Off for private or
    /// air-gapped projects.
    pub enabled: bool,
    /// Searches one agent run may make.
    pub max_searches: u32,
    /// Pages one agent run may read.
    pub max_fetches: u32,
}

impl Default for WebConfig {
    fn default() -> Self {
        Self { enabled: true, max_searches: 15, max_fetches: 30 }
    }
}

/// How to run the project's UI for `check_page` and before/after screenshots.
/// Everything is optional: with nothing set, agents can still open files and
/// absolute URLs.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
#[serde(default)]
pub struct Preview {
    /// Run before `start` in a fresh checkout, e.g. `npm ci`. Keep it idempotent.
    pub setup: String,
    /// Starts a dev server, e.g. `npm run dev -- --port {port}`. Dibber picks a
    /// free `{port}` (also in `$PORT`) and stops the server when done.
    /// Needed for "before" screenshots.
    pub start: String,
    /// Where the app answers. With `start` empty, a server you run yourself.
    pub url: String,
    /// Seconds to wait for the server to answer.
    pub ready_timeout_secs: u64,
    /// Browser window size, [width, height].
    pub viewport: [u32; 2],
    /// Path to Chrome/Edge/Chromium. Empty = find one.
    pub browser: String,
}

impl Default for Preview {
    fn default() -> Self {
        Self {
            setup: String::new(),
            start: String::new(),
            url: "http://localhost:{port}/".into(),
            ready_timeout_secs: 60,
            viewport: [1280, 800],
            browser: String::new(),
        }
    }
}

impl Preview {
    /// Is there an app to look at (one we start, or one already running)?
    pub fn configured(&self) -> bool {
        !self.start.trim().is_empty() || (!self.url.trim().is_empty() && !self.url.contains("{port}"))
    }
}

/// The `[github]` settings: remote, polling and PR behavior.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
#[serde(default)]
pub struct Github {
    /// Git remote that PR branches are pushed to (and forked from).
    pub remote: String,
    /// How often to check open PRs, in seconds.
    pub poll_secs: u64,
}

impl Default for Github {
    fn default() -> Self {
        Self { remote: "origin".into(), poll_secs: 60 }
    }
}

/// Guesses used until there's enough history (see `forecast.rs`).
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
#[serde(default)]
pub struct ForecastConfig {
    /// Agent minutes per ticket size, before there's history.
    pub xs_minutes: f64,
    pub s_minutes: f64,
    pub m_minutes: f64,
    pub l_minutes: f64,
    /// Minutes a ticket waits on you (reviews, questions), before there's history.
    pub human_minutes: f64,
    /// Finished tickets of a size needed before trusting history over the guesses.
    pub min_samples: usize,
    /// Monte Carlo runs per forecast.
    pub runs: usize,
}

impl Default for ForecastConfig {
    fn default() -> Self {
        Self {
            xs_minutes: 10.0,
            s_minutes: 25.0,
            m_minutes: 60.0,
            l_minutes: 150.0,
            human_minutes: 30.0,
            min_samples: 5,
            runs: 10_000,
        }
    }
}

impl ForecastConfig {
    /// The typical agent minutes for a ticket of this size.
    pub fn agent_minutes(&self, size: crate::ticket::Size) -> f64 {
        use crate::ticket::Size::*;
        match size {
            XS => self.xs_minutes,
            S => self.s_minutes,
            M => self.m_minutes,
            L => self.l_minutes,
        }
    }
}

/// How the backlog is ordered (see `priority.rs`).
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
#[serde(default)]
pub struct PriorityConfig {
    /// How much risk/urgency lifts a ticket: score × (1 + risk_weight × risk).
    pub risk_weight: f32,
    /// Bugs are scored with at least this risk.
    pub bug_risk_floor: u8,
    /// Security issues are scored with at least this risk.
    pub security_risk_floor: u8,
}

impl Default for PriorityConfig {
    fn default() -> Self {
        Self { risk_weight: 0.25, bug_risk_floor: 3, security_risk_floor: 4 }
    }
}

/// When to bump a ticket to a stronger model tier.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
#[serde(default)]
pub struct Tiering {
    pub bump_after_review_rounds: u32,
    pub strong_tier: String,
}

/// Which paths the docs gardener may change.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
#[serde(default)]
pub struct Docs {
    /// Paths the docs gardener may touch. Docs-only chores merge without a gate.
    pub paths: Vec<String>,
}

impl Default for ProjectConfig {
    fn default() -> Self {
        Self {
            base_branch: "main".into(),
            merge: MergeMode::Auto,
            github: Github::default(),
            max_parallel: 1,
            max_review_rounds: 3,
            max_merge_attempts: 2,
            max_agent_turns: 60,
            edit_mode: EditMode::default(),
            compaction: Compaction::default(),
            lsp: vec![],
            max_turns: [("refiner", 30), ("reviewer", 30), ("tester", 80)]
                .into_iter()
                .map(|(r, n)| (r.to_string(), n))
                .collect(),
            auto_commit: true,
            stall_secs: 20 * 60,
            command_check_in_secs: 15,
            roles: BTreeMap::new(),
            tiers: BTreeMap::new(),
            checks: vec![],
            format: vec![],
            shell: vec![],
            tiering: Tiering::default(),
            forecast: ForecastConfig::default(),
            priority: PriorityConfig::default(),
            docs: Docs::default(),
            preview: Preview::default(),
            autonomy: Autonomy::default(),
            tdd: TddConfig::default(),
            web: WebConfig::default(),
            env: EnvConfig::default(),
            egress: EgressConfig::default(),
            toolchain: ToolchainConfig::default(),
            skills: SkillsConfig::default(),
            services: BTreeMap::new(),
            onboarding: Onboarding::default(),
        }
    }
}

impl Default for Tiering {
    fn default() -> Self {
        Self { bump_after_review_rounds: 2, strong_tier: "strong".into() }
    }
}

impl Default for Docs {
    fn default() -> Self {
        Self { paths: vec!["README.md".into(), "docs/".into()] }
    }
}

impl ProjectConfig {
    /// Where the project's config file lives in a repo.
    pub fn path(repo: &Path) -> PathBuf {
        repo.join(DIBBER_DIR).join("project.toml")
    }

    /// Load the project's config, falling back to defaults for missing keys.
    pub fn load(repo: &Path) -> Result<Self> {
        let path = Self::path(repo);
        let text = std::fs::read_to_string(&path).with_context(|| format!("reading {}", path.display()))?;
        toml::from_str(&text).with_context(|| format!("parsing {}", path.display()))
    }

    /// Settings that make agents trip over each other when several run at once.
    pub fn parallel_warnings(&self) -> Vec<String> {
        if self.max_parallel <= 1 {
            return vec![];
        }
        let p = &self.preview;
        let n = self.max_parallel;
        let mut out = vec![];
        // No [preview] yet (the default url has a {port} placeholder): nothing is shared.
        if p.start.trim().is_empty() && p.configured() {
            out.push(format!(
                "Up to {n} agents work at once, but they all test the one copy of your app at {}, which doesn't \
                 run their changes. Give `[preview]` a `start` command that takes `{{port}}`, so each runs its own.",
                p.url
            ));
        } else if !p.start.trim().is_empty() && !p.start.contains("{port}") && !p.start.contains("PORT") {
            out.push(format!(
                "Up to {n} agents work at once, but the app's start command always uses the same port, so their \
                 copies would collide. Put `{{port}}` in it, e.g. `npm run dev -- --port {{port}}`."
            ));
        }
        for (name, svc) in &self.services {
            if svc.scope == ServiceScope::Project {
                out.push(format!(
                    "Up to {n} agents work at once, but they share one '{name}' and its data. Set its scope to \
                     \"ticket\" so each ticket gets its own."
                ));
            }
        }
        out
    }

    /// The workflow rules these settings imply.
    pub fn rules(&self) -> Rules {
        Rules {
            max_review_rounds: self.max_review_rounds,
            bump_after_review_rounds: self.tiering.bump_after_review_rounds,
            strong_tier: self.tiering.strong_tier.clone(),
            max_merge_attempts: self.max_merge_attempts,
        }
    }

    /// The shell prefix for `run_command`. On Windows, Git Bash is preferred when
    /// installed: models write bash far more reliably than cmd. (The bare `bash`
    /// on Windows is often WSL, a different machine, so we use Git's own path.)
    pub fn shell_prefix(&self) -> Vec<String> {
        if !self.shell.is_empty() {
            return self.shell.clone();
        }
        if cfg!(windows) {
            let candidates = [
                std::env::var("ProgramFiles").map(|p| format!(r"{p}\Git\bin\bash.exe")),
                std::env::var("LOCALAPPDATA").map(|p| format!(r"{p}\Programs\Git\bin\bash.exe")),
            ];
            for c in candidates.into_iter().flatten() {
                if Path::new(&c).exists() {
                    return vec![c, "-c".into()];
                }
            }
            vec!["cmd".into(), "/C".into()]
        } else {
            vec!["sh".into(), "-c".into()]
        }
    }

    /// Turn budget for a role.
    pub fn turns_for(&self, role: Role) -> u32 {
        self.max_turns.get(role.as_str()).copied().unwrap_or(self.max_agent_turns)
    }

    /// The tier this project pins a role to, if any (else the global `[roles]`).
    pub fn role_tier(&self, role: Role) -> Option<&str> {
        self.roles.get(role.as_str()).map(String::as_str)
    }

    /// Drop `[roles]` entries from `<repo>/.dibber/project.toml` so those roles
    /// use the global model. Edits the file in place, keeping comments.
    /// Set one top-level number in project.toml, keeping its comments and layout.
    pub fn set_number(repo: &Path, key: &str, value: i64) -> Result<()> {
        let path = Self::path(repo);
        let text = std::fs::read_to_string(&path).with_context(|| format!("reading {}", path.display()))?;
        let mut doc: toml_edit::DocumentMut = text.parse().with_context(|| format!("parsing {}", path.display()))?;
        doc[key] = toml_edit::value(value);
        let fresh = doc.to_string();
        toml::from_str::<ProjectConfig>(&fresh).with_context(|| format!("{key} = {value} isn't valid"))?;
        std::fs::write(&path, fresh)?;
        Ok(())
    }

    /// Set `[table] key = value` in project.toml, keeping its comments and
    /// layout; refused if the result isn't a valid config.
    pub fn set_in_table(repo: &Path, table: &str, key: &str, value: impl Into<toml_edit::Value>) -> Result<()> {
        let path = Self::path(repo);
        let text = std::fs::read_to_string(&path).with_context(|| format!("reading {}", path.display()))?;
        let mut doc: toml_edit::DocumentMut = text.parse().with_context(|| format!("parsing {}", path.display()))?;
        if !doc.contains_table(table) {
            doc[table] = toml_edit::table();
        }
        doc[table][key] = toml_edit::value(value);
        let fresh = doc.to_string();
        toml::from_str::<ProjectConfig>(&fresh).with_context(|| format!("[{table}] {key} isn't valid"))?;
        std::fs::write(&path, fresh)?;
        Ok(())
    }

    /// Remove per-role model overrides from project.toml, keeping everything else in the file.
    pub fn remove_role_overrides(repo: &Path, roles: &[&str]) -> Result<()> {
        let path = Self::path(repo);
        let text = std::fs::read_to_string(&path).with_context(|| format!("reading {}", path.display()))?;
        let mut doc: toml_edit::DocumentMut = text.parse().with_context(|| format!("parsing {}", path.display()))?;
        let mut changed = false;
        if let Some(table) = doc.get_mut("roles").and_then(|t| t.as_table_like_mut()) {
            for r in roles {
                changed |= table.remove(r).is_some();
            }
        }
        if changed {
            std::fs::write(&path, doc.to_string())?;
        }
        Ok(())
    }
}

/// A starting AGENTS.md (agents.md) for a brand-new project. Written only
/// where Dibber makes the first commit itself (`setup::bootstrap`); an
/// existing repo never gets files at its root without a ticket.
pub const DEFAULT_AGENTS_MD: &str = "\
# AGENTS.md

Instructions for coding agents (Dibber, Codex, Claude Code, Cursor...). Keep it short and true.

## Who the end users are

## Stack and conventions

## How to build and test
";

/// Create `<repo>/.dibber/` with default files. Never overwrites existing
/// files. Project instructions live in the repo's AGENTS.md and skills in
/// `.agents/skills/` (open standards), not here.
pub fn init_project(repo: &Path) -> Result<()> {
    let dir = repo.join(DIBBER_DIR);
    for sub in ["tickets", "roles", "retros"] {
        std::fs::create_dir_all(dir.join(sub))?;
    }
    let write_new = |name: &str, contents: &str| -> Result<()> {
        let p = dir.join(name);
        if !p.exists() {
            std::fs::write(p, contents)?;
        }
        Ok(())
    };
    // Use the repo's own branch name (main, master, trunk...) when it has one.
    // New projects only wait for you on risky work (older ones keep `always`).
    let mut project = ProjectConfig { autonomy: Autonomy::for_new_project(), ..ProjectConfig::default() };
    if let Ok(b) = crate::git::git(repo, &["symbolic-ref", "--short", "HEAD"]) {
        project.base_branch = b.trim().to_string();
    }
    write_new("project.toml", &toml::to_string_pretty(&project)?)?;
    // Run transcripts are big and local; tickets and metrics are history worth keeping.
    write_new(".gitignore", "")?;
    ensure_ignored(repo, &["runs/", "paused", "lock", "shots/"])
}

/// Make sure `.dibber/.gitignore` lists these entries (local runtime state).
pub fn ensure_ignored(repo: &Path, entries: &[&str]) -> Result<()> {
    let p = repo.join(DIBBER_DIR).join(".gitignore");
    let mut text = std::fs::read_to_string(&p).unwrap_or_default();
    let before = text.len();
    for e in entries {
        if !text.lines().any(|l| l.trim() == *e) {
            if !text.is_empty() && !text.ends_with('\n') {
                text.push('\n');
            }
            text.push_str(e);
            text.push('\n');
        }
    }
    if text.len() != before {
        std::fs::write(p, text)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    #[test]
    fn images_take_turns_with_chat_only_on_one_machine() {
        let mut g: GlobalConfig = toml::from_str(
            r#"
            [providers.chat]
            base_url = "http://127.0.0.1:8080/v1"
            [providers.images]
            base_url = "http://localhost:8888/v1"
            [providers.cloud]
            base_url = "http://192.0.2.1/v1"
            [models.qwen]
            provider = "chat"
            model = "qwen4"
            [tiers]
            local = "qwen"
            strong = "qwen"
            "#,
        )
        .unwrap();
        g.roles.clear();
        assert!(!g.batches_assets(), "no image model picked");
        assert!(g.image_server().unwrap().is_none());
        g.assets.image_provider = "images".into();
        g.assets.image_model = "klein".into();
        assert!(g.batches_assets());
        assert!(g.resolve_model("qwen").unwrap().shares_gpu);
        assert_eq!(g.local_chat_models().iter().map(|m| m.model.as_str()).collect::<Vec<_>>(), ["qwen4"]);
        g.assets.batch = Some(false);
        assert!(!g.resolve_model("qwen").unwrap().shares_gpu);
        g.assets = AssetsConfig { image_provider: "cloud".into(), image_model: "klein".into(), batch: None };
        assert!(!g.batches_assets(), "a server elsewhere doesn't need this card");
        g.assets.image_provider = "gone".into();
        assert_eq!(g.validate().len(), 1);
    }

    #[test]
    fn parallel_warning_needs_a_shared_app() {
        let mut p = super::ProjectConfig { max_parallel: 3, ..Default::default() };
        // No [preview] at all: nothing is shared, nothing to say.
        assert!(p.parallel_warnings().is_empty(), "{:?}", p.parallel_warnings());
        // One fixed URL for everyone: that is shared.
        p.preview.url = "http://localhost:3000/".into();
        assert!(p.parallel_warnings()[0].contains("one copy of your app"));
        // Each agent starts its own on a port: fine.
        p.preview.start = "npm run dev -- --port {port}".into();
        assert!(p.parallel_warnings().is_empty());
        // One agent at a time: fine whatever the preview.
        p.preview.start = "npm run dev".into();
        p.max_parallel = 1;
        assert!(p.parallel_warnings().is_empty());
    }

    #[test]
    fn removing_a_project_forgets_only_that_one() {
        let mut g = super::GlobalConfig::default();
        for n in ["a", "b"] {
            g.projects.push(super::ProjectRef { name: n.into(), path: n.into() });
        }
        assert!(g.remove_project(std::path::Path::new("a")));
        assert!(!g.remove_project(std::path::Path::new("a")));
        assert_eq!(g.projects.iter().map(|p| p.name.as_str()).collect::<Vec<_>>(), ["b"]);
    }

    #[test]
    fn opening_a_deleted_project_never_recreates_it() {
        let gone = std::env::temp_dir().join(format!("dibber-deleted-project-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&gone);
        let err = crate::orchestrator::OrchestratorConfig::from_disk(&gone).err().expect("missing folder is an error");
        assert!(err.downcast_ref::<crate::orchestrator::ProjectMissing>().is_some(), "{err:#}");
        assert!(!gone.exists(), "the folder must not be created again");
    }

    #[test]
    fn quiet_hours_can_wrap_midnight() {
        let t = |s: &str| chrono::NaiveTime::parse_from_str(s, "%H:%M").unwrap();
        let night = super::NotifyConfig { quiet_hours: "22:00-08:00".into(), ..Default::default() };
        assert!(night.is_quiet(t("23:30")) && night.is_quiet(t("07:59")));
        assert!(!night.is_quiet(t("08:00")) && !night.is_quiet(t("12:00")));
        let lunch = super::NotifyConfig { quiet_hours: "12:00 - 13:00".into(), ..Default::default() };
        assert!(lunch.is_quiet(t("12:30")) && !lunch.is_quiet(t("13:00")));
        assert!(!super::NotifyConfig { quiet_hours: "soon".into(), ..Default::default() }.is_quiet(t("12:00")));
    }

    #[test]
    fn office_hours_fall_due_once_per_slot() {
        let at = |s: &str| chrono::NaiveDateTime::parse_from_str(s, "%Y-%m-%d %H:%M").unwrap();
        let cfg = super::NotifyConfig { office_hours: vec!["09:30".into(), " 16:00".into()], ..Default::default() };
        assert!(cfg.has_office_hours());
        assert!(!cfg.office_due(at("2026-12-09 09:00"), at("2026-12-09 09:29")));
        assert!(cfg.office_due(at("2026-12-09 09:29"), at("2026-12-09 09:30")));
        assert!(!cfg.office_due(at("2026-12-09 09:30"), at("2026-12-09 15:59")), "a slot fires once");
        assert!(cfg.office_due(at("2026-12-09 15:00"), at("2026-12-09 17:00")));
        // Across midnight, and after a sleep of several days.
        assert!(cfg.office_due(at("2026-12-09 17:00"), at("2026-12-10 09:31")));
        assert!(cfg.office_due(at("2026-12-01 17:00"), at("2026-12-10 08:00")));
        assert!(!super::NotifyConfig::default().office_due(at("2026-12-01 00:00"), at("2026-12-10 00:00")));
        let bad = super::NotifyConfig { office_hours: vec!["noon".into()], ..Default::default() };
        assert!(!bad.has_office_hours());
    }

    use super::*;

    #[test]
    fn empty_files_are_valid_configs() {
        let g: GlobalConfig = toml::from_str("").unwrap();
        assert_eq!(g, GlobalConfig::default());
        let p: ProjectConfig = toml::from_str("").unwrap();
        assert_eq!(p, ProjectConfig::default());
    }

    #[test]
    fn defaults_round_trip() {
        let g = GlobalConfig::default();
        let back: GlobalConfig = toml::from_str(&toml::to_string_pretty(&g).unwrap()).unwrap();
        assert_eq!(back, g);
        let p = ProjectConfig::default();
        let back: ProjectConfig = toml::from_str(&toml::to_string_pretty(&p).unwrap()).unwrap();
        assert_eq!(back, p);
    }

    #[test]
    fn provider_max_concurrent_is_optional() {
        let text = r#"
            [providers.one]
            base_url = "http://localhost:8080/v1"
            max_concurrent = 1
            [providers.free]
            base_url = "http://localhost:11434/v1"
            [models.m]
            provider = "one"
            model = "x"
        "#;
        let g: GlobalConfig = toml::from_str(text).unwrap();
        assert_eq!(g.providers["one"].max_concurrent, Some(1));
        assert_eq!(g.providers["free"].max_concurrent, None);
        assert_eq!(g.resolve_model("m").unwrap().max_concurrent, Some(1));
        // Unlimited isn't written back out.
        assert!(!toml::to_string_pretty(&GlobalConfig::default()).unwrap().contains("max_concurrent"));
    }

    /// A config with one model (`base:14b`) on both tiers, as first-run setup writes it.
    fn configured() -> GlobalConfig {
        let mut g = GlobalConfig::default();
        let found =
            FoundModel { id: "base:14b".into(), tools: Some(true), vision: Some(false), context_tokens: Some(32768) };
        g.choose_model("local", "http://localhost:11434/v1", &found);
        g
    }

    #[test]
    fn default_has_no_model() {
        let g = GlobalConfig::default();
        assert!(g.providers.is_empty() && g.models.is_empty() && g.tiers.is_empty());
        for e in [g.resolve_tier("local", None).unwrap_err(), g.resolve_for_role(Role::Coder, None, None).unwrap_err()]
        {
            assert_eq!(ModelError::kind_of(&e), Some(ModelErrorKind::NotConfigured));
            assert!(format!("{e:#}").contains("Pick a model to get started."));
        }
    }

    #[test]
    fn choosing_a_model_sets_both_tiers() {
        let g = configured();
        for tier in ["local", "strong"] {
            let m = g.resolve_tier(tier, None).unwrap();
            assert_eq!((m.model.as_str(), m.base_url.as_str()), ("base:14b", "http://localhost:11434/v1"));
            assert_eq!((m.vision, m.context_tokens), (Some(false), Some(32768)));
        }
        assert!(g.validate().is_empty());
        // Survives a trip through config.toml.
        let back: GlobalConfig = toml::from_str(&toml::to_string_pretty(&g).unwrap()).unwrap();
        assert_eq!(back, g);
    }

    #[test]
    fn resolves_tier_to_model() {
        let g = configured();
        let m = g.resolve_tier("strong", None).unwrap();
        assert_eq!(m.base_url, "http://localhost:11434/v1");
        assert!(m.api_key.is_none());
        assert!(g.resolve_tier("nope", None).is_err());
    }

    #[test]
    fn project_tiers_override_global() {
        let mut g = configured();
        g.models.insert(
            "big".into(),
            ModelConfig {
                provider: "local".into(),
                model: "big:70b".into(),
                vision: None,
                context_tokens: None,
                max_tokens: None,
                extra_body: BTreeMap::new(),
                price: None,
            },
        );
        let mut p = ProjectConfig::default();
        p.tiers.insert("strong".into(), "big".into());
        assert_eq!(g.resolve_tier("strong", Some(&p)).unwrap().model, "big:70b");
        assert_eq!(g.resolve_tier("local", Some(&p)).unwrap().model, "base:14b");
    }

    fn with_model(g: &mut GlobalConfig, name: &str, id: &str) {
        g.models.insert(
            name.into(),
            ModelConfig {
                provider: "local".into(),
                model: id.into(),
                vision: None,
                context_tokens: None,
                max_tokens: None,
                extra_body: BTreeMap::new(),
                price: None,
            },
        );
    }

    #[test]
    fn model_facts_parse_and_resolve() {
        let text = "provider = \"local\"\nmodel = \"m\"\nmax_tokens = 4096\n\n[extra_body]\nreasoning = { effort = \"high\" }\nkeep_alive = \"30m\"\n";
        let m: ModelConfig = toml::from_str(text).unwrap();
        assert_eq!(m.max_tokens, Some(4096));
        assert_eq!(m.extra_body["keep_alive"].as_str(), Some("30m"));
        // Resolving turns them into JSON the client sends as written.
        let mut g = GlobalConfig::default();
        g.providers.insert(
            "local".into(),
            ProviderConfig { base_url: "http://x/v1".into(), api_key_env: String::new(), max_concurrent: None },
        );
        g.models.insert("m".into(), m);
        let r = g.resolve_model("m").unwrap();
        assert_eq!(r.max_tokens, Some(4096));
        assert_eq!(r.extra_body["reasoning"]["effort"].as_str(), Some("high"));
        assert_eq!(r.extra_body["keep_alive"].as_str(), Some("30m"));
    }

    #[test]
    fn roles_take_sampling_and_keep_it_across_escalation() {
        // Both shapes parse: the bare model name and a table with sampling.
        let parsed: BTreeMap<String, RoleChoice> = toml::from_str(
            "coder = \"fast\"\n\n[dreamer]\nmodel = \"base\"\ntemperature = 0.9\ntop_p = 0.95\nseed = 7\n",
        )
        .unwrap();
        assert_eq!(parsed["coder"], RoleChoice::Model("fast".into()));
        assert_eq!(parsed["dreamer"].model_name(), Some("base"));

        let mut g = GlobalConfig::default();
        g.providers.insert(
            "local".into(),
            ProviderConfig { base_url: "http://x/v1".into(), api_key_env: String::new(), max_concurrent: None },
        );
        with_model(&mut g, "base", "base:14b");
        with_model(&mut g, "fast", "fast:7b");
        g.tiers.insert("strong".into(), "base".into());
        g.roles = parsed;

        let d = g.resolve_for_role(Role::Dreamer, None, None).unwrap();
        assert_eq!(d.model, "base:14b");
        assert_eq!(d.temperature, Some(0.9));
        assert_eq!(d.top_p, Some(0.95));
        assert_eq!(d.seed, Some(7));
        // A plain model name carries no sampling of its own.
        let c = g.resolve_for_role(Role::Coder, None, None).unwrap();
        assert_eq!(c.model, "fast:7b");
        assert_eq!(c.temperature, None);
        // Escalating to another model keeps the role's sampling.
        let up = g.resolve_for_role(Role::Dreamer, Some("strong"), None).unwrap();
        assert_eq!(up.model, "base:14b");
        assert_eq!(up.temperature, Some(0.9));
    }

    #[test]
    fn price_is_optional_and_parses() {
        let old = "provider = \"local\"\nmodel = \"m\"\n";
        let m: ModelConfig = toml::from_str(old).unwrap();
        assert_eq!(m.price, None);

        let priced = format!("{old}[price]\ninput = 3.0\noutput = 15.0\ncached = 0.3\n");
        let m: ModelConfig = toml::from_str(&priced).unwrap();
        assert_eq!(m.price, Some(Price { input: 3.0, output: 15.0, cached: Some(0.3) }));

        let no_cache = format!("{old}[price]\ninput = 1.0\noutput = 2.0\n");
        let m: ModelConfig = toml::from_str(&no_cache).unwrap();
        assert_eq!(m.price.unwrap().cached, None);
    }

    #[test]
    fn role_resolution_order() {
        let mut g = configured();
        with_model(&mut g, "big", "big:70b");
        with_model(&mut g, "fast", "fast:7b");
        g.tiers.insert("strong".into(), "big".into());
        let mut p = ProjectConfig::default();

        // Nothing set: tier local.
        assert_eq!(g.resolve_for_role(Role::Coder, None, Some(&p)).unwrap().model, "base:14b");
        // Global [roles] model.
        g.roles.insert("coder".into(), RoleChoice::Model("fast".into()));
        assert_eq!(g.resolve_for_role(Role::Coder, None, Some(&p)).unwrap().model, "fast:7b");
        assert_eq!(g.resolve_for_role(Role::Reviewer, None, Some(&p)).unwrap().model, "base:14b");
        // Project [roles] tier beats it.
        p.roles.insert("coder".into(), "strong".into());
        assert_eq!(g.resolve_for_role(Role::Coder, None, Some(&p)).unwrap().model, "big:70b");
        // The ticket's tier (escalation) beats both.
        assert_eq!(g.resolve_for_role(Role::Coder, Some("local"), Some(&p)).unwrap().model, "base:14b");
        // A dangling global pick is an error, not a silent fallback.
        g.roles.insert("reviewer".into(), RoleChoice::Model("gone".into()));
        assert!(g.resolve_for_role(Role::Reviewer, None, Some(&p)).is_err());
        assert_eq!(g.validate().len(), 1);
    }

    #[test]
    fn old_global_config_without_roles_parses() {
        let g: GlobalConfig = toml::from_str(
            "[tiers]
local = \"x\"
",
        )
        .unwrap();
        assert!(g.roles.is_empty());
    }

    #[test]
    fn remove_role_overrides_keeps_the_rest() {
        let dir = std::env::temp_dir().join(format!("dibber-roles-{}", std::process::id()));
        std::fs::create_dir_all(dir.join(DIBBER_DIR)).unwrap();
        let text = "# my notes
base_branch = \"main\"

[roles]
# keep me
coder = \"local\"
reviewer = \"strong\"
";
        std::fs::write(ProjectConfig::path(&dir), text).unwrap();
        ProjectConfig::remove_role_overrides(&dir, &["coder"]).unwrap();
        let after = std::fs::read_to_string(ProjectConfig::path(&dir)).unwrap();
        assert!(after.contains("# my notes"));
        assert!(!after.contains("coder"));
        let p = ProjectConfig::load(&dir).unwrap();
        assert_eq!(p.role_tier(Role::Reviewer), Some("strong"));
        assert_eq!(p.role_tier(Role::Coder), None);
        std::fs::remove_dir_all(&dir).ok();
    }
}
