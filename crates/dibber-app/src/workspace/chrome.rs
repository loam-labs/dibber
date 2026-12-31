//! The window's frame: sidebar, setup and model banners, and the project header.

use super::*;
use gpui_kit::component::menu::{ContextMenuExt, PopupMenuItem};

impl Workspace {
    // ------------------------------------------------------------------ views

    /// The sidebar: dimmer than the content (after Linear), one row per
    /// place you go. Each project shows a status dot and how many things wait
    /// on you there; search opens the palette.
    pub(super) fn render_sidebar(&self, inbox_count: usize, c: Colors, cx: &mut Context<Self>) -> AnyElement {
        let update = self.updater.read(cx).has_update();
        let row = |id: SharedString, selected: bool| {
            h_flex()
                .id(id)
                .h(px(size::ROW))
                .px(px(space::S))
                .gap(px(space::S))
                .rounded(px(radius::M))
                .cursor_pointer()
                .t_label()
                .text_color(if selected { c.fg } else { c.fg2 })
                .when(selected, |d| d.bg(c.active))
                .hover(|d| d.bg(c.hover).text_color(c.fg))
        };
        let count = |n: usize| {
            div()
                .flex_none()
                .px(px(space::TIGHT))
                .rounded(px(radius::S))
                .t_tertiary()
                .font_weight(FontWeight::SEMIBOLD)
                .when(n > 0, |d| d.bg(c.tint(c.needs_you)).text_color(c.needs_you))
                .when(n > 0, |d| d.child(n.to_string()))
        };
        let search = row("search".into(), false)
            .on_click(cx.listener(|this, _, window, cx| this.open_palette(window, cx)))
            .child(div().flex_1().child("Search"))
            .child(div().t_tertiary().text_color(c.fg3).child("Ctrl K"));
        let inbox_row = row("inbox".into(), self.show_inbox)
            .on_click(cx.listener(|this, _, _, cx| {
                this.show_inbox();
                cx.notify();
            }))
            .child(div().flex_1().child("Inbox"))
            .child(count(inbox_count));
        let mut list = v_flex().gap(px(space::HAIR));
        for (i, p) in self.projects.iter().enumerate() {
            let active = self.active == Some(i) && !self.show_inbox && !self.show_settings;
            let session = self.sessions.get(&i);
            let snoozed = self.snoozed.get(&i).copied().unwrap_or(0);
            let attention = session.map_or(0, |s| s.attention_count().saturating_sub(snoozed));
            let dot = session.map_or(c.fg3.opacity(0.5), |s| light_color(s.health(snoozed).light, c));
            list = list.child(
                row(SharedString::from(format!("project-{i}")), active)
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.open_project(i);
                        cx.notify();
                    }))
                    .child(div().flex_none().size(px(size::DOT)).rounded_full().bg(dot))
                    .child(div().flex_1().min_w_0().truncate().child(p.name.clone()))
                    .when(active, |d| {
                        d.child(
                            Button::new(SharedString::from(format!("remove-project-{i}")))
                                .xsmall()
                                .ghost()
                                .label("×")
                                .tooltip("Remove from Dibber. The folder and its files stay.")
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    cx.stop_propagation();
                                    this.remove_project(i);
                                    cx.notify();
                                })),
                        )
                    })
                    .child(count(attention))
                    .context_menu({
                        let path = p.path.clone();
                        move |menu, _, _| {
                            let path = path.clone();
                            menu.item(
                                PopupMenuItem::new("Open folder").on_click(move |_, _, cx| cx.open_with_system(&path)),
                            )
                        }
                    }),
            );
        }
        let settings_row = row("settings".into(), self.show_settings)
            .on_click(cx.listener(|this, _, window, cx| this.toggle_settings(window, cx)))
            .child(div().flex_1().child("Settings"))
            .when(update, |d| d.child(div().t_tertiary().text_color(c.working).child("Update")))
            .when(!update, |d| d.child(div().t_tertiary().text_color(c.fg3).child("Ctrl ,")));
        v_flex()
            .w(px(232.))
            .h_full()
            .flex_none()
            .px(px(space::S))
            .py(px(space::M))
            .gap(px(space::XS))
            .bg(c.sidebar)
            .border_r_1()
            .border_color(c.border)
            .child(div().px(px(space::S)).pb(px(space::S)).t_heading().child("Dibber"))
            .child(search)
            .child(inbox_row)
            .child(
                h_flex()
                    .pt(px(space::L))
                    .pb(px(space::XS))
                    .pl(px(space::S))
                    .justify_between()
                    .child(div().t_tertiary().text_color(c.fg3).child("Projects"))
                    .child(
                        Button::new("add-project")
                            .xsmall()
                            .ghost()
                            .when(self.adding, |b| b.selected(true))
                            .label("+")
                            .tooltip("Add a project")
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.adding = !this.adding;
                                cx.notify();
                            })),
                    ),
            )
            // The guide has the same card, and a text field can only be in one place.
            .when(self.adding && !self.guide_shown(), |d| d.child(self.render_add_project(c, cx)))
            .when(self.projects.is_empty() && !self.guide_shown() && !self.adding, |d| {
                d.child(
                    div()
                        .px(px(space::S))
                        .t_secondary()
                        .text_color(c.fg2)
                        .child("No projects yet. Press + to add one."),
                )
            })
            .child(list)
            .child(div().flex_1())
            .child(settings_row)
            .into_any_element()
    }

    /// The sidebar's "Add a project" card: open a folder you have, or start a
    /// new one by name.
    pub(super) fn render_add_project(&self, c: Colors, cx: &mut Context<Self>) -> AnyElement {
        let parent = self.new_parent.display().to_string();
        v_flex()
            .gap_2()
            .p_2()
            .rounded_md()
            .border_1()
            .border_color(c.border)
            .bg(c.raised)
            .child(
                Button::new("open-folder")
                    .small()
                    .w_full()
                    .label("Open a folder…")
                    .on_click(cx.listener(|this, _, _, cx| this.pick_project_folder(cx))),
            )
            .child(div().t_tertiary().text_color(c.fg2).child("or start a new one"))
            .child(Input::new(&self.new_name).small())
            .child(
                h_flex()
                    .gap_1()
                    .t_tertiary()
                    .text_color(c.fg2)
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .overflow_hidden()
                            .text_ellipsis()
                            .whitespace_nowrap()
                            .child(format!("in {parent}")),
                    )
                    .child(
                        Button::new("new-parent")
                            .xsmall()
                            .link()
                            .label("Change…")
                            .on_click(cx.listener(|this, _, _, cx| this.pick_new_parent(cx))),
                    ),
            )
            .child(
                Button::new("create-project")
                    .small()
                    .primary()
                    .w_full()
                    .label("Create")
                    .on_click(cx.listener(|this, _, window, cx| this.create_project(window, cx))),
            )
            .into_any_element()
    }

    /// Project title + the orchestrator control panel.
    /// What to fix so work is committed and backed up, with copy-pasteable
    /// steps. Hidden when everything is set up.
    pub(super) fn render_setup(&self, s: &Session, c: Colors, cx: &mut Context<Self>) -> Option<AnyElement> {
        let setup = s.setup.as_ref().filter(|x| !x.issues.is_empty())?;
        let headline =
            if setup.code_ready { "Finished work isn't backed up yet" } else { "Coding waits until git is set up" };
        let first = setup.issues.first().map(|i| i.problem.clone()).unwrap_or_default();
        let open = self.setup_open;
        let mut card = v_flex()
            .mx(px(space::L))
            .mt(px(space::S))
            .px(px(space::M))
            .py(px(space::S))
            .gap(px(space::S))
            .rounded(px(radius::M))
            .bg(c.surface)
            .border_1()
            .border_color(c.border)
            .child(
                h_flex()
                    .gap(px(space::S))
                    .child(div().flex_none().size(px(size::DOT)).rounded_full().bg(c.needs_you))
                    .child(div().flex_none().t_strong().child(headline))
                    .child(div().flex_1().min_w_0().truncate().t_secondary().text_color(c.fg2).child(first))
                    .child(
                        Button::new("setup-toggle")
                            .xsmall()
                            .ghost()
                            .label(if open { "Hide steps" } else { "How to fix" })
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.setup_open = !this.setup_open;
                                cx.notify();
                            })),
                    ),
            );
        if open {
            for issue in &setup.issues {
                let mut steps = v_flex().gap(px(space::HAIR)).pl(px(space::M));
                for (n, step) in issue.steps.iter().enumerate() {
                    steps = steps.child(div().t_secondary().child(format!("{}. {step}", n + 1)));
                }
                card = card.child(
                    v_flex().gap(px(space::XS)).child(div().t_strong().child(issue.problem.clone())).child(steps),
                );
            }
        }
        Some(card.into_any_element())
    }

    /// Does the project wait for a first model pick?
    pub(super) fn needs_model(s: &Session) -> bool {
        s.model_down.as_ref().is_some_and(|d| d.kind == ModelErrorKind::NotConfigured)
    }

    /// Look for local model servers, and keep looking every few seconds while
    /// a project waits for a model (so starting a server is all it takes).
    pub(super) fn look_for_servers(&mut self, cx: &mut Context<Self>) {
        // A repeat look keeps showing what the last one found.
        if !matches!(self.first_run, FirstRun::Found(_)) {
            self.first_run = FirstRun::Looking;
        }
        cx.spawn(async move |this, cx| {
            let found = cx.background_executor().spawn(async { discover::discover_local() }).await;
            let still_needed = this
                .update(cx, |this, cx| {
                    this.first_run = FirstRun::Found(found);
                    cx.notify();
                })
                .is_ok();
            if !still_needed {
                return;
            }
            cx.background_executor().timer(Duration::from_secs(10)).await;
            this.update(cx, |this, cx| {
                // Picked one meanwhile (`Idle`), or nothing waits for a model: stop.
                let wanted = this.guide_needs_model() || this.sessions.values().any(Self::needs_model);
                if !wanted {
                    this.first_run = FirstRun::Idle;
                } else if matches!(this.first_run, FirstRun::Found(_)) {
                    this.look_for_servers(cx);
                }
            })
            .ok();
        })
        .detach();
    }

    /// One click on a model: save it as tiers `local` and `strong`, and tell
    /// every open project to reload (they leave the "pick a model" state).
    pub(super) fn choose_model(&mut self, server: &FoundServer, model: &FoundModel, cx: &mut Context<Self>) {
        let saved = GlobalConfig::load_or_init().and_then(|mut g| {
            g.choose_model(server.kind, &server.base_url, model);
            g.save()
        });
        match saved {
            Ok(()) => {
                self.first_run = FirstRun::Idle;
                for s in self.sessions.values_mut() {
                    s.send(Command::ReloadConfig);
                    s.reload_settings();
                }
                self.guide_model_changed();
                if self.guide_shown() {
                    self.try_model(cx);
                }
            }
            Err(e) => self.notice = Some(format!("Could not save the model: {e:#}")),
        }
        cx.notify();
    }

    /// First run: no model yet. Lists what the local servers offer, one click to pick.
    pub(super) fn render_choose_model(&self, c: Colors, cx: &mut Context<Self>) -> AnyElement {
        v_flex()
            .mx_4()
            .mt_2()
            .p_3()
            .gap_2()
            .rounded_md()
            .border_1()
            .border_color(c.needs_you)
            .child(div().t_tertiary().text_color(c.needs_you).child("CHOOSE A MODEL"))
            .child(div().child("Agents need a model that can call tools."))
            .children(self.render_servers(c, cx))
            .child(h_flex().gap_2().child(self.settings_button("Open Settings", cx)))
            .into_any_element()
    }

    /// The model servers found on this computer, with one button per model.
    pub(super) fn render_servers(&self, c: Colors, cx: &mut Context<Self>) -> Vec<AnyElement> {
        let mut out: Vec<AnyElement> = vec![];
        // Until the first look ends, the card has the same lines as "none
        // found", so the board below doesn't jump when the answer comes.
        let looking = vec![];
        let servers = match &self.first_run {
            FirstRun::Found(servers) => servers,
            _ => &looking,
        };
        let searching = !matches!(self.first_run, FirstRun::Found(_));
        for server in servers {
            let at = format!("{} at {}", server.kind, server.base_url);
            out.push(div().t_tertiary().text_color(c.fg2).child(at).into_any_element());
            if server.models.is_empty() {
                let none = "It has no models yet. Download one to continue.";
                out.push(div().text_color(c.fg2).child(none).into_any_element());
            }
            for (i, m) in server.models.iter().enumerate() {
                let tools = match m.tools {
                    Some(true) => "tools ✓",
                    Some(false) => "no tools",
                    None => "tools unknown",
                };
                let (srv, model) = (server.clone(), m.clone());
                out.push(
                    h_flex()
                        .gap_2()
                        .child(
                            Button::new(SharedString::from(format!("pick-{}-{i}", server.kind)))
                                .small()
                                .label(m.id.clone())
                                .disabled(m.tools == Some(false))
                                .tooltip("Use this model for every role")
                                .on_click(cx.listener(move |this, _, _, cx| this.choose_model(&srv, &model, cx))),
                        )
                        .child(div().t_tertiary().text_color(c.fg2).child(tools))
                        .into_any_element(),
                );
            }
        }
        if servers.is_empty() {
            let tried: Vec<&str> =
                discover::DEFAULT_SERVERS.iter().map(|(_, url)| url.trim_end_matches("/v1")).collect();
            let status = if searching {
                format!("Looking for a model server at {}...", tried.join(", "))
            } else {
                format!("No model server found at {}.", tried.join(", "))
            };
            let start = "Start Ollama, LM Studio or llama.cpp, or add a server in Settings.";
            out.push(div().child(status).into_any_element());
            out.push(div().text_color(c.fg2).child(start).into_any_element());
        }
        out
    }

    /// Agents are waiting on a model server that is down or unusable.
    pub(super) fn render_model_down(&self, s: &Session, c: Colors) -> Option<AnyElement> {
        let down = s.model_down.as_ref().filter(|d| d.kind != ModelErrorKind::NotConfigured)?;
        Some(
            v_flex()
                .mx_4()
                .mt_2()
                .p_3()
                .gap_2()
                .rounded_md()
                .border_1()
                .border_color(c.broken)
                .child(div().t_tertiary().text_color(c.broken).child("WAITING ON THE MODEL SERVER"))
                .child(div().child(down.message.clone()))
                .into_any_element(),
        )
    }

    /// The repo has a dev container but agents' commands run on this machine.
    /// That's the normal fallback, not an error: one quiet line, with why on
    /// hover. Dibber tries the container again on every run.
    pub(super) fn render_not_isolated(&self, s: &Session, c: Colors) -> Option<AnyElement> {
        let why = s.not_isolated.clone()?;
        Some(
            div()
                .id("not-isolated")
                .px_4()
                .pt_1()
                .t_tertiary()
                .text_color(c.fg2)
                .truncate()
                .child("The dev container didn't start, so agents run commands on this computer.")
                .tooltip(move |window, cx| {
                    gpui_kit::component::tooltip::Tooltip::new(format!("Why: {}", tail(&why, 600))).build(window, cx)
                })
                .into_any_element(),
        )
    }

    /// The base branch's checks fail: say why merges wait.
    pub(super) fn render_trunk_red(&self, s: &Session, c: Colors) -> Option<AnyElement> {
        let red = s.trunk_red.as_ref()?;
        Some(
            v_flex()
                .mx_4()
                .mt_2()
                .p_3()
                .gap_2()
                .rounded_md()
                .border_1()
                .border_color(c.broken)
                .child(div().t_tertiary().text_color(c.broken).child("BASE BRANCH CHECKS FAIL"))
                .child(div().child(format!("{}: merges wait for {}.", red.title, red.fix)))
                .into_any_element(),
        )
    }

    /// Local merges wait for edits in your checkout. Amber: it waits on you,
    /// but there's nothing to click. The merge goes ahead by itself once the
    /// edits are committed or undone.
    pub(super) fn render_merges_wait(&self, s: &Session, c: Colors) -> Option<AnyElement> {
        let why = s.merges_wait.clone()?;
        Some(
            v_flex()
                .mx_4()
                .mt_2()
                .p_3()
                .gap_2()
                .rounded_md()
                .border_1()
                .border_color(c.needs_you)
                .child(div().t_tertiary().text_color(c.needs_you).child("MERGES WAIT FOR YOUR CHECKOUT"))
                .child(div().child(why))
                .into_any_element(),
        )
    }

    /// The project header: its name and one status line on the left; what
    /// you can do on the right, most used first. The repo path and setup
    /// details live in tooltips and the setup line, not here.
    pub(super) fn render_header(&self, s: &Session, c: Colors, cx: &mut Context<Self>) -> AnyElement {
        let snoozed = self.active.and_then(|i| self.snoozed.get(&i)).copied().unwrap_or(0);
        let attention = s.attention_count().saturating_sub(snoozed);
        let working = s.running.len();
        let (status, color) = match s.run_state() {
            RunState::Running if working == 1 => ("1 agent working".to_string(), c.working),
            RunState::Running if working > 0 => (format!("{working} agents working"), c.working),
            RunState::Running => ("Idle".to_string(), c.fg3),
            RunState::Draining => (format!("Pausing after {working} finish"), c.working),
            RunState::Paused => ("Paused".to_string(), c.fg3),
        };
        let send = |cmds: &'static [fn() -> Command]| {
            cx.listener(move |this: &mut Self, _: &ClickEvent, _, cx| {
                if let Some(s) = this.session() {
                    for c in cmds {
                        s.send(c());
                    }
                }
                cx.notify();
            })
        };
        let run = match s.run_state() {
            RunState::Running => Button::new("pause")
                .small()
                .ghost()
                .label("Pause")
                .tooltip("Let running work finish, then stop")
                .on_click(send(&[|| Command::SetPaused(true)])),
            RunState::Draining => Button::new("stop-now")
                .small()
                .ghost()
                .label("Stop now")
                .tooltip("Cancel running agents and requeue their tickets")
                .on_click(send(&[|| Command::StopNow])),
            RunState::Paused => Button::new("resume")
                .small()
                .label("Resume")
                .tooltip("Reload settings and tickets, then carry on")
                .on_click(send(&[|| Command::ReloadConfig, || Command::SetPaused(false)])),
        };
        let tab = |view: View, label: &'static str, tip: &'static str| {
            let on = self.view == view;
            Button::new(SharedString::from(format!("tab-{label}")))
                .small()
                .ghost()
                .when(on, |b| b.selected(true))
                .label(label)
                .tooltip(tip)
                .on_click(cx.listener(move |this, _, _, cx| {
                    this.view = view;
                    cx.notify();
                }))
        };
        let path = s.repo.display().to_string();
        let sub = match &s.setup {
            Some(setup) => format!("{status} · {}", setup.summary),
            None => status,
        };
        let row =
            h_flex()
                .px(px(space::L))
                .py(px(space::M))
                .gap(px(space::M))
                .border_b_1()
                .border_color(c.border)
                .child(
                    v_flex()
                        .flex_1()
                        .min_w_0()
                        .gap(px(space::HAIR))
                        .child(
                            div()
                                .id("project-name")
                                .t_title()
                                .truncate()
                                .tooltip(move |window, cx| Tooltip::new(path.clone()).build(window, cx))
                                .child(s.name.clone()),
                        )
                        .child(
                            h_flex()
                                .gap(px(space::TIGHT))
                                .child(div().flex_none().size(px(size::DOT)).rounded_full().bg(color))
                                .child(div().min_w_0().truncate().t_secondary().text_color(c.fg2).child(sub)),
                        ),
                )
                .when(attention > 0, |d| {
                    d.child(
                        div()
                            .id("waiting-pill")
                            .flex_none()
                            .px(px(space::S))
                            .py(px(space::XS))
                            .rounded(px(radius::M))
                            .cursor_pointer()
                            .bg(c.tint(c.needs_you))
                            .text_color(c.needs_you)
                            .t_secondary()
                            .font_weight(FontWeight::SEMIBOLD)
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.show_inbox();
                                cx.notify();
                            }))
                            .child(format!("{attention} waiting on you")),
                    )
                })
                .child(
                    h_flex()
                        .flex_none()
                        .gap(px(space::HAIR))
                        .child(tab(View::Board, "Board", "Ctrl+B"))
                        .child(tab(View::Forecast, "Forecast", "Ctrl+Shift+F"))
                        .child(tab(View::Ceremonies, "Ceremonies", "Scheduled agents")),
                )
                .child(run)
                .child(self.render_run_controls(s, None, cx))
                .child({
                    let b = Button::new("ask-open").small().ghost().label("Ask").tooltip("Ctrl+J");
                    let b = if self.show_ask { b.selected(true) } else { b };
                    b.on_click(cx.listener(|this, _, window, cx| this.toggle_ask(window, cx)))
                })
                .child(
                    Button::new("new-request").small().primary().label("New request").tooltip("Ctrl+N").on_click(
                        cx.listener(|this, _, window, cx| this.run_cmd(palette::Cmd::NewRequest, window, cx)),
                    ),
                );
        // While the app runs: how to sign in and where to start, from the README.
        let try_it = match &s.app.state {
            AppState::Running { try_it, .. } if !try_it.trim().is_empty() => Some(try_it.clone()),
            _ => None,
        };
        v_flex()
            .child(row)
            .when_some(try_it, |d, text| {
                d.child(
                    h_flex()
                        .px(px(space::L))
                        .py(px(space::S))
                        .gap(px(space::M))
                        .items_start()
                        .bg(c.surface)
                        .border_b_1()
                        .border_color(c.border)
                        .child(div().flex_none().t_secondary().font_weight(FontWeight::SEMIBOLD).child("Try it"))
                        .child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .t_secondary()
                                .text_color(c.fg2)
                                .child(TextView::markdown("try-it-md", text).selectable(true)),
                        ),
                )
            })
            .into_any_element()
    }
}
