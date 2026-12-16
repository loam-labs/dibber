//! The ceremonies view: the list, and the form for adding or editing one.

use super::*;

impl Workspace {
    pub(super) fn open_ceremony_form(
        &mut self,
        info: Option<CeremonyInfo>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let (name, desc, base, instructions, builtin) = match info {
            Some(i) => (Some(i.name), i.def.description.clone(), i.def, i.instructions, i.builtin),
            None => {
                let base = Ceremony { enabled: true, trigger: Trigger::Weekly, ..Ceremony::default() };
                (None, String::new(), base, String::new(), false)
            }
        };
        let schedule = base.schedule_text();
        self.cer_name.update(cx, |s, cx| s.set_value(name.clone().unwrap_or_default(), window, cx));
        self.cer_desc.update(cx, |s, cx| s.set_value(desc, window, cx));
        self.cer_schedule.update(cx, |s, cx| s.set_value(schedule, window, cx));
        self.cer_instructions.update(cx, |s, cx| s.set_value(instructions, window, cx));
        self.ceremony_form = Some(CeremonyForm { name, builtin, trigger: base.trigger, base, error: None });
        cx.notify();
    }

    pub(super) fn save_ceremony_form(&mut self, cx: &mut Context<Self>) {
        let Some(form) = &mut self.ceremony_form else { return };
        let name = match &form.name {
            Some(n) => n.clone(),
            None => self.cer_name.read(cx).value().trim().to_lowercase(),
        };
        let mut def = form.base.clone();
        def.description = self.cer_desc.read(cx).value().trim().to_string();
        let instructions = self.cer_instructions.read(cx).value().trim().to_string();
        let check = (if form.name.is_none() { ceremonies::check_name(&name) } else { Ok(()) })
            .and_then(|_| def.set_schedule(form.trigger, &self.cer_schedule.read(cx).value()))
            .and_then(|_| {
                if instructions.is_empty() {
                    anyhow::bail!("Write instructions: what should it look for?")
                }
                Ok(())
            });
        match check {
            Ok(()) => {
                self.send(Command::SaveCeremony { name, ceremony: def, instructions });
                self.ceremony_form = None;
            }
            Err(e) => form.error = Some(format!("{e:#}")),
        }
        cx.notify();
    }

    /// Background agents: on/off, schedule, last run, Run now, and the editor.
    pub(super) fn render_ceremonies(&self, s: &Session, c: Colors, cx: &mut Context<Self>) -> AnyElement {
        let mut panel =
            v_flex().id("ceremonies").flex_1().min_h_0().max_w(px(size::PAGE)).p_4().gap_3().overflow_y_scroll().child(
                h_flex()
                    .gap_2()
                    .child(
                        v_flex()
                            .flex_1()
                            .child(div().t_heading().font_weight(FontWeight::BOLD).child("Ceremonies"))
                            .child(div().t_tertiary().text_color(c.fg2).child(
                                "Background agents that read the code and suggest tickets for your backlog. \
                             They run only when no ticket needs the agents, and never change code themselves.",
                            )),
                    )
                    .child(Button::new("ceremonies-back").small().ghost().label("Board").on_click(cx.listener(
                        |this, _, _, cx| {
                            this.view = View::Board;
                            cx.notify();
                        },
                    )))
                    .when(self.ceremony_form.is_none(), |d| {
                        d.child(
                            Button::new("new-ceremony")
                                .small()
                                .label("New ceremony")
                                .on_click(cx.listener(|this, _, window, cx| this.open_ceremony_form(None, window, cx))),
                        )
                    }),
            );
        if let Some(form) = &self.ceremony_form {
            panel = panel.child(self.render_ceremony_form(form, c, cx));
        }
        for info in &s.ceremonies {
            panel = panel.child(self.render_ceremony(s, info, c, cx));
        }
        panel.into_any_element()
    }

    pub(super) fn render_ceremony(
        &self,
        s: &Session,
        info: &CeremonyInfo,
        c: Colors,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let name = info.name.clone();
        let key = format!("ceremony:{name}");
        let run = s.running.get(&key);
        let last = match &info.last {
            Some(l) => {
                let ago = human_duration((chrono::Utc::now() - l.at).num_seconds().max(0) as f64);
                format!("Last run {ago} ago: {}", l.result.lines().next().unwrap_or(""))
            }
            None => "Hasn't run yet.".to_string(),
        };
        let (n1, n2, n3, n4) = (name.clone(), name.clone(), key.clone(), info.clone());
        let enabled = info.def.enabled;
        v_flex()
            .p_3()
            .gap_1()
            .rounded_md()
            .border_1()
            .border_color(if run.is_some() { c.working } else { c.border })
            .bg(c.surface)
            .child(
                h_flex()
                    .gap_2()
                    .child(div().font_weight(FontWeight::BOLD).child(sentence(&name.replace(['_', '-'], " "))))
                    .when(info.builtin, |d| d.child(Tag::secondary().small().child("built in")))
                    .child(if enabled {
                        Tag::success().small().child("on")
                    } else {
                        Tag::secondary().small().child("off")
                    })
                    .child(div().flex_1())
                    .child(
                        Button::new(SharedString::from(format!("toggle-{name}")))
                            .small()
                            .label(if enabled { "Turn off" } else { "Turn on" })
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.send(Command::SetCeremonyEnabled { name: n1.clone(), enabled: !enabled });
                                cx.notify();
                            })),
                    )
                    .child(if run.is_some() {
                        Button::new(SharedString::from(format!("stop-{name}"))).small().danger().label("Stop").on_click(
                            cx.listener(move |this, _, _, cx| {
                                this.send(Command::Cancel { ticket: n3.clone() });
                                cx.notify();
                            }),
                        )
                    } else {
                        Button::new(SharedString::from(format!("run-{name}")))
                            .small()
                            .ghost()
                            .label("Run now")
                            .tooltip("A test run, right now, even while it's off or the project is paused")
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.send(Command::RunCeremony { name: n2.clone() });
                                cx.notify();
                            }))
                    })
                    .child(
                        Button::new(SharedString::from(format!("edit-{name}"))).small().ghost().label("Edit").on_click(
                            cx.listener(move |this, _, window, cx| {
                                this.open_ceremony_form(Some(n4.clone()), window, cx)
                            }),
                        ),
                    ),
            )
            .when(!info.def.description.is_empty(), |d| {
                d.child(div().t_secondary().child(info.def.description.clone()))
            })
            .child(div().t_tertiary().text_color(c.fg2).child(format!(
                "{} · up to {} {} each time · stops while {} of its ideas wait for you{}",
                info.def.trigger_text(),
                info.def.max_per_run,
                if info.def.max_per_run == 1 { "idea" } else { "ideas" },
                info.def.max_open_backlog,
                if info.def.allow_commands { " · may run commands" } else { "" }
            )))
            .child(match run {
                Some(p) => div().t_tertiary().text_color(c.working).truncate().child(format!(
                    "● running · {} · {}",
                    elapsed(p.started),
                    p.activity
                )),
                None => div().t_tertiary().text_color(c.fg2).truncate().child(last),
            })
            .into_any_element()
    }

    pub(super) fn render_ceremony_form(&self, form: &CeremonyForm, c: Colors, cx: &mut Context<Self>) -> AnyElement {
        let label =
            |t: &str| div().t_tertiary().font_weight(FontWeight::BOLD).text_color(c.fg2).child(t.to_uppercase());
        let mut triggers = h_flex().gap_1().flex_wrap();
        for t in Trigger::ALL {
            triggers = triggers.child(
                Button::new(SharedString::from(format!("trigger-{}", t.label())))
                    .small()
                    .when(form.trigger == t, |b| b.primary())
                    .label(t.label())
                    .on_click(cx.listener(move |this, _, _, cx| {
                        if let Some(f) = &mut this.ceremony_form {
                            f.trigger = t;
                        }
                        cx.notify();
                    })),
            );
        }
        let hint = form.trigger.schedule_hint();
        let title = match &form.name {
            Some(n) => format!("Edit {n}"),
            None => "New ceremony".to_string(),
        };
        let deletable = form.name.is_some() && !form.builtin;
        v_flex()
            .p_3()
            .gap_2()
            .rounded_md()
            .border_1()
            .border_color(c.ring)
            .child(div().font_weight(FontWeight::BOLD).child(title))
            .when(form.name.is_none(), |d| d.child(label("Name")).child(Input::new(&self.cer_name)))
            .child(label("What it's for"))
            .child(Input::new(&self.cer_desc))
            .child(label("When it runs"))
            .child(triggers)
            .when(!hint.is_empty(), |d| {
                d.child(
                    h_flex()
                        .gap_2()
                        .child(div().w(px(260.)).child(Input::new(&self.cer_schedule)))
                        .child(div().t_tertiary().text_color(c.fg2).child(hint)),
                )
            })
            .child(label("Instructions"))
            .when(form.builtin, |d| {
                d.child(div().t_tertiary().text_color(c.fg2).child(
                    "Changing these saves a project copy in .dibber/roles/; delete that file to go back to the built-in.",
                ))
            })
            .child(Textarea::new(&self.cer_instructions))
            .when_some(form.error.clone(), |d, e| d.child(div().t_tertiary().text_color(c.broken).child(e)))
            .child(
                h_flex()
                    .gap_2()
                    .child(
                        Button::new("save-ceremony")
                            .primary()
                            .label("Save")
                            .on_click(cx.listener(|this, _, _, cx| this.save_ceremony_form(cx))),
                    )
                    .child(Button::new("cancel-ceremony").label("Cancel").on_click(cx.listener(|this, _, _, cx| {
                        this.ceremony_form = None;
                        cx.notify();
                    })))
                    .child(div().flex_1())
                    .when(deletable, |d| {
                        let name = form.name.clone().unwrap_or_default();
                        d.child(Button::new("delete-ceremony").danger().label("Delete").on_click(cx.listener(
                            move |this, _, _, cx| {
                                this.send(Command::DeleteCeremony { name: name.clone() });
                                this.ceremony_form = None;
                                cx.notify();
                            },
                        )))
                    }),
            )
            .into_any_element()
    }
}
