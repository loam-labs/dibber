//! Global settings: providers, the model each role runs on, and tiers.
//!
//! Edits a draft of `~/.dibber/config.toml`. Each provider is asked which
//! models it has (when shown, and after you edit its URL or key name), so you
//! can pick one from a list. Save writes the file and
//! tells open projects to reload (the next agent run uses the new model).

use std::collections::BTreeMap;
use std::path::PathBuf;

use dibber_core::assets::maker::list_image_models;
use dibber_core::assumptions;
use dibber_core::autonomy::Gate;
use dibber_core::config::{
    GlobalConfig, ModelConfig, ProjectConfig, ProviderConfig, RoleChoice, ThemeChoice, TomlValue, UpdateConfig,
    read_env,
};
use dibber_core::llm::openai::list_models;
use dibber_core::ticket::Size;
use dibber_core::workflow::Role;
use gpui_kit::component::button::{Button, ButtonVariants};
use gpui_kit::component::input::{Input, InputEvent, InputState};
use gpui_kit::component::progress::Progress;
use gpui_kit::component::select::{SearchableVec, Select, SelectEvent, SelectItem, SelectState};
use gpui_kit::component::switch::Switch;
use gpui_kit::component::tag::Tag;
use gpui_kit::component::text::TextView;
use gpui_kit::component::{ActiveTheme, Sizable, h_flex, v_flex};
use gpui_kit::prelude::FluentBuilder;
use gpui_kit::*;

use crate::theme::{Type, radius, size, space};
use crate::updater::{self, Status, Updater};

/// Roles you can pick a model for. Ceremonies without their own tier (the
/// retro included) use the dreamer's model; the docs gardener isn't built yet.
const ROLES: &[Role] = &[Role::Refiner, Role::Coder, Role::Reviewer, Role::Dreamer];

/// Quick-add presets: (name, base URL, API key env var).
const PRESETS: &[(&str, &str, &str)] = &[
    ("ollama", "http://localhost:11434/v1", ""),
    ("lmstudio", "http://localhost:1234/v1", ""),
    ("llamacpp", "http://localhost:8080/v1", ""),
    ("openrouter", "https://openrouter.ai/api/v1", "OPENROUTER_API_KEY"),
    ("openai", "https://api.openai.com/v1", "OPENAI_API_KEY"),
];

/// Emitted after Save (or after a project override is removed).
pub struct SettingsSaved;

/// One entry in a model dropdown. Values: `""` = default, `m:<name>` = a
/// configured model, `f:<provider>\n<id>` = fetched from a provider, not yet added.
#[derive(Clone)]
pub(crate) struct Choice {
    value: String,
    title: SharedString,
}

impl SelectItem for Choice {
    type Value = String;
    fn title(&self) -> SharedString {
        self.title.clone()
    }
    fn value(&self) -> &String {
        &self.value
    }
}

pub(crate) type ModelSelect = Entity<SelectState<SearchableVec<Choice>>>;

/// What a dropdown sets.
#[derive(Clone)]
enum Target {
    Role(Role),
    Tier(String),
    /// The model that makes images.
    Images,
}

enum Fetch {
    Loading,
    Done(Vec<String>),
    Failed(String),
}

struct ProviderRow {
    name: String,
    url: Entity<InputState>,
    key_env: Entity<InputState>,
    /// Requests allowed at once to this server (empty = no limit).
    max_concurrent: Entity<InputState>,
    /// Shown next to the key field; computed on load/refresh, not per frame
    /// (on Windows, `read_env` shells out to the registry).
    key_status: KeyStatus,
}

#[derive(Clone, PartialEq)]
enum KeyStatus {
    NotNeeded,
    Found,
    Missing,
}

#[derive(Clone)]
struct ModelRow {
    name: String,
    max_tokens: Entity<InputState>,
    /// Context window in tokens (empty = ask the server).
    context: Entity<InputState>,
}

/// A role's sampling overrides, shown beside its model picker.
#[derive(Clone)]
struct RoleRow {
    role: String,
    temperature: Entity<InputState>,
    top_p: Entity<InputState>,
    seed: Entity<InputState>,
}

pub struct SettingsView {
    pub(crate) draft: GlobalConfig,
    pub(crate) dirty: bool,
    providers: Vec<ProviderRow>,
    models: Vec<ModelRow>,
    role_rows: Vec<RoleRow>,
    fetched: BTreeMap<String, Fetch>,
    /// The models that make images, per provider.
    pub(crate) image_models: BTreeMap<String, Vec<String>>,
    selects: Vec<(Target, ModelSelect)>,
    /// The open project, to show (and clear) its `[roles]` overrides.
    project: Option<(PathBuf, ProjectConfig)>,
    /// The project's assumptions ledger, shown (and reviewed) under "This project".
    ledger: Vec<assumptions::Entry>,
    show_models: bool,
    /// The open page.
    page: Page,
    /// Show assumptions already confirmed or rejected.
    show_reviewed: bool,
    pub(crate) message: Option<(bool, String)>,
    /// New versions: Settings > Updates draws from it and drives it.
    updater: Entity<Updater>,
    /// Settings > GitHub (`settings_github.rs`).
    pub(crate) github: crate::settings_github::GitHubCard,
    /// Settings > Models > Images (`settings_images.rs`).
    pub(crate) image_test: crate::settings_images::ImageTest,
    _subs: Vec<Subscription>,
    _updater_sub: Subscription,
}

/// Emitted by Confirm/Reject on an assumption: the workspace sends `Command::ReviewAssumption`.
pub struct ReviewAssumption {
    pub id: String,
    pub confirm: bool,
}

/// Emitted by the "Ceremonies" button: the workspace shows that screen.
pub struct OpenCeremonies;

impl EventEmitter<SettingsSaved> for SettingsView {}
impl EventEmitter<OpenCeremonies> for SettingsView {}
impl EventEmitter<ReviewAssumption> for SettingsView {}

impl SettingsView {
    pub fn new(
        project: Option<PathBuf>,
        updater: Entity<Updater>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let _updater_sub = cx.observe(&updater, |_, _, cx| cx.notify());
        let mut v = Self {
            draft: GlobalConfig::default(),
            dirty: false,
            providers: vec![],
            models: vec![],
            role_rows: vec![],
            fetched: BTreeMap::new(),
            image_models: BTreeMap::new(),
            selects: vec![],
            project: None,
            ledger: vec![],
            show_models: false,
            page: Page::Project,
            show_reviewed: false,
            message: None,
            updater,
            github: Default::default(),
            image_test: Default::default(),
            _subs: vec![],
            _updater_sub,
        };
        v.set_project(project);
        v.reload(window, cx); // also lists each provider's models
        v.check_github(cx);
        v
    }

    /// Called whenever the view is shown again.
    pub fn reopen(&mut self, project: Option<PathBuf>, window: &mut Window, cx: &mut Context<Self>) {
        self.set_project(project);
        if !self.dirty {
            self.reload(window, cx);
        }
        self.check_github(cx);
        cx.notify();
    }

    fn set_project(&mut self, project: Option<PathBuf>) {
        self.project = project.map(|p| {
            let cfg = ProjectConfig::load(&p).unwrap_or_default();
            (p, cfg)
        });
        self.ledger = self.project.as_ref().map(|(p, _)| assumptions::load(p)).unwrap_or_default();
    }

    /// Confirm or reject an assumption: the workspace sends the command; the row updates at once.
    fn review_assumption(&mut self, id: String, confirm: bool, cx: &mut Context<Self>) {
        if let Some(e) = self.ledger.iter_mut().find(|e| e.id == id) {
            e.status = if confirm { assumptions::Status::Confirmed } else { assumptions::Status::Rejected };
        }
        cx.emit(ReviewAssumption { id, confirm });
        cx.notify();
    }

    /// Throw away the draft and read the file again.
    fn reload(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        match GlobalConfig::load_or_init() {
            Ok(g) => self.draft = g,
            Err(e) => self.message = Some((false, format!("Could not read config.toml: {e:#}"))),
        }
        self.dirty = false;
        self.providers.clear();
        self.models.clear();
        self.sync_rows(window, cx);
        self.build_selects(window, cx);
    }

    /// Make the input rows match the draft's providers and models.
    fn sync_rows(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.providers.retain(|r| self.draft.providers.contains_key(&r.name));
        let mut fetch = vec![];
        for (name, p) in &self.draft.providers {
            if self.providers.iter().any(|r| &r.name == name) {
                continue;
            }
            let url = cx.new(|cx| InputState::new(window, cx).placeholder("http://localhost:11434/v1"));
            url.update(cx, |s, cx| s.set_value(p.base_url.clone(), window, cx));
            let key_env = cx.new(|cx| InputState::new(window, cx).placeholder("Env var that holds the API key"));
            key_env.update(cx, |s, cx| s.set_value(p.api_key_env.clone(), window, cx));
            let max_concurrent = cx.new(|cx| InputState::new(window, cx).placeholder("no limit"));
            let n = p.max_concurrent.map(|n| n.to_string()).unwrap_or_default();
            max_concurrent.update(cx, |s, cx| s.set_value(n, window, cx));
            // Its models are listed by themselves: now, and whenever you finish editing the URL or key name.
            for input in [&url, &key_env] {
                let name = name.clone();
                self._subs.push(cx.subscribe_in(input, window, move |this, _, ev: &InputEvent, window, cx| {
                    if matches!(ev, InputEvent::Blur | InputEvent::PressEnter { .. }) {
                        this.refresh(name.clone(), window, cx);
                    }
                }));
            }
            self.providers.push(ProviderRow {
                name: name.clone(),
                url,
                key_env,
                max_concurrent,
                key_status: key_status(&p.api_key_env),
            });
            fetch.push(name.clone());
        }
        self.providers.sort_by(|a, b| a.name.cmp(&b.name));
        for name in fetch {
            self.refresh(name, window, cx);
        }

        self.models.retain(|r| self.draft.models.contains_key(&r.name));
        for (name, m) in &self.draft.models {
            if self.models.iter().any(|r| &r.name == name) {
                continue;
            }
            let max_tokens = cx.new(|cx| InputState::new(window, cx).placeholder("default"));
            let mx = m.max_tokens.map(|t| t.to_string()).unwrap_or_default();
            max_tokens.update(cx, |s, cx| s.set_value(mx, window, cx));
            let context = cx.new(|cx| InputState::new(window, cx).placeholder("auto"));
            let c = m.context_tokens.map(|c| c.to_string()).unwrap_or_default();
            context.update(cx, |s, cx| s.set_value(c, window, cx));
            self.models.push(ModelRow { name: name.clone(), max_tokens, context });
        }
        self.models.sort_by(|a, b| a.name.cmp(&b.name));
        self.role_rows.clear();
        for role in ROLES {
            let (ov_t, ov_p, ov_s) = match self.draft.roles.get(role.as_str()) {
                Some(RoleChoice::Full { temperature, top_p, seed, .. }) => (temperature, top_p, seed),
                _ => (&None, &None, &None),
            };
            let temperature = cx.new(|cx| InputState::new(window, cx).placeholder("default"));
            let t = ov_t.map(|t| t.to_string()).unwrap_or_default();
            temperature.update(cx, |s, cx| s.set_value(t, window, cx));
            let top_p = cx.new(|cx| InputState::new(window, cx).placeholder("default"));
            let p = ov_p.map(|t| t.to_string()).unwrap_or_default();
            top_p.update(cx, |s, cx| s.set_value(p, window, cx));
            let seed = cx.new(|cx| InputState::new(window, cx).placeholder("default"));
            let sd = ov_s.map(|t| t.to_string()).unwrap_or_default();
            seed.update(cx, |s, cx| s.set_value(sd, window, cx));
            self.role_rows.push(RoleRow { role: role.as_str().to_string(), temperature, top_p, seed });
        }
    }

    /// Copy what's typed in the inputs into the draft.
    pub(crate) fn read_inputs(&mut self, cx: &App) -> Result<(), String> {
        for r in &self.providers {
            let raw = r.max_concurrent.read(cx).value().trim().to_string();
            let max = if raw.is_empty() {
                None
            } else {
                match raw.parse::<u32>() {
                    Ok(n) if n > 0 => Some(n),
                    _ => return Err(format!("Max at once for {} must be a whole number above 0: {raw}", r.name)),
                }
            };
            if let Some(p) = self.draft.providers.get_mut(&r.name) {
                p.base_url = r.url.read(cx).value().trim().to_string();
                p.api_key_env = r.key_env.read(cx).value().trim().to_string();
                p.max_concurrent = max;
            }
        }
        // Cloned out first: the writers take &mut self.
        let role_rows = self.role_rows.clone();
        let models = self.models.clone();
        for r in &role_rows {
            self.write_role_sampling(r, cx)?;
        }
        for r in &models {
            self.write_model_facts(r, cx)?;
        }
        Ok(())
    }

    /// A role's sampling boxes into its `[roles]` entry: an empty box means
    /// "whatever the model gives", and an entry with nothing in it goes away.
    fn write_role_sampling(&mut self, r: &RoleRow, cx: &App) -> Result<(), String> {
        let raw = r.temperature.read(cx).value().trim().to_string();
        let t = if raw.is_empty() {
            None
        } else {
            Some(raw.parse::<f32>().map_err(|_| format!("Temperature for {} isn't a number: {raw}", r.role))?)
        };
        let raw = r.top_p.read(cx).value().trim().to_string();
        let p = if raw.is_empty() {
            None
        } else {
            Some(raw.parse::<f32>().map_err(|_| format!("top_p for {} isn't a number: {raw}", r.role))?)
        };
        let raw = r.seed.read(cx).value().trim().to_string();
        let sd = if raw.is_empty() {
            None
        } else {
            Some(raw.parse::<i64>().map_err(|_| format!("Seed for {} isn't a whole number: {raw}", r.role))?)
        };
        let model = self.draft.roles.get(&r.role).and_then(|c| c.model_name().map(str::to_string));
        if t.is_none() && p.is_none() && sd.is_none() && model.is_none() {
            self.draft.roles.remove(&r.role);
        } else {
            self.draft.roles.insert(r.role.clone(), RoleChoice::Full { model, temperature: t, top_p: p, seed: sd });
        }
        Ok(())
    }

    /// A model's max-tokens and context boxes.
    fn write_model_facts(&mut self, r: &ModelRow, cx: &App) -> Result<(), String> {
        let raw = r.max_tokens.read(cx).value().trim().replace(['_', ','], "");
        let mx = if raw.is_empty() {
            None
        } else {
            Some(raw.parse::<u32>().map_err(|_| format!("Max tokens for {} isn't a whole number: {raw}", r.name))?)
        };
        let raw = r.context.read(cx).value().trim().replace(['_', ','], "");
        let c = if raw.is_empty() {
            None
        } else {
            Some(
                raw.parse::<u32>()
                    .map_err(|_| format!("Context for {} isn't a whole number of tokens: {raw}", r.name))?,
            )
        };
        if let Some(m) = self.draft.models.get_mut(&r.name) {
            m.max_tokens = mx;
            m.context_tokens = c;
        }
        Ok(())
    }

    // -- dropdowns ----------------------------------------------------------

    fn choices(&self, with_default: bool) -> Vec<Choice> {
        let mut out = vec![];
        if with_default {
            out.push(Choice { value: String::new(), title: "Default: tier local".into() });
        }
        for (name, m) in &self.draft.models {
            let plain = format!("{}/{}", m.provider, m.model);
            let title = if *name == plain { plain } else { format!("{name} · {plain}") };
            out.push(Choice { value: format!("m:{name}"), title: title.into() });
        }
        for (provider, f) in &self.fetched {
            let Fetch::Done(ids) = f else { continue };
            for id in ids {
                let known = self.draft.models.values().any(|m| &m.provider == provider && &m.model == id);
                if !known {
                    out.push(Choice {
                        value: format!("f:{provider}\n{id}"),
                        title: format!("{provider}/{id}  · new").into(),
                    });
                }
            }
        }
        out
    }

    fn choices_for(&self, target: &Target) -> Vec<Choice> {
        match target {
            Target::Role(_) => self.choices(true),
            Target::Tier(_) => self.choices(false),
            Target::Images => {
                self.image_choices().into_iter().map(|(value, title)| Choice { value, title: title.into() }).collect()
            }
        }
    }

    fn current(&self, target: &Target) -> String {
        let model = match target {
            Target::Role(r) => self.draft.roles.get(r.as_str()).and_then(|c| c.model_name()),
            Target::Tier(t) => self.draft.tiers.get(t).map(String::as_str),
            Target::Images => return self.current_image_model(),
        };
        model.map(|m| format!("m:{m}")).unwrap_or_default()
    }

    fn build_selects(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.selects.clear();
        self._subs.clear();
        self.check_batching();
        let mut targets: Vec<Target> = ROLES.iter().map(|r| Target::Role(*r)).collect();
        targets.extend(self.draft.tiers.keys().map(|t| Target::Tier(t.clone())));
        targets.push(Target::Images);
        for target in targets {
            let items = SearchableVec::new(self.choices_for(&target));
            let current = self.current(&target);
            let state = cx.new(|cx| {
                let mut s = SelectState::new(items, None, window, cx).searchable(true);
                s.set_selected_value(&current, window, cx);
                s
            });
            let t = target.clone();
            self._subs.push(cx.subscribe_in(&state, window, move |this, _, ev: &SelectEvent<_>, window, cx| {
                let SelectEvent::Confirm(value) = ev;
                this.pick(t.clone(), value.clone(), window, cx);
            }));
            self.selects.push((target, state));
        }
    }

    /// Refresh every dropdown's items (after a fetch or a new model).
    fn refresh_selects(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.check_batching();
        for (target, state) in &self.selects {
            let items = SearchableVec::new(self.choices_for(target));
            let current = self.current(target);
            state.update(cx, |s, cx| {
                s.set_items(items, window, cx);
                s.set_selected_value(&current, window, cx);
            });
        }
    }

    fn pick(&mut self, target: Target, value: Option<String>, window: &mut Window, cx: &mut Context<Self>) {
        if matches!(target, Target::Images) {
            self.pick_image_model(value.as_deref().unwrap_or(""));
            self.dirty = true;
            self.message = None;
            cx.notify();
            return;
        }
        let model = match value.as_deref() {
            None | Some("") => None,
            Some(v) => self.register(v),
        };
        match (&target, model) {
            // Picking a model keeps whatever sampling the role already had.
            (Target::Role(r), Some(m)) => {
                let (temperature, top_p, seed) = match self.draft.roles.remove(r.as_str()) {
                    Some(RoleChoice::Full { temperature, top_p, seed, .. }) => (temperature, top_p, seed),
                    _ => (None, None, None),
                };
                self.draft
                    .roles
                    .insert(r.as_str().to_string(), RoleChoice::Full { model: Some(m), temperature, top_p, seed });
            }
            (Target::Role(r), None) => {
                // Clearing the model keeps the sampling; clearing both drops the entry.
                let (temperature, top_p, seed) = match self.draft.roles.get(r.as_str()) {
                    Some(RoleChoice::Full { temperature, top_p, seed, .. }) => (*temperature, *top_p, *seed),
                    _ => (None, None, None),
                };
                if temperature.is_some() || top_p.is_some() || seed.is_some() {
                    self.draft
                        .roles
                        .insert(r.as_str().to_string(), RoleChoice::Full { model: None, temperature, top_p, seed });
                } else {
                    self.draft.roles.remove(r.as_str());
                }
            }
            (Target::Tier(t), Some(m)) => {
                self.draft.tiers.insert(t.clone(), m);
            }
            // A tier always needs a model; ignore clearing it.
            (Target::Tier(_), None) | (Target::Images, _) => {}
        }
        self.dirty = true;
        self.message = None;
        self.sync_rows(window, cx);
        self.refresh_selects(window, cx);
        cx.notify();
    }

    /// The model name for a dropdown value, adding fetched models to the draft.
    fn register(&mut self, value: &str) -> Option<String> {
        if let Some(name) = value.strip_prefix("m:") {
            return Some(name.to_string());
        }
        let (provider, id) = value.strip_prefix("f:")?.split_once('\n')?;
        let name = format!("{provider}/{id}");
        self.draft.models.entry(name.clone()).or_insert(ModelConfig {
            provider: provider.to_string(),
            model: id.to_string(),
            vision: None,
            context_tokens: None,
            max_tokens: None,
            extra_body: BTreeMap::new(),
            price: None,
        });
        Some(name)
    }

    // -- providers ----------------------------------------------------------

    /// Ask a provider for its model list, in the background.
    fn refresh(&mut self, provider: String, window: &mut Window, cx: &mut Context<Self>) {
        if let Err(e) = self.read_inputs(cx) {
            self.message = Some((false, e));
        }
        let Some(p) = self.draft.providers.get(&provider).cloned() else { return };
        let status = key_status(&p.api_key_env);
        if let Some(r) = self.providers.iter_mut().find(|r| r.name == provider) {
            r.key_status = status.clone();
        }
        if status == KeyStatus::Missing {
            let msg = format!("env var {} is not set", p.api_key_env);
            self.fetched.insert(provider, Fetch::Failed(msg));
            cx.notify();
            return;
        }
        let key = if p.api_key_env.is_empty() { None } else { read_env(&p.api_key_env) };
        self.fetched.insert(provider.clone(), Fetch::Loading);
        cx.notify();
        cx.spawn_in(window, async move |this, cx| {
            let result = cx
                .background_executor()
                .spawn(async move {
                    let images = list_image_models(&p.base_url, key.as_deref()).unwrap_or_default();
                    (list_models(&p.base_url, key.as_deref()).map_err(|e| format!("{e:#}")), images)
                })
                .await;
            this.update_in(cx, |v, window, cx| {
                let (result, images) = result;
                v.image_models.insert(provider.clone(), images);
                v.fetched.insert(
                    provider,
                    match result {
                        Ok(ids) => Fetch::Done(ids),
                        Err(e) => Fetch::Failed(e),
                    },
                );
                v.refresh_selects(window, cx);
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    fn add_provider(&mut self, preset: usize, window: &mut Window, cx: &mut Context<Self>) {
        let (base, url, key) = PRESETS[preset];
        let mut name = base.to_string();
        let mut n = 2;
        while self.draft.providers.contains_key(&name) {
            name = format!("{base}-{n}");
            n += 1;
        }
        self.draft.providers.insert(
            name.clone(),
            ProviderConfig { base_url: url.into(), api_key_env: key.into(), max_concurrent: None },
        );
        self.dirty = true;
        self.sync_rows(window, cx);
        self.refresh(name, window, cx);
    }

    fn remove_provider(&mut self, name: &str, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(m) = self.draft.models.iter().find(|(_, m)| m.provider == name).map(|(n, _)| n) {
            self.message = Some((false, format!("Model {m} uses {name}. Remove that model first.")));
        } else if self.draft.assets.image_provider == name {
            self.message = Some((false, format!("The image model uses {name}. Pick another image model first.")));
        } else {
            self.image_models.remove(name);
            self.draft.providers.remove(name);
            self.fetched.remove(name);
            self.dirty = true;
            self.sync_rows(window, cx);
            self.refresh_selects(window, cx);
        }
        cx.notify();
    }

    fn remove_model(&mut self, name: &str, window: &mut Window, cx: &mut Context<Self>) {
        let used = self
            .draft
            .roles
            .values()
            .filter_map(|c| c.model_name())
            .chain(self.draft.tiers.values().map(String::as_str))
            .any(|m| m == name);
        if used {
            self.message = Some((false, format!("{name} is picked for a role or tier; pick another first.")));
        } else {
            self.draft.models.remove(name);
            self.dirty = true;
            self.sync_rows(window, cx);
            self.refresh_selects(window, cx);
        }
        cx.notify();
    }

    fn cycle_vision(&mut self, name: &str, cx: &mut Context<Self>) {
        if let Some(m) = self.draft.models.get_mut(name) {
            m.vision = match m.vision {
                None => Some(true),
                Some(true) => Some(false),
                Some(false) => None,
            };
            self.dirty = true;
        }
        cx.notify();
    }

    // -- appearance ---------------------------------------------------------

    /// Light, dark or the OS's choice. Saved and applied at once.
    fn render_appearance(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let t = cx.theme().clone();
        let current = self.draft.appearance.theme;
        let mut buttons = h_flex().gap_1();
        for choice in ThemeChoice::ALL {
            buttons = buttons.child(
                Button::new(SharedString::from(format!("theme-{}", choice.label())))
                    .small()
                    .label(choice.label())
                    .when(choice == current, |b| b.primary())
                    .when(choice != current, |b| b.ghost())
                    .on_click(cx.listener(move |this, _, window, cx| {
                        let saved = GlobalConfig::load_or_init().and_then(|mut g| {
                            g.appearance.theme = choice;
                            g.save()
                        });
                        match saved {
                            Ok(()) => this.draft.appearance.theme = choice,
                            Err(e) => this.message = Some((false, format!("Could not save: {e:#}"))),
                        }
                        crate::theme::apply(choice, window, cx);
                        cx.notify();
                    })),
            );
        }
        section("Theme", &t).child(buttons)
    }

    // -- updates ------------------------------------------------------------

    /// Save one `[updates]` switch at once (no Save needed); the draft follows.
    fn set_update_flag(&mut self, f: impl FnOnce(&mut UpdateConfig), cx: &mut Context<Self>) {
        let saved = GlobalConfig::load_or_init().and_then(|mut g| {
            f(&mut g.updates);
            g.save().map(|()| g.updates)
        });
        match saved {
            Ok(u) => self.draft.updates = u,
            Err(e) => self.message = Some((false, format!("Could not save: {e:#}"))),
        }
        cx.notify();
    }

    fn render_updates(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let t = cx.theme().clone();
        let (status, last_check, pending) = {
            let u = self.updater.read(cx);
            (u.status.clone(), u.state.last_check, u.restart_pending)
        };
        let up = self.updater.clone();
        let act = move |f: fn(&mut Updater, &mut Context<Updater>)| {
            let up = up.clone();
            move |_: &ClickEvent, _: &mut Window, cx: &mut App| up.update(cx, f)
        };
        let notes_link = |url: String| {
            Button::new("update-notes-link")
                .small()
                .ghost()
                .label("Release notes")
                .on_click(move |_, _, cx| cx.open_url(&url))
        };
        let notes = |r: &dibber_core::update::Release| {
            div()
                .id("update-notes")
                .max_h(px(260.))
                .overflow_y_scroll()
                .p_2()
                .rounded_md()
                .bg(t.background)
                .t_secondary()
                .child(TextView::markdown("update-notes-md", r.notes.clone()))
        };
        let check_button = |label: &'static str| {
            Button::new("update-check").small().label(label).on_click(act(|u, cx| u.check(true, cx)))
        };
        let muted = |s: String| div().t_secondary().text_color(t.muted_foreground).child(s);

        let mut body = v_flex().gap_2();
        body = match &status {
            Status::Idle => body.child(h_flex().gap_2().child(check_button("Check for updates"))),
            Status::Checking => body.child(muted("Checking for a new version…".into())),
            Status::UpToDate => body.child(
                h_flex()
                    .gap_2()
                    .items_center()
                    .child(div().t_secondary().text_color(t.success).child("You're on the latest version."))
                    .child(check_button("Check again")),
            ),
            Status::Available(r) => body
                .child(
                    h_flex()
                        .gap_2()
                        .items_center()
                        .child(
                            div()
                                .t_secondary()
                                .font_weight(FontWeight::BOLD)
                                .child(format!("Dibber {} is available", r.version)),
                        )
                        .when(r.prerelease || !r.version.pre.is_empty(), |d| {
                            d.child(Tag::warning().small().child("pre-release"))
                        })
                        .child(
                            Button::new("update-go")
                                .small()
                                .primary()
                                .label("Update")
                                .on_click(act(|u, cx| u.download(cx))),
                        )
                        .child(notes_link(r.url.clone())),
                )
                .child(notes(r)),
            Status::Downloading { release, done, total } => body
                .child(muted(format!(
                    "Downloading Dibber {}: {}",
                    release.version,
                    updater::progress_text(*done, *total)
                )))
                .child(Progress::new("update-progress").value(if *total == 0 {
                    0.
                } else {
                    *done as f32 * 100. / *total as f32
                })),
            Status::Ready { release, .. } if pending => body.child(
                h_flex()
                    .gap_2()
                    .items_center()
                    .child(muted(format!(
                        "Dibber {} restarts as soon as the agents finish their current work.",
                        release.version
                    )))
                    .child(
                        Button::new("update-cancel")
                            .small()
                            .ghost()
                            .label("Not now")
                            .on_click(act(|u, cx| u.cancel_restart(cx))),
                    ),
            ),
            Status::Ready { release, .. } => body
                .child(
                    h_flex()
                        .gap_2()
                        .items_center()
                        .child(
                            div()
                                .t_secondary()
                                .child(format!("Dibber {} is downloaded and verified.", release.version)),
                        )
                        .child(
                            Button::new("update-restart")
                                .small()
                                .primary()
                                .label("Restart to update")
                                .tooltip("Waits for running agents to finish")
                                .on_click(act(|u, cx| u.request_restart(cx))),
                        )
                        .child(notes_link(release.url.clone())),
                )
                .child(notes(release)),
            Status::Installing => body.child(muted("Installing and restarting…".into())),
            Status::Failed { release, error } => {
                let row = h_flex().gap_2().items_center();
                let row = match release {
                    Some(r) => row
                        .child(
                            Button::new("update-retry")
                                .small()
                                .label("Try again")
                                .on_click(act(|u, cx| u.download(cx))),
                        )
                        .child(notes_link(r.url.clone())),
                    None => row.child(check_button("Check again")),
                };
                body.child(div().t_secondary().text_color(t.danger).child(error.clone())).child(row)
            }
        };

        let cfg = &self.draft.updates;
        let last = last_check
            .map(|at| format!("Last checked {}.", at.with_timezone(&chrono::Local).format("%b %-d, %H:%M")))
            .unwrap_or_else(|| "Not checked yet.".into());
        section("Updates", &t)
            .child(
                h_flex()
                    .gap_2()
                    .items_center()
                    .child(div().t_secondary().child(format!("Version {}", dibber_core::update::version())))
                    .child(div().t_tertiary().text_color(t.muted_foreground).child(dibber_core::update::build_line()))
                    .child(div().t_tertiary().text_color(t.muted_foreground).child(last)),
            )
            .child(body)
            .child(
                Switch::new("update-auto")
                    .small()
                    .checked(cfg.check)
                    .label("Check for new versions at startup and once a day")
                    .on_click(cx.listener(|this, on: &bool, _, cx| {
                        let on = *on;
                        this.set_update_flag(move |u| u.check = on, cx)
                    })),
            )
            .child(
                Switch::new("update-pre")
                    .small()
                    .checked(cfg.prereleases)
                    .label("Include pre-releases and release candidates")
                    .on_click(cx.listener(|this, on: &bool, _, cx| {
                        let on = *on;
                        this.set_update_flag(move |u| u.prereleases = on, cx)
                    })),
            )
    }

    // -- save ---------------------------------------------------------------

    fn save(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if let Err(e) = self.read_inputs(cx) {
            self.message = Some((false, e));
            cx.notify();
            return;
        }
        let problems = self.draft.validate();
        if !problems.is_empty() {
            self.message = Some((false, problems.join("; ")));
            cx.notify();
            return;
        }
        // The project list is also edited by the sidebar: keep what's on disk.
        let mut g = self.draft.clone();
        if let Ok(disk) = GlobalConfig::load_or_init() {
            g.projects = disk.projects;
        }
        match g.save() {
            Ok(()) => {
                self.draft = g;
                self.dirty = false;
                self.message = Some((true, "Saved. The next agent run uses the new models.".into()));
                for r in &mut self.providers {
                    if let Some(p) = self.draft.providers.get(&r.name) {
                        r.key_status = key_status(&p.api_key_env);
                    }
                }
                self.refresh_selects(window, cx);
                cx.emit(SettingsSaved);
            }
            Err(e) => self.message = Some((false, format!("Could not save: {e:#}"))),
        }
        cx.notify();
    }

    fn set_parallel(&mut self, n: usize, cx: &mut Context<Self>) {
        let Some((path, _)) = &self.project else { return };
        let path = path.clone();
        match ProjectConfig::set_number(&path, "max_parallel", n as i64) {
            Ok(()) => {
                self.set_project(Some(path));
                self.message = Some((true, format!("Up to {n} agents now work on this project at once.")));
                cx.emit(SettingsSaved);
            }
            Err(e) => self.message = Some((false, format!("Could not edit project.toml: {e:#}"))),
        }
        cx.notify();
    }

    /// Set one `[table] key` in this project's project.toml and reload.
    fn set_project_value(
        &mut self,
        table: &'static str,
        key: &'static str,
        value: TomlValue,
        done: String,
        cx: &mut Context<Self>,
    ) {
        let Some((path, _)) = &self.project else { return };
        let path = path.clone();
        match ProjectConfig::set_in_table(&path, table, key, value) {
            Ok(()) => {
                self.set_project(Some(path));
                self.message = Some((true, done));
                cx.emit(SettingsSaved);
            }
            Err(e) => self.message = Some((false, format!("Could not edit project.toml: {e:#}"))),
        }
        cx.notify();
    }

    /// The autonomy dial and the red-green proof: when work waits for you.
    fn render_autonomy(&self, cx: &mut Context<Self>) -> Option<impl IntoElement> {
        let t = cx.theme().clone();
        let (_, project) = self.project.as_ref()?;
        let gate_row = |label: &'static str, key: &'static str, current: Gate, cx: &mut Context<Self>| {
            let mut buttons = h_flex().gap_1();
            for g in Gate::ALL {
                let tip = match g {
                    Gate::Always => "Always wait for you",
                    Gate::Risky => "Wait for you only when something about it is risky",
                    Gate::Never => "Never wait. The agents' approval is enough",
                };
                buttons = buttons.child(
                    Button::new(SharedString::from(format!("{key}-{}", g.as_str())))
                        .small()
                        .label(g.as_str())
                        .tooltip(tip)
                        .when(g == current, |b| b.primary())
                        .when(g != current, |b| b.ghost())
                        .on_click(cx.listener(move |this, _, _, cx| {
                            let done = format!("{label}: {} from now on.", g.as_str());
                            this.set_project_value("autonomy", key, g.as_str().into(), done, cx)
                        })),
                );
            }
            h_flex().gap_2().items_center().child(div().w(px(LABEL_W)).t_secondary().child(label)).child(buttons)
        };
        // A number is picked from a few steps (plus the current value, if it's
        // something else); each tooltip says what 0 means.
        let number_row = |label: &'static str,
                          key: &'static str,
                          current: u32,
                          steps: [u32; 4],
                          tip: &'static str,
                          cx: &mut Context<Self>| {
            let mut steps = steps.to_vec();
            if !steps.contains(&current) {
                steps.push(current);
                steps.sort();
            }
            let mut buttons = h_flex().gap_1();
            for n in steps {
                buttons = buttons.child(
                    Button::new(SharedString::from(format!("{key}-{n}")))
                        .small()
                        .label(n.to_string())
                        .tooltip(tip)
                        .when(n == current, |b| b.primary())
                        .when(n != current, |b| b.ghost())
                        .on_click(cx.listener(move |this, _, _, cx| {
                            let done = format!("{label}: {n} from now on.");
                            this.set_project_value("autonomy", key, i64::from(n).into(), done, cx)
                        })),
                );
            }
            h_flex().gap_2().items_center().child(div().w(px(LABEL_W)).t_secondary().child(label)).child(buttons)
        };
        let red_green = project.tdd.red_green;
        Some(
            section("When work waits for you", &t)
                .child(gate_row("Spec review", "spec_review", project.autonomy.spec_review, cx))
                .child(gate_row("Merge review", "merge_review", project.autonomy.merge_review, cx))
                .child({
                    let current = project.autonomy.max_size;
                    let mut buttons = h_flex().gap_1();
                    for (size, name) in [(Size::XS, "XS"), (Size::S, "S"), (Size::M, "M"), (Size::L, "L")] {
                        buttons = buttons.child(
                            Button::new(SharedString::from(format!("max_size-{name}")))
                                .small()
                                .label(name)
                                .tooltip("Bigger tickets always wait for you")
                                .when(size == current, |b| b.primary())
                                .when(size != current, |b| b.ghost())
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    let done = format!("Max size: {name} from now on.");
                                    this.set_project_value("autonomy", "max_size", name.into(), done, cx)
                                })),
                        );
                    }
                    h_flex()
                        .gap_2()
                        .items_center()
                        .child(div().w(px(LABEL_W)).t_secondary().child("Max size"))
                        .child(buttons)
                })
                .child(number_row(
                    "Trust after",
                    "trust_after",
                    project.autonomy.trust_after,
                    [0, 5, 10, 20],
                    "Approvals in a row before Dibber offers to loosen a gate. 0 never offers",
                    cx,
                ))
                .child(number_row(
                    "Spot check 1 in",
                    "audit_one_in",
                    project.autonomy.audit_one_in,
                    [0, 3, 5, 10],
                    "While a gate approves for you, one item in this many still waits for you. 0 turns this off",
                    cx,
                ))
                .child(number_row(
                    "Max diff lines",
                    "max_diff_lines",
                    project.autonomy.max_diff_lines,
                    [0, 200, 400, 800],
                    "Bigger changes wait for you. 0 means no limit",
                    cx,
                ))
                .child(
                    h_flex()
                        .gap_2()
                        .items_center()
                        .child(div().w(px(LABEL_W)).t_secondary().child("Red-green proof"))
                        .child(
                            Button::new("red-green")
                                .small()
                                .label(if red_green { "on" } else { "off" })
                                .when(red_green, |b| b.primary())
                                .when(!red_green, |b| b.ghost())
                                .tooltip("Check that the new tests fail on the old code")
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    let done = format!("Red-green proof {}.", if red_green { "off" } else { "on" });
                                    this.set_project_value("tdd", "red_green", (!red_green).into(), done, cx)
                                })),
                        ),
                ),
        )
    }

    fn render_project(&self, cx: &mut Context<Self>) -> Option<impl IntoElement> {
        let t = cx.theme().clone();
        let (repo, project) = self.project.as_ref()?;
        let repo = repo.clone();
        let current = project.max_parallel;
        let mut buttons = h_flex().gap_1();
        for n in 1..=4usize {
            buttons = buttons.child(
                Button::new(SharedString::from(format!("parallel-{n}")))
                    .small()
                    .label(n.to_string())
                    .when(n == current, |b| b.primary())
                    .when(n != current, |b| b.ghost())
                    .on_click(cx.listener(move |this, _, _, cx| this.set_parallel(n, cx))),
            );
        }
        let warnings = project.parallel_warnings();
        Some(
            section("Agents", &t)
                .child(
                    h_flex()
                        .gap(px(space::M))
                        .items_center()
                        .child(div().t_label().child("Agents at once"))
                        .child(buttons),
                )
                .children(warnings.into_iter().map(|w| div().t_tertiary().text_color(t.warning).child(w)))
                .child(
                    h_flex()
                        .gap_2()
                        .child(
                            Button::new("settings-ceremonies")
                                .small()
                                .label("Ceremonies")
                                .tooltip("Scheduled agents that tidy the backlog")
                                .on_click(cx.listener(|_, _, _, cx| cx.emit(OpenCeremonies))),
                        )
                        .child(
                            // `.dibber/product.md` in your own editor (made from the template if missing).
                            Button::new("settings-product-goals")
                                .small()
                                .label("Product goals")
                                .tooltip(
                                    "Open .dibber/product.md in your editor. Agents read it before proposing work.",
                                )
                                .on_click(move |_, _, cx| match dibber_core::product::ensure(&repo) {
                                    Ok(path) => cx.open_with_system(&path),
                                    Err(e) => eprintln!("couldn't open product.md: {e:#}"),
                                }),
                        ),
                )
                .child(self.render_ledger(cx)),
        )
    }

    /// The project's assumptions: the one-way ones that wait for you, each
    /// with Confirm and Reject. Reversible ones are only noted; they and the
    /// reviewed ones fold away.
    fn render_ledger(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let t = cx.theme().clone();
        let open: Vec<&assumptions::Entry> =
            self.ledger.iter().filter(|e| e.status == assumptions::Status::Open).collect();
        let reviewed = self.ledger.len() - open.len();
        let mut list = v_flex().gap(px(space::S)).pt(px(space::M)).child(
            h_flex().gap(px(space::S)).child(div().t_strong().child("Assumptions")).child(
                div().t_secondary().text_color(t.muted_foreground).child(if open.is_empty() {
                    "Nothing left to review".to_string()
                } else {
                    format!("{} to review", open.len())
                }),
            ),
        );
        let shown = self.ledger.iter().filter(|e| e.status == assumptions::Status::Open || self.show_reviewed);
        for e in shown {
            let is_open = e.status == assumptions::Status::Open;
            let state = match e.status {
                assumptions::Status::Open => None,
                assumptions::Status::Noted => Some("Noted".to_string()),
                assumptions::Status::Confirmed => Some("Confirmed".to_string()),
                assumptions::Status::Rejected if e.follow_up.is_empty() => Some("Rejected".into()),
                assumptions::Status::Rejected => Some(format!("Rejected, follow-up {}", e.follow_up)),
            };
            let button = |label: &'static str, confirm: bool, cx: &mut Context<Self>| {
                let id = e.id.clone();
                let b = Button::new(SharedString::from(format!("ledger-{}-{label}", e.id))).small().label(label);
                let b = if confirm { b.ghost() } else { b.ghost().danger() };
                b.on_click(cx.listener(move |this, _, _, cx| this.review_assumption(id.clone(), confirm, cx)))
            };
            let about = [Some(e.ticket.clone()), e.one_way.then(|| "One-way".to_string()), state]
                .into_iter()
                .flatten()
                .collect::<Vec<_>>()
                .join(" · ");
            list = list.child(
                h_flex()
                    .w_full()
                    .gap(px(space::M))
                    .py(px(space::XS))
                    .items_start()
                    .child(
                        v_flex()
                            .flex_1()
                            .min_w_0()
                            .gap(px(space::HAIR))
                            .child(
                                div()
                                    .t_label()
                                    .when(!is_open, |d| d.text_color(t.muted_foreground))
                                    .child(e.text.clone()),
                            )
                            .child(
                                div()
                                    .t_tertiary()
                                    .text_color(if e.one_way && is_open { t.warning } else { t.muted_foreground })
                                    .child(about),
                            ),
                    )
                    .when(is_open, |d| d.child(button("Confirm", true, cx)).child(button("Reject", false, cx))),
            );
        }
        if reviewed > 0 {
            let label = if self.show_reviewed {
                "Hide the rest".to_string()
            } else {
                format!("Show {reviewed} noted or reviewed")
            };
            list =
                list.child(h_flex().child(Button::new("ledger-show-reviewed").small().ghost().label(label).on_click(
                    cx.listener(|this, _, _, cx| {
                        this.show_reviewed = !this.show_reviewed;
                        cx.notify();
                    }),
                )));
        }
        list
    }

    fn use_global(&mut self, roles: Vec<String>, cx: &mut Context<Self>) {
        let Some((path, _)) = &self.project else { return };
        let path = path.clone();
        let names: Vec<&str> = roles.iter().map(String::as_str).collect();
        match ProjectConfig::remove_role_overrides(&path, &names) {
            Ok(()) => {
                self.set_project(Some(path));
                self.message = Some((true, "Project now uses the global model for those roles.".into()));
                cx.emit(SettingsSaved);
            }
            Err(e) => self.message = Some((false, format!("Could not edit project.toml: {e:#}"))),
        }
        cx.notify();
    }

    // -- render -------------------------------------------------------------

    pub(crate) fn image_select(&self) -> Option<ModelSelect> {
        self.select_for(&Target::Images)
    }

    fn select_for(&self, target: &Target) -> Option<ModelSelect> {
        self.selects.iter().find(|(t, _)| same(t, target)).map(|(_, s)| s.clone())
    }

    fn render_providers(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let t = cx.theme().clone();
        let mut rows = v_flex().gap_2();
        for r in &self.providers {
            let name = r.name.clone();
            let status = match &r.key_status {
                KeyStatus::NotNeeded => Tag::secondary().small().child("no key"),
                KeyStatus::Found => Tag::success().small().child("key found"),
                KeyStatus::Missing => Tag::danger().small().child("key env var not set"),
            };
            let fetch = match self.fetched.get(&name) {
                None => div(),
                Some(Fetch::Loading) => div().text_color(t.muted_foreground).child("loading…"),
                Some(Fetch::Done(ids)) => div().text_color(t.muted_foreground).child(format!("{} models", ids.len())),
                Some(Fetch::Failed(e)) => div().text_color(t.danger).child(e.clone()),
            };
            let n2 = name.clone();
            rows = rows.child(
                v_flex()
                    .gap_1()
                    .p_2()
                    .rounded_md()
                    .border_1()
                    .border_color(t.border)
                    .child(
                        h_flex()
                            .gap_2()
                            .child(div().w(px(110.)).font_weight(FontWeight::BOLD).child(name.clone()))
                            .child(div().flex_1().child(Input::new(&r.url).small()))
                            .child(div().w(px(220.)).child(Input::new(&r.key_env).small()))
                            .child(div().t_tertiary().child("max at once"))
                            .child(div().w(px(70.)).child(Input::new(&r.max_concurrent).small()))
                            .child(status)
                            .child(
                                Button::new(SharedString::from(format!("rm-provider-{name}")))
                                    .small()
                                    .ghost()
                                    .label("Remove")
                                    .on_click(
                                        cx.listener(move |this, _, window, cx| this.remove_provider(&n2, window, cx)),
                                    ),
                            ),
                    )
                    .child(div().pl(px(118.)).t_tertiary().child(fetch)),
            );
        }
        let mut presets = h_flex().gap_1().child(div().t_tertiary().text_color(t.muted_foreground).child("Add:"));
        for (i, (name, _, _)) in PRESETS.iter().enumerate() {
            presets = presets.child(
                Button::new(SharedString::from(format!("preset-{name}")))
                    .xsmall()
                    .ghost()
                    .label(*name)
                    .on_click(cx.listener(move |this, _, window, cx| this.add_provider(i, window, cx))),
            );
        }
        section("Providers", &t).child(rows).child(presets)
    }

    fn render_roles(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let t = cx.theme().clone();
        let project = self.project.as_ref().map(|(_, p)| p);
        let mut rows = v_flex().gap_2();
        let mut overridden = vec![];
        for role in ROLES {
            let Some(select) = self.select_for(&Target::Role(*role)) else { continue };
            let pinned = project.and_then(|p| p.role_tier(*role)).map(str::to_string);
            let mut row = h_flex()
                .gap_2()
                .items_center()
                .child(div().w(px(220.)).font_weight(FontWeight::BOLD).child(role.as_str()))
                .child(
                    div()
                        .w(px(320.))
                        .child(Select::new(&select).small().menu_max_h(px(360.)).placeholder("Default: tier local")),
                );
            if let Some(rr) = self.role_rows.iter().find(|rr| rr.role == role.as_str()) {
                row = row
                    .child(div().t_tertiary().child("temp"))
                    .child(div().w(px(60.)).child(Input::new(&rr.temperature).small()))
                    .child(div().t_tertiary().child("top_p"))
                    .child(div().w(px(60.)).child(Input::new(&rr.top_p).small()))
                    .child(div().t_tertiary().child("seed"))
                    .child(div().w(px(60.)).child(Input::new(&rr.seed).small()));
            }
            if let Some(tier) = pinned {
                overridden.push(role.as_str().to_string());
                let model = project.and_then(|p| p.tiers.get(&tier)).or_else(|| self.draft.tiers.get(&tier));
                let label = match model {
                    Some(m) => format!("This project uses tier {tier}: {m}"),
                    None => format!("This project uses tier {tier}"),
                };
                let r = role.as_str().to_string();
                row = row.child(Tag::warning().small().child(label)).child(
                    Button::new(SharedString::from(format!("use-global-{r}")))
                        .xsmall()
                        .label("Use global")
                        .on_click(cx.listener(move |this, _, _, cx| this.use_global(vec![r.clone()], cx))),
                );
            }
            rows = rows.child(row);
        }
        let mut s = section("Models per role", &t).child(rows);
        if overridden.len() > 1 {
            s = s.child(
                h_flex().child(
                    Button::new("use-global-all")
                        .small()
                        .label("Use global models for all roles in this project")
                        .on_click(cx.listener(move |this, _, _, cx| this.use_global(overridden.clone(), cx))),
                ),
            );
        }
        s
    }

    fn render_tiers(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let t = cx.theme().clone();
        let mut rows = v_flex().gap_2();
        for tier in self.draft.tiers.keys() {
            let Some(select) = self.select_for(&Target::Tier(tier.clone())) else { continue };
            rows = rows.child(
                h_flex()
                    .gap_2()
                    .child(div().w(px(220.)).font_weight(FontWeight::BOLD).child(tier.clone()))
                    .child(div().w(px(420.)).child(Select::new(&select).small().menu_max_h(px(360.)))),
            );
        }
        section("Tiers", &t).child(rows)
    }

    fn render_models(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let t = cx.theme().clone();
        let toggle = Button::new("toggle-models")
            .xsmall()
            .ghost()
            .label(if self.show_models { "Hide" } else { "Show" })
            .on_click(cx.listener(|this, _, _, cx| {
                this.show_models = !this.show_models;
                cx.notify();
            }));
        let mut s =
            section("Configured models", &t).child(h_flex().child(toggle).child(
                div().t_tertiary().text_color(t.muted_foreground).child(format!("{} models", self.models.len())),
            ));
        if !self.show_models {
            return s;
        }
        for r in &self.models {
            let Some(m) = self.draft.models.get(&r.name) else { continue };
            let vision = match m.vision {
                None => "vision: auto",
                Some(true) => "vision: on",
                Some(false) => "vision: off",
            };
            let (n1, n2) = (r.name.clone(), r.name.clone());
            s = s.child(
                h_flex()
                    .gap_2()
                    .items_center()
                    .child(div().w(px(200.)).child(r.name.clone()))
                    .child(
                        div()
                            .w(px(320.))
                            .t_tertiary()
                            .text_color(t.muted_foreground)
                            .child(format!("{} / {}", m.provider, m.model)),
                    )
                    .child(div().t_tertiary().child("max"))
                    .child(div().w(px(60.)).child(Input::new(&r.max_tokens).small()))
                    .child(div().t_tertiary().child("context"))
                    .child(div().w(px(75.)).child(Input::new(&r.context).small()))
                    .child(div().flex_1())
                    .child(
                        Button::new(SharedString::from(format!("vision-{}", r.name)))
                            .xsmall()
                            .label(vision)
                            .on_click(cx.listener(move |this, _, _, cx| this.cycle_vision(&n1, cx))),
                    )
                    .child(
                        Button::new(SharedString::from(format!("rm-model-{}", r.name)))
                            .xsmall()
                            .ghost()
                            .label("Remove")
                            .on_click(cx.listener(move |this, _, window, cx| this.remove_model(&n2, window, cx))),
                    ),
            );
        }
        s
    }
}

/// The width of a row label on a settings page, so controls line up.
const LABEL_W: f32 = 120.;

/// The Settings pages, listed on the left.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Page {
    Project,
    Models,
    GitHub,
    Appearance,
    Updates,
}

impl Page {
    const ALL: [Page; 5] = [Page::Project, Page::Models, Page::GitHub, Page::Appearance, Page::Updates];

    fn label(self) -> &'static str {
        match self {
            Page::Project => "This project",
            Page::Models => "Models",
            Page::GitHub => "GitHub",
            Page::Appearance => "Appearance",
            Page::Updates => "Updates",
        }
    }
}

/// A titled settings section: a heading with a rule above it, after
/// Linear's settings pages.
pub(crate) fn section(title: &str, t: &gpui_kit::component::Theme) -> Div {
    v_flex()
        .gap(px(space::S))
        .pt(px(space::L))
        .pb(px(space::XL))
        .border_t_1()
        .border_color(t.border)
        .child(div().pb(px(space::XS)).t_heading().child(title.to_string()))
}

fn same(a: &Target, b: &Target) -> bool {
    match (a, b) {
        (Target::Role(x), Target::Role(y)) => x == y,
        (Target::Tier(x), Target::Tier(y)) => x == y,
        (Target::Images, Target::Images) => true,
        _ => false,
    }
}

fn key_status(env: &str) -> KeyStatus {
    if env.trim().is_empty() {
        KeyStatus::NotNeeded
    } else if read_env(env.trim()).is_some() {
        KeyStatus::Found
    } else {
        KeyStatus::Missing
    }
}

impl Render for SettingsView {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let t = cx.theme().clone();
        let header = h_flex()
            .gap(px(space::S))
            .pb(px(space::L))
            .child(
                div().t_title().child(match (self.page, &self.project) {
                    (Page::Project, Some((repo, _))) => self
                        .draft
                        .projects
                        .iter()
                        .find(|p| p.path == *repo)
                        .map_or_else(|| "This project".to_string(), |p| p.name.clone()),
                    (page, _) => page.label().to_string(),
                }),
            )
            .child(div().flex_1())
            .when(self.dirty, |d| d.child(div().t_secondary().text_color(t.warning).child("Unsaved changes")))
            // GitHub, Appearance and Updates save each change at once.
            .when(matches!(self.page, Page::Project | Page::Models) || self.dirty, |d| {
                d.child(Button::new("settings-discard").small().ghost().label("Discard").on_click(cx.listener(
                    |this, _, window, cx| {
                        this.reload(window, cx);
                        this.message = None;
                        this.refresh_selects(window, cx);
                        cx.notify();
                    },
                )))
                .child(
                    Button::new("settings-save")
                        .small()
                        .primary()
                        .label("Save")
                        .on_click(cx.listener(|this, _, window, cx| this.save(window, cx))),
                )
            });
        let message = self.message.as_ref().map(|(ok, m)| {
            div().pb(px(space::M)).t_secondary().text_color(if *ok { t.success } else { t.danger }).child(m.clone())
        });
        let news = self.updater.read(cx).has_update();
        let path = GlobalConfig::path().display().to_string();
        let mut nav = v_flex().flex_none().w(px(200.)).gap(px(space::HAIR)).child(
            div()
                .id("settings-path")
                .pb(px(space::S))
                .px(px(space::S))
                .t_heading()
                .tooltip(move |window, cx| {
                    gpui_kit::component::tooltip::Tooltip::new(format!("Saved to {path}")).build(window, cx)
                })
                .child("Settings"),
        );
        for page in Page::ALL {
            let on = self.page == page;
            nav = nav.child(
                h_flex()
                    .id(SharedString::from(format!("settings-page-{}", page.label())))
                    .h(px(size::ROW))
                    .px(px(space::S))
                    .rounded(px(radius::M))
                    .cursor_pointer()
                    .t_label()
                    .text_color(if on { t.foreground } else { t.muted_foreground })
                    .when(on, |d| d.bg(t.list_active))
                    .hover(|d| d.bg(t.list_hover))
                    .child(page.label())
                    .child(div().flex_1())
                    .when(page == Page::Updates && news, |d| {
                        d.child(div().t_tertiary().text_color(t.warning).child("New"))
                    })
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.page = page;
                        cx.notify();
                    })),
            );
        }
        let body = match self.page {
            Page::Project => v_flex()
                .children(self.render_project(cx).map(IntoElement::into_any_element))
                .children(self.render_autonomy(cx).map(IntoElement::into_any_element))
                .when(self.project.is_none(), |d| {
                    d.child(
                        div()
                            .t_label()
                            .text_color(t.muted_foreground)
                            .child("Open a project to change how its agents work and what waits for you."),
                    )
                }),
            Page::Models => v_flex()
                .child(self.render_roles(cx))
                .child(self.render_images(cx))
                .child(self.render_providers(cx))
                .child(self.render_tiers(cx))
                .child(self.render_models(cx)),
            Page::GitHub => v_flex().child(self.render_github(cx)),
            Page::Appearance => v_flex().child(self.render_appearance(cx)),
            Page::Updates => v_flex().child(self.render_updates(cx)),
        };
        h_flex()
            .size_full()
            .items_start()
            .child(nav.h_full().p(px(space::L)).border_r_1().border_color(t.border))
            .child(
                div().id("settings-scroll").flex_1().h_full().overflow_y_scroll().child(
                    v_flex()
                        .px(px(space::XXL))
                        .py(px(space::XL))
                        .max_w(px(960.))
                        .child(header)
                        .children(message)
                        .child(body),
                ),
            )
    }
}
