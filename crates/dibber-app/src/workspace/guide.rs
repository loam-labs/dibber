//! The first-run guide: this computer, a model that works, a first project.
//!
//! It is what you see while Dibber has no projects, so nothing has to remember
//! whether you finished it. Every step checks itself. You can do them in any
//! order, and adding a project leads to its first request (`board_view.rs`).

use super::*;
use dibber_core::guide::{self, Tool, Trial};
use dibber_core::llm::openai::OpenAiCompat;

/// Width of the guide's column: a comfortable line of text.
const WIDTH: f32 = 680.;

/// What the guide knows so far.
pub(super) struct Guide {
    /// Opened from the palette, though there are projects.
    pub(super) open: bool,
    /// What this computer has. None until the first look is done.
    tools: Option<Vec<Tool>>,
    looking: bool,
    /// Who git says you are, while it doesn't know.
    name: Entity<InputState>,
    email: Entity<InputState>,
    /// Why the name and email weren't saved.
    problem: Option<String>,
    /// The model agents use, as the server calls it.
    model: Option<String>,
    trial: Option<ModelTrial>,
}

/// How the chosen model's try is going.
enum ModelTrial {
    Running,
    Done(Result<Trial, String>),
}

impl Guide {
    pub(super) fn new(window: &mut Window, cx: &mut Context<Workspace>) -> Self {
        Self {
            open: false,
            tools: None,
            looking: false,
            name: cx.new(|cx| InputState::new(window, cx).placeholder("Your name")),
            email: cx.new(|cx| InputState::new(window, cx).placeholder("you@example.com")),
            problem: None,
            model: chosen_model(),
            trial: None,
        }
    }
}

/// The model most agents run on, if one is set up.
fn chosen_model() -> Option<String> {
    GlobalConfig::load_or_init().ok()?.resolve_tier("local", None).ok().map(|m| m.model)
}

impl Workspace {
    /// Is the guide what the main area shows?
    pub(super) fn guide_shown(&self) -> bool {
        (self.projects.is_empty() || self.guide.open) && !self.show_settings && !self.show_inbox
    }

    /// The guide waits for a model, so keep looking for servers.
    pub(super) fn guide_needs_model(&self) -> bool {
        self.guide_shown() && self.guide.model.is_none()
    }

    /// Settings were saved or a model was picked: forget what the last try said.
    pub(super) fn guide_model_changed(&mut self) {
        self.guide.model = chosen_model();
        self.guide.trial = None;
    }

    /// See what this computer has, off the UI thread.
    pub(super) fn look_at_tools(&mut self, cx: &mut Context<Self>) {
        if self.guide.looking {
            return;
        }
        self.guide.looking = true;
        cx.spawn(async move |this, cx| {
            let tools = cx.background_executor().spawn(async { guide::tools() }).await;
            let _ = this.update(cx, |this, cx| {
                this.guide.looking = false;
                this.guide.tools = Some(tools);
                cx.notify();
            });
        })
        .detach();
    }

    /// Ask the chosen model to call a tool, so a model that can't is found
    /// here and not in the middle of the first request.
    pub(super) fn try_model(&mut self, cx: &mut Context<Self>) {
        let Some(name) = self.guide.model.clone() else { return };
        self.guide.trial = Some(ModelTrial::Running);
        cx.notify();
        cx.spawn(async move |this, cx| {
            let result = cx
                .background_executor()
                .spawn(async {
                    let model = GlobalConfig::load_or_init()?.resolve_tier("local", None)?;
                    guide::try_model(&OpenAiCompat::new(model))
                })
                .await;
            let _ = this.update(cx, |this, cx| {
                // Another model was picked meanwhile: this answer isn't about it.
                if this.guide.model.as_ref() == Some(&name) {
                    this.guide.trial = Some(ModelTrial::Done(result.map_err(|e| format!("{e:#}"))));
                    cx.notify();
                }
            });
        })
        .detach();
    }

    fn save_identity(&mut self, cx: &mut Context<Self>) {
        let (name, email) = (self.guide.name.read(cx).value(), self.guide.email.read(cx).value());
        self.guide.problem = guide::set_identity(&name, &email).err().map(|e| e.to_string());
        if self.guide.problem.is_none() {
            self.look_at_tools(cx);
        }
        cx.notify();
    }

    pub(super) fn render_guide(&mut self, c: Colors, cx: &mut Context<Self>) -> AnyElement {
        if self.guide.tools.is_none() {
            self.look_at_tools(cx);
        }
        if self.guide_needs_model() && matches!(self.first_run, FirstRun::Idle) {
            self.look_for_servers(cx);
        }
        let computer = self.guide.tools.as_deref().is_some_and(guide::ready);
        let model = self.guide.model.is_some()
            && !matches!(&self.guide.trial, Some(ModelTrial::Done(Err(_) | Ok(Trial::NoToolCall))));
        let page = v_flex()
            .w_full()
            .max_w(px(WIDTH))
            .gap(px(space::XL))
            .child(v_flex().gap(px(space::S)).child(div().t_title().child("Set up Dibber")).child(
                div().t_label().text_color(c.fg2).child(
                    "You say what you want. Agents write the spec, build it in small tickets, test it and review \
                         each other's work. You approve what matters.",
                ),
            ))
            .child(step(1, "This computer", computer, c).child(self.render_tools(c, cx)))
            .child(step(2, "A model", model, c).child(self.render_guide_model(c, cx)))
            .child(
                step(3, "Your first project", !self.projects.is_empty(), c)
                    .child(div().t_secondary().text_color(c.fg2).child(
                        "Open a folder you have or start an empty one. Agents run commands there, so begin with \
                         something you don't mind experimenting on.",
                    ))
                    .child(div().max_w(px(360.)).child(self.render_add_project(c, cx))),
            )
            .when(self.guide.open, |d| {
                d.child(h_flex().child(Button::new("close-guide").small().label("Close").on_click(cx.listener(
                    |this, _, _, cx| {
                        this.guide.open = false;
                        cx.notify();
                    },
                ))))
            });
        div()
            .id("guide")
            .flex_1()
            .min_h_0()
            .overflow_y_scroll()
            .child(h_flex().w_full().items_start().justify_center().p(px(space::XXL)).child(page))
            .into_any_element()
    }

    fn render_tools(&self, c: Colors, cx: &mut Context<Self>) -> AnyElement {
        let Some(tools) = &self.guide.tools else {
            return div().t_secondary().text_color(c.fg2).child("Looking at what is installed…").into_any_element();
        };
        let mut list = v_flex().gap(px(space::S));
        for t in tools {
            let (hue, label) = match (t.ready, t.required) {
                (true, _) => (c.done, None),
                (false, true) => (c.needs_you, Some("Needed")),
                (false, false) => (c.fg3, Some("Optional")),
            };
            list = list.child(
                h_flex()
                    .items_start()
                    .gap(px(space::S))
                    .child(div().flex_none().mt(px(6.)).size(px(size::DOT)).rounded_full().bg(hue))
                    .child(div().flex_none().w(px(76.)).t_strong().child(t.name))
                    .child(div().flex_1().min_w_0().t_secondary().text_color(c.fg2).child(t.note.clone()))
                    .children(label.map(|l| div().flex_none().t_tertiary().text_color(hue).child(l)))
                    .children(t.link.map(|url| {
                        Button::new(SharedString::from(format!("get-{}", t.name)))
                            .xsmall()
                            .label("Get it")
                            .on_click(move |_, _, cx| cx.open_url(url))
                    })),
            );
            // Git is there and only needs to know who you are: say it here.
            if t.required && !t.ready && t.link.is_none() {
                list = list.child(self.render_identity(c, cx));
            }
        }
        if tools.iter().any(|t| t.link.is_some()) {
            list = list.child(
                div()
                    .t_tertiary()
                    .text_color(c.fg3)
                    .child("Restart Dibber after you install something, so it can find it."),
            );
        }
        list.into_any_element()
    }

    fn render_identity(&self, c: Colors, cx: &mut Context<Self>) -> AnyElement {
        v_flex()
            .gap(px(space::XS))
            .child(
                h_flex()
                    .gap(px(space::S))
                    .child(div().flex_1().child(Input::new(&self.guide.name).small()))
                    .child(div().flex_1().child(Input::new(&self.guide.email).small()))
                    .child(
                        Button::new("save-identity")
                            .small()
                            .primary()
                            .label("Save")
                            .tooltip("Sets the name and email for every git repository on this computer")
                            .on_click(cx.listener(|this, _, _, cx| this.save_identity(cx))),
                    ),
            )
            .children(self.guide.problem.clone().map(|p| div().t_secondary().text_color(c.broken).child(p)))
            .into_any_element()
    }

    fn render_guide_model(&self, c: Colors, cx: &mut Context<Self>) -> AnyElement {
        let Some(model) = &self.guide.model else {
            return v_flex()
                .gap(px(space::S))
                .child(div().t_secondary().text_color(c.fg2).child(
                    "Agents need a model that can call tools. A small local one is fine for a first look. A strong \
                     coding model does much better.",
                ))
                .children(self.render_servers(c, cx))
                .child(
                    h_flex()
                        .gap(px(space::S))
                        .child(self.settings_button("Use another server", cx))
                        .child(div().t_secondary().text_color(c.fg2).child("Such as OpenRouter, OpenAI or vLLM.")),
                )
                .into_any_element();
        };
        let (hue, says) = match &self.guide.trial {
            None => (c.fg2, "Try it before the first request, to see that it can call tools.".to_string()),
            Some(ModelTrial::Running) => (c.working, "Trying it. The first answer waits for the model to load.".into()),
            Some(ModelTrial::Done(Ok(Trial::Works(took)))) => {
                let took = match took.as_secs() {
                    0 | 1 => "a second".to_string(),
                    n => format!("{n} seconds"),
                };
                (c.done, format!("It works. The first answer took {took}."))
            }
            Some(ModelTrial::Done(Ok(Trial::NoToolCall))) => (
                c.broken,
                "It answered but didn't call the tool it was given, so agents can't work with it. Pick another model."
                    .into(),
            ),
            Some(ModelTrial::Done(Err(e))) => (c.broken, format!("It didn't answer. {}", tail(e, 300))),
        };
        let running = matches!(self.guide.trial, Some(ModelTrial::Running));
        v_flex()
            .gap(px(space::S))
            .child(div().t_strong().child(model.clone()))
            .child(div().t_secondary().text_color(hue).child(says))
            .child(
                h_flex()
                    .gap(px(space::S))
                    .child(
                        Button::new("try-model")
                            .small()
                            .label("Try it")
                            .disabled(running)
                            .on_click(cx.listener(|this, _, _, cx| this.try_model(cx))),
                    )
                    .child(self.settings_button("Change model", cx)),
            )
            .into_any_element()
    }

    pub(super) fn settings_button(&self, label: &'static str, cx: &mut Context<Self>) -> Button {
        Button::new("open-settings").small().label(label).on_click(cx.listener(|this, _, window, cx| {
            if !this.show_settings {
                this.toggle_settings(window, cx);
            }
        }))
    }
}

/// A numbered step: green once it is done.
fn step(n: usize, title: &'static str, done: bool, c: Colors) -> Div {
    let hue = if done { c.done } else { c.fg2 };
    v_flex()
        .p(px(space::L))
        .gap(px(space::M))
        .rounded(px(radius::M))
        .bg(c.surface)
        .border_1()
        .border_color(c.border)
        .child(
            h_flex()
                .gap(px(space::S))
                .child(
                    div()
                        .flex_none()
                        .size(px(22.))
                        .flex()
                        .items_center()
                        .justify_center()
                        .rounded_full()
                        .bg(c.tint(hue))
                        .text_color(hue)
                        .t_tertiary()
                        .child(if done { "✓".to_string() } else { n.to_string() }),
                )
                .child(div().t_heading().child(title)),
        )
}
