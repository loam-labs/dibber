//! The project chat panel: ask about the project (Ctrl+K), read the answer
//! with what it rests on, and file the request it suggests with one click.
//! The run is read-only (`dibber_core::ask`); filing goes through
//! `Command::NewRequest` like any request.

use super::*;

/// Questions to start from when the chat is empty.
const EXAMPLES: [&str; 4] = [
    "What is being worked on right now?",
    "When will the open requests land?",
    "Why did the last merge fail?",
    "What did we decide about the data model, and why?",
];

impl Workspace {
    pub(super) fn toggle_ask(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.show_ask = !self.show_ask;
        if self.show_ask {
            window.focus(&self.ask_input.focus_handle(cx), cx);
        }
        cx.notify();
    }

    pub(super) fn send_question(&mut self, text: Option<String>, window: &mut Window, cx: &mut Context<Self>) {
        let question = text.unwrap_or_else(|| self.ask_input.read(cx).value().trim().to_string());
        if question.is_empty() {
            return;
        }
        let Some(s) = self.active.and_then(|i| self.sessions.get_mut(&i)) else { return };
        s.ask(question);
        self.ask_input.update(cx, |st, cx| st.set_value("", window, cx));
        cx.notify();
    }

    pub(super) fn render_ask(&self, s: &Session, c: Colors, cx: &mut Context<Self>) -> AnyElement {
        let mut log = v_flex().id("ask-log").flex_1().min_h_0().p_3().gap_3().overflow_y_scroll();
        if s.chat.is_empty() {
            let mut examples = v_flex().gap_1();
            for (i, q) in EXAMPLES.iter().enumerate() {
                examples = examples.child(
                    Button::new(SharedString::from(format!("ask-example-{i}"))).small().ghost().label(*q).on_click(
                        cx.listener(move |this, _, window, cx| this.send_question(Some(q.to_string()), window, cx)),
                    ),
                );
            }
            log = log
                .child(div().t_secondary().text_color(c.fg2).child(
                    "Ask anything about this project. The answer comes from its tickets, decisions, metrics, run logs \
                     and code, with where it found it. Nothing changes unless you file what it suggests.",
                ))
                .child(examples);
        }
        for (i, entry) in s.chat.iter().enumerate() {
            log = log.child(
                div()
                    .self_end()
                    .max_w(px(340.))
                    .px_3()
                    .py_2()
                    .rounded_md()
                    .bg(c.hover)
                    .child(detail::markdown(&format!("ask-q-{i}"), &entry.question)),
            );
            let Some(reply) = &entry.reply else { continue };
            let mut answer = v_flex().gap_2();
            if let Some(err) = &reply.error {
                answer = answer.child(div().t_secondary().text_color(c.broken).child(format!("No answer: {err}")));
            } else {
                answer = answer.child(detail::markdown(&format!("ask-a-{i}"), &reply.message));
            }
            if !reply.sources.is_empty() {
                answer = answer.child(
                    v_flex().gap_0p5().child(div().t_tertiary().text_color(c.fg2).child("From:")).children(
                        reply.sources.iter().map(|src| div().t_tertiary().text_color(c.fg2).child(src.clone())),
                    ),
                );
            }
            if let Some(req) = &reply.request {
                let filed = self.ask_filed.contains(&i);
                let (title, text) = (req.title.clone(), req.text.clone());
                answer = answer.child(
                    v_flex()
                        .p_2()
                        .gap_1()
                        .rounded_md()
                        .border_1()
                        .border_color(c.active)
                        .child(div().t_tertiary().text_color(c.fg2).child("SUGGESTED REQUEST"))
                        .child(div().t_secondary().font_weight(FontWeight::BOLD).child(req.title.clone()))
                        .child(div().t_tertiary().child(req.text.clone()))
                        .child(if filed {
                            div().t_tertiary().text_color(c.done).child("Filed: it's in Intake.").into_any_element()
                        } else {
                            Button::new(SharedString::from(format!("ask-file-{i}")))
                                .small()
                                .primary()
                                .label("File as request")
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    this.send(Command::NewRequest { title: title.clone(), text: text.clone() });
                                    this.ask_filed.insert(i);
                                    cx.notify();
                                }))
                                .into_any_element()
                        }),
                );
            }
            log = log.child(answer);
        }
        if let Some(what) = &s.asking {
            log = log.child(
                h_flex()
                    .gap_2()
                    .items_center()
                    .child(div().t_tertiary().text_color(c.fg2).child(format!("{what}…")))
                    .child(Button::new("ask-stop").xsmall().ghost().label("Stop").on_click(cx.listener(
                        |this, _, _, cx| {
                            this.send(Command::StopAsking);
                            cx.notify();
                        },
                    ))),
            );
        }
        v_flex()
            .w(px(420.))
            .flex_none()
            .h_full()
            .border_l_1()
            .border_color(c.border)
            .bg(c.raised)
            .child(
                h_flex()
                    .px_3()
                    .py_2()
                    .items_center()
                    .border_b_1()
                    .border_color(c.border)
                    .child(div().font_weight(FontWeight::BOLD).child(format!("Ask about {}", s.name)))
                    .child(div().flex_1())
                    .child(div().t_tertiary().text_color(c.fg2).child("Ctrl+K"))
                    .child(
                        Button::new("ask-close")
                            .xsmall()
                            .ghost()
                            .label("Close")
                            .on_click(cx.listener(|this, _, window, cx| this.toggle_ask(window, cx))),
                    ),
            )
            .child(log)
            .child(
                h_flex()
                    .p_3()
                    .gap_2()
                    .border_t_1()
                    .border_color(c.border)
                    .child(div().flex_1().child(Input::new(&self.ask_input)))
                    .child(
                        Button::new("ask-send")
                            .small()
                            .primary()
                            .label("Ask")
                            .disabled(s.asking.is_some())
                            .on_click(cx.listener(|this, _, window, cx| this.send_question(None, window, cx))),
                    ),
            )
            .into_any_element()
    }
}
