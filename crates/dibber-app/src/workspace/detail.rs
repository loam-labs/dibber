//! The ticket panel: questions, the ticket's sections and actions, screenshots, and the agent dock.

use super::*;

impl Workspace {
    /// Keep one answer draft (picks + note boxes) per open question set.
    pub(super) fn sync_answer_draft(&mut self, t: &Ticket, window: &mut Window, cx: &mut Context<Self>) {
        let qs = &t.meta.questions;
        if t.meta.status != Status::AwaitingUser || qs.is_empty() {
            self.answer_draft = None;
            return;
        }
        if self.answer_draft.as_ref().is_some_and(|d| d.ticket == t.id() && &d.questions == qs) {
            return;
        }
        let notes = qs
            .iter()
            .map(|q| {
                let hint = if q.options.is_empty() {
                    "Your answer…"
                } else {
                    "Something else, or more detail, if you like…"
                };
                cx.new(|cx| InputState::new(window, cx).placeholder(hint))
            })
            .collect();
        self.answer_draft =
            Some(AnswerDraft { ticket: t.id().to_string(), questions: qs.clone(), picks: vec![None; qs.len()], notes });
    }

    pub(super) fn send_answers(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(d) = &self.answer_draft else { return };
        let answers = d
            .picks
            .iter()
            .zip(&d.notes)
            .map(|(choice, note)| Answer { choice: *choice, note: note.read(cx).value().trim().to_string() })
            .collect();
        let note = self.reply_text(cx);
        self.act(HumanAction::AnswerQuestions { answers, note }, window, cx);
    }

    /// The refiner's questions as cards: click an option, or type an answer.
    pub(super) fn render_questions(&self, d: &AnswerDraft, c: Colors, cx: &mut Context<Self>) -> Div {
        let n = d.questions.len();
        let answered =
            (0..n).filter(|&i| d.picks[i].is_some() || !d.notes[i].read(cx).value().trim().is_empty()).count();
        let mut list = v_flex().gap_3();
        for (i, q) in d.questions.iter().enumerate() {
            let mut opts = v_flex().gap_1();
            for (j, o) in q.options.iter().enumerate() {
                let on = d.picks[i] == Some(j);
                opts = opts.child(
                    h_flex()
                        .id(SharedString::from(format!("q{i}-o{j}")))
                        .gap_2()
                        .px_2()
                        .py_1()
                        .rounded_md()
                        .border_1()
                        .border_color(if on { c.ring } else { c.border })
                        .when(on, |d| d.bg(c.active))
                        .cursor_pointer()
                        .hover(|s| s.bg(c.active))
                        .on_click(cx.listener(move |this, _, _, cx| {
                            if let Some(d) = &mut this.answer_draft {
                                // Clicking the picked option again clears it.
                                d.picks[i] = if d.picks[i] == Some(j) { None } else { Some(j) };
                            }
                            cx.notify();
                        }))
                        .child(div().flex_none().child(if on { "●" } else { "○" }))
                        .child(div().flex_1().min_w_0().child(o.clone()))
                        .when(j == 0, |d| {
                            d.child(div().flex_none().t_tertiary().text_color(c.done).child("recommended"))
                        }),
                );
            }
            list = list.child(
                v_flex()
                    .gap_2()
                    .p_3()
                    .rounded_md()
                    .border_1()
                    .border_color(c.border)
                    .bg(c.surface)
                    .child(div().t_tertiary().text_color(c.fg2).child(format!("QUESTION {} OF {n}", i + 1)))
                    .child(div().font_weight(FontWeight::BOLD).child(q.question.clone()))
                    .when(!q.why.is_empty(), |d| d.child(div().t_tertiary().text_color(c.fg2).child(q.why.clone())))
                    .child(opts)
                    .child(Input::new(&d.notes[i])),
            );
        }
        let any_options = d.questions.iter().any(|q| !q.options.is_empty());
        v_flex()
            .gap_2()
            .child(
                h_flex()
                    .gap_2()
                    .child(
                        div()
                            .text_color(c.needs_you)
                            .child(format!("The refiner has {n} question{} for you.", if n == 1 { "" } else { "s" })),
                    )
                    .child(div().flex_1())
                    .child(div().t_tertiary().text_color(c.fg2).child(format!("{answered}/{n} answered"))),
            )
            .child(
                div().t_tertiary().text_color(c.fg2).child("Anything you skip goes with the refiner's recommendation."),
            )
            .child(list)
            .child(div().t_tertiary().text_color(c.fg2).child("Anything else the refiner should know?"))
            .child(Textarea::new(&self.reply))
            .child(
                h_flex()
                    .gap_2()
                    .child(
                        Button::new("send-answers")
                            .primary()
                            .label("Send answers")
                            .on_click(cx.listener(|this, _, window, cx| this.send_answers(window, cx))),
                    )
                    .when(any_options, |d| {
                        d.child(Button::new("pick-recommended").label("Pick all recommended").on_click(cx.listener(
                            |this, _, _, cx| {
                                if let Some(d) = &mut this.answer_draft {
                                    for (q, pick) in d.questions.iter().zip(d.picks.iter_mut()) {
                                        if pick.is_none() && !q.options.is_empty() {
                                            *pick = Some(0);
                                        }
                                    }
                                }
                                cx.notify();
                            },
                        )))
                    }),
            )
    }

    /// The selected ticket: status-specific actions, then its content and live log.
    pub(super) fn render_detail(&self, s: &Session, t: &Ticket, c: Colors, cx: &mut Context<Self>) -> AnyElement {
        let status = t.meta.status;
        let running = s.running.get(t.id());
        let mut actions = v_flex().gap_2();

        // Nothing to decide while an agent works: the header says who and what,
        // and its live output is in the dock below.
        if running.is_none() {
            match status {
                Status::NeedsHuman => {
                    if let Some(e) = &t.meta.escalation {
                        let raised = e.raised_by.map_or("dibber", |r| r.as_str());
                        let mut opts = v_flex().gap_1();
                        for (i, o) in e.options.iter().enumerate() {
                            opts = opts.children(self.render_look(s, t, &o.label, 200., c));
                            let label = if i == 0 { format!("Recommended: {}", o.label) } else { o.label.clone() };
                            opts = opts.child(
                                v_flex()
                                    .child({
                                        let b = Button::new(SharedString::from(format!("opt-{i}")))
                                            .label(label)
                                            .on_click(cx.listener(move |this, _, window, cx| {
                                                let note = this.reply_text(cx);
                                                this.act(
                                                    HumanAction::ResolveEscalation { choice: Some(i), note },
                                                    window,
                                                    cx,
                                                )
                                            }));
                                        if i == 0 { b.primary() } else { b }
                                    })
                                    .when(!o.tradeoff.is_empty(), |d| {
                                        d.child(div().t_tertiary().text_color(c.fg2).child(o.tradeoff.clone()))
                                    }),
                            );
                        }
                        actions = actions
                            .child(
                                div()
                                    .t_tertiary()
                                    .text_color(c.needs_you)
                                    .child(format!("ESCALATED BY {}", raised.to_uppercase())),
                            )
                            .child(div().child(e.summary.clone()))
                            .child(div().font_weight(FontWeight::BOLD).child(e.decision.clone()))
                            .child(opts)
                            .when(!e.assumptions.is_empty(), |d| {
                                d.child(
                                    div().t_tertiary().text_color(c.fg2).child(format!(
                                        "If you say “use your judgement”: {}",
                                        e.assumptions.join("; ")
                                    )),
                                )
                            })
                            .child(Textarea::new(&self.reply))
                            .child(div().t_tertiary().text_color(c.fg2).child(format!(
                                "Not sure? Type a question and ask the {}. If you pick an option instead, your text \
                                 goes with it.",
                                workflow::chat_role(t).as_str()
                            )))
                            .child(
                                h_flex()
                                    .gap_2()
                                    .child(
                                        Button::new("chat")
                                            .label(format!("Ask the {}", workflow::chat_role(t).as_str()))
                                            .on_click(cx.listener(|this, _, window, cx| {
                                                let text = this.reply_text(cx);
                                                if !text.is_empty() {
                                                    this.act(HumanAction::Chat { text }, window, cx)
                                                }
                                            })),
                                    )
                                    .child(Button::new("judgement").label("Use your judgement").on_click(cx.listener(
                                        |this, _, window, cx| {
                                            let note = this.reply_text(cx);
                                            this.act(HumanAction::ResolveEscalation { choice: None, note }, window, cx)
                                        },
                                    ))),
                            );
                    }
                }
                Status::AwaitingUser if self.answer_draft.as_ref().is_some_and(|d| d.ticket == t.id()) => {
                    if let Some(d) = &self.answer_draft {
                        actions = actions.child(self.render_questions(d, c, cx));
                    }
                }
                Status::AwaitingUser => {
                    actions = actions
                        .child(
                            div()
                                .text_color(c.needs_you)
                                .child("The refiner has questions for you. They're in the Conversation below."),
                        )
                        .child(Textarea::new(&self.reply))
                        .child(h_flex().gap_2().child(Button::new("answer").primary().label("Send answer").on_click(
                            cx.listener(|this, _, window, cx| {
                                let text = this.reply_text(cx);
                                if !text.is_empty() {
                                    this.act(HumanAction::Answer { text }, window, cx)
                                }
                            }),
                        )));
                }
                Status::SpecReview => {
                    // An empty proposal closes the request: say so on the button.
                    let nothing = workflow::parse_proposal(t).is_ok_and(|d| d.is_empty());
                    let (hint, label) = if nothing {
                        ("The refiner found nothing left to build. Approving closes this request.", "Close as done")
                    } else {
                        ("Review the spec and proposed tickets below.", "Approve spec")
                    };
                    actions = actions
                        .child(div().text_color(c.needs_you).child(hint))
                        .child(Button::new("approve-spec").primary().label(label).on_click(cx.listener(
                            |this, _, window, cx| {
                                let note = this.reply_text(cx);
                                this.act(HumanAction::ApproveSpec { note }, window, cx)
                            },
                        )))
                        .child(Textarea::new(&self.reply))
                        .child(h_flex().gap_2().child(
                            Button::new("reject-spec").label("Send back with feedback").on_click(cx.listener(
                                |this, _, window, cx| {
                                    let comment = this.reply_text(cx);
                                    this.act(HumanAction::RejectSpec { comment }, window, cx)
                                },
                            )),
                        ));
                }
                Status::MergeReview => {
                    actions = actions
                        .child(div().text_color(c.needs_you).child("The reviewer approved this. Merge it?"))
                        .children(inbox::conflict_line(t).map(|line| div().text_color(c.fg2).child(line)))
                        .child(
                            Button::new("review-changes-open")
                                .primary()
                                .label("Review changes")
                                .on_click(cx.listener(|this, _, window, cx| this.open_review(window, cx))),
                        )
                        .child(Button::new("approve-merge").label("Approve merge").on_click(cx.listener(
                            |this, _, window, cx| {
                                let action = inbox::approve_merge(&this.reply_text(cx));
                                this.act(action, window, cx)
                            },
                        )))
                        .child(Textarea::new(&self.reply))
                        .child(Button::new("pm-changes").label("Request changes").on_click(cx.listener(
                            |this, _, window, cx| {
                                let comment = this.reply_text(cx);
                                if !comment.is_empty() {
                                    this.act(HumanAction::RequestChanges { comment }, window, cx)
                                }
                            },
                        )));
                }
                Status::Merging => {
                    if let Some(url) = t.meta.pr.clone() {
                        actions = actions
                            .child(div().text_color(c.fg2).child("Waiting for the pull request to be merged."))
                            .child(
                                h_flex()
                                    .gap_2()
                                    .child(
                                        Button::new("open-pr")
                                            .primary()
                                            .label("Open pull request")
                                            .on_click(move |_, _, cx| cx.open_url(&url)),
                                    )
                                    .child(Button::new("check-pr").label("Check now").on_click(cx.listener(
                                        |this, _, _, cx| {
                                            if let Some(s) = this.session() {
                                                s.send(Command::Reload);
                                            }
                                            cx.notify();
                                        },
                                    ))),
                            );
                    }
                }
                Status::Backlog => {
                    // A skill proposal commits its change to `.agents/skills/` and merges it; anything else becomes work.
                    let (label, tip) = match (&t.meta.skill, &t.meta.setup) {
                        (Some(s), _) => (
                            s.action.label(),
                            "Commits this change to .agents/skills/ and merges it. Edit the draft file first if you want changes.",
                        ),
                        _ if t.meta.trust.is_some() => (
                            "Loosen this gate",
                            "Saves the new setting to .dibber/project.toml. Dismiss the card to keep the gate as it is.",
                        ),
                        (None, Some(_)) => (
                            "Apply this setup",
                            "Saves these settings to .dibber/project.toml. Anything you already set stays.",
                        ),
                        (None, None) => ("Promote", "Move it onto the board as work"),
                    };
                    actions =
                        actions.child(h_flex().gap_2().child(
                            Button::new("promote").primary().label(label).tooltip(tip).on_click(
                                cx.listener(|this, _, window, cx| this.act(HumanAction::Promote, window, cx)),
                            ),
                        ));
                }
                Status::Acceptance => {
                    let ask = match t.meta.walkthrough.as_ref() {
                        None => "Its tickets are done. The tester will walk through its scenarios next.".to_string(),
                        Some(d) if d.error.is_some() => {
                            "The walkthrough couldn't run. The card below says why. Did the request work anyway?"
                                .to_string()
                        }
                        Some(d) => {
                            format!("{} of {} scenarios passed the walkthrough. Did it work?", d.passed, d.total)
                        }
                    };
                    actions = actions
                        .child(div().text_color(c.needs_you).child(ask))
                        .child(
                            Button::new("accept")
                                .primary()
                                .label("It works")
                                .on_click(cx.listener(|this, _, window, cx| this.act(HumanAction::Accept, window, cx))),
                        )
                        .child(Textarea::new(&self.reply))
                        .child(
                            h_flex()
                                .gap_2()
                                .child(
                                    Button::new("reply-walkthrough")
                                        .label("Send as a follow-up request")
                                        .tooltip("Closes this request and files your reply as a new one")
                                        .on_click(cx.listener(|this, _, window, cx| {
                                            let text = this.reply_text(cx);
                                            if !text.is_empty() {
                                                this.act(HumanAction::Reply { text }, window, cx)
                                            }
                                        })),
                                )
                                .when(t.meta.walkthrough.is_some(), |d| {
                                    d.child(
                                        Button::new("rerun-walkthrough")
                                            .ghost()
                                            .label("Walk through it again")
                                            .on_click(cx.listener(|this, _, window, cx| {
                                                this.act(HumanAction::RerunWalkthrough, window, cx)
                                            })),
                                    )
                                }),
                        );
                }
                _ => {}
            }
        }

        // What waits on you stands out from the rest of the ticket.
        let actions = if waits_on_human(t) && running.is_none() {
            v_flex()
                .p(px(space::M))
                .gap(px(space::S))
                .rounded(px(radius::M))
                .border_1()
                .border_color(c.needs_you.opacity(0.5))
                .bg(c.tint(c.needs_you))
                .child(
                    h_flex()
                        .gap(px(space::TIGHT))
                        .child(div().size(px(size::DOT)).rounded_full().bg(c.needs_you))
                        .child(div().t_strong().text_color(c.needs_you).child("For you")),
                )
                .child(actions)
        } else {
            actions
        };

        // Ticket content: every section as markdown, with the machine-readable
        // JSON hidden. Conversations read as chat turns. Screenshots get their
        // own gallery, right under the decisions.
        let tab = self.detail_tab;
        let gallery = (tab == DetailTab::Overview).then(|| self.render_screenshots(s, t, c)).flatten();
        let images = (tab == DetailTab::Overview).then(|| self.render_images(s, t, c)).flatten();
        let mut body = v_flex().gap(px(space::XL));
        if tab == DetailTab::Checks {
            body = body.child(render_checks(t, c));
        }
        for sec in t
            .sections
            .iter()
            .filter(|sec| DetailTab::of_section(&sec.heading) == tab)
            .filter(|sec| gallery.is_none() || sec.heading != sections::SCREENSHOTS)
            .filter(|sec| images.is_none() || sec.heading != sections::IMAGES)
        {
            let text = match sec.body.find("```json") {
                Some(i) => sec.body[..i].trim_end(),
                None => sec.body.as_str(),
            };
            let text = match sec.heading.as_str() {
                sections::CONVERSATION if status == Status::AwaitingUser => {
                    Question::without_open(text, &t.meta.questions)
                }
                _ => text,
            };
            if text.trim().is_empty() {
                continue;
            }
            let id = format!("{}-{}", t.id(), sec.heading);
            let content = if sec.heading == sections::CONVERSATION || sec.heading == sections::ESCALATIONS {
                render_turns(&id, text, c)
            } else {
                markdown(&id, text)
            };
            body = body.child(
                v_flex()
                    .gap(px(space::S))
                    .child(
                        div()
                            .t_secondary()
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(c.fg2)
                            .child(sec.heading.clone()),
                    )
                    .child(content),
            );
        }
        let timeline = (tab == DetailTab::Activity).then(|| self.render_timeline(s, t, c, cx)).flatten();
        let ask = self.render_ticket_ask(t, c, cx);

        let dock = self.render_agent_dock(s, t, c, cx);

        let meta = [
            Some(match t.meta.kind {
                Kind::Request => "Request".to_string(),
                k => format!("{k:?}"),
            }),
            Some(status_label(status)),
            t.meta.size.map(|s| format!("Size {s:?}")),
            t.meta.goal.clone().map(|g| format!("Goal {g}")),
            t.meta.priority.as_ref().and_then(|p| p.rank_override).map(|r| format!("Pinned #{r}")),
            t.meta.parent.clone().map(|p| format!("Part of {p}")),
            (!t.meta.depends_on.is_empty()).then(|| format!("After {}", t.meta.depends_on.join(", "))),
        ]
        .into_iter()
        .flatten()
        .collect::<Vec<_>>()
        .join(" · ");

        let can_review = t.meta.branch.is_some() && !matches!(status, Status::Done | Status::Dismissed | Status::Todo);
        let detail_tip = {
            let mut tip = vec![];
            if !matches!(status, Status::Done | Status::Dismissed) {
                tip.push(format!("Priority {}", priority::score(t, &s.priority).reason));
            }
            if let Some(b) = &t.meta.branch {
                tip.push(format!("Branch {b}"));
            }
            if let Some(tier) = &t.meta.tier {
                tip.push(format!("Model tier {tier}"));
            }
            tip.join("\n")
        };
        let when = [s.eta_line(t.id()), s.time_line(t.id())].into_iter().flatten().collect::<Vec<_>>().join(" · ");
        let tab_button = |which: DetailTab| {
            Button::new(SharedString::from(format!("detail-tab-{}", which.label())))
                .small()
                .ghost()
                .when(tab == which, |b| b.selected(true))
                .label(which.label())
                .on_click(cx.listener(move |this, _, _, cx| {
                    this.detail_tab = which;
                    cx.notify();
                }))
        };
        let tabs = h_flex()
            .pt(px(space::XS))
            .gap(px(space::HAIR))
            .child(tab_button(DetailTab::Overview))
            .child(tab_button(DetailTab::Checks))
            .child(tab_button(DetailTab::Activity));
        let pinned = t.meta.priority.as_ref().is_some_and(|p| p.rank_override.is_some());
        let unpin_id = t.id().to_string();
        let restore_id = t.id().to_string();
        let ask_again_id = t.id().to_string();
        let is_request = t.meta.kind == Kind::Request;
        let can_dismiss = running.is_none() && workflow::dismissable(status);
        let open_kids: Vec<&str> = s
            .tickets
            .values()
            .filter(|k| k.meta.parent.as_deref() == Some(t.id()))
            .filter(|k| !matches!(k.meta.status, Status::Done | Status::Dismissed))
            .map(|k| k.id())
            .collect();
        let dismiss_tip = if open_kids.is_empty() {
            "Close this without doing it. Your reply becomes the reason.".to_string()
        } else {
            format!("Close this request and its open tickets {} without doing them.", open_kids.join(", "))
        };

        // Three stacked regions with stable heights, so streaming output never
        // moves the rest of the window:
        //   header and tabs (fixed)  ·  the open tab (scrolls)  ·  agent dock (fixed height)
        v_flex()
            .w(px(DETAIL_WIDTH))
            .h_full()
            .flex_none()
            .bg(c.raised)
            .border_l_1()
            .border_color(c.border)
            .child(
                v_flex()
                    .flex_none()
                    .px(px(space::L))
                    .pt(px(space::M))
                    .gap(px(space::S))
                    .border_b_1()
                    .border_color(c.border)
                    .child(
                        h_flex()
                            .gap(px(space::S))
                            .child(div().t_secondary().text_color(c.fg3).child(t.id().to_string()))
                            .when(t.meta.archived, |d| d.child(div().t_secondary().text_color(c.fg3).child("Archived")))
                            .child(div().flex_1())
                            .when(
                                t.meta.branch.is_some() && !matches!(t.meta.status, Status::Done | Status::Dismissed),
                                |d| d.child(self.render_run_controls(s, Some(t.id()), cx)),
                            )
                            .when(can_review, |d| {
                                d.child(
                                    Button::new("view-changes")
                                        .small()
                                        .ghost()
                                        .label("Review changes")
                                        .tooltip("Ctrl+Shift+D")
                                        .on_click(cx.listener(|this, _, window, cx| this.open_review(window, cx))),
                                )
                            })
                            .when(pinned, |d| {
                                d.child(
                                    Button::new("unpin-rank")
                                        .ghost()
                                        .small()
                                        .label("Unpin")
                                        .tooltip("Go back to ordering by score")
                                        .on_click(cx.listener(move |this, _, _, _| {
                                            this.send(Command::SetRanks(vec![(unpin_id.clone(), None)]))
                                        })),
                                )
                            })
                            .when(can_dismiss && is_request, |d| {
                                d.child(
                                    Button::new("ask-again")
                                        .ghost()
                                        .small()
                                        .label("Ask again")
                                        .tooltip("Start this request over from what you first asked")
                                        .on_click(cx.listener(move |this, _, _, _| {
                                            this.send(Command::AskAgain { ticket: ask_again_id.clone() })
                                        })),
                                )
                            })
                            .when(can_dismiss, |d| d.child(self.dismiss_button(dismiss_tip, cx)))
                            .when(status == Status::Dismissed && !t.meta.archived, |d| {
                                d.child(
                                    Button::new("reopen-ticket")
                                        .ghost()
                                        .small()
                                        .label("Reopen")
                                        .tooltip(if is_request {
                                            "Send it back to the refiner as a new request."
                                        } else {
                                            "Put it back in the backlog. Its branch keeps the work so far."
                                        })
                                        .on_click(
                                            cx.listener(|this, _, window, cx| {
                                                this.act(HumanAction::Reopen, window, cx)
                                            }),
                                        ),
                                )
                            })
                            .when(t.meta.archived, |d| {
                                d.child(
                                    Button::new("restore-ticket")
                                        .ghost()
                                        .small()
                                        .label("Restore")
                                        .tooltip("Put it back on the board")
                                        .on_click(cx.listener(move |this, _, _, _| {
                                            this.send(Command::Restore { ticket: restore_id.clone() })
                                        })),
                                )
                            })
                            .child(Button::new("close-detail").ghost().small().label("Close").on_click(cx.listener(
                                |this, _, _, cx| {
                                    this.selected = None;
                                    cx.notify();
                                },
                            ))),
                    )
                    .child(div().t_title().child(t.meta.title.clone()))
                    .child(self.render_glance(s, t, c))
                    .child(
                        div()
                            .id("detail-meta")
                            .t_secondary()
                            .text_color(c.fg2)
                            .when(!detail_tip.is_empty(), |d| {
                                d.tooltip(move |window, cx| Tooltip::new(detail_tip.clone()).build(window, cx))
                            })
                            .child(meta),
                    )
                    .when(!when.is_empty(), |d| d.child(div().t_secondary().text_color(c.fg3).child(when)))
                    .child(tabs)
                    .child(div().h(px(space::S))),
            )
            .child(
                v_flex()
                    .id(SharedString::from(format!("detail-body-{}-{}", t.id(), tab.label())))
                    .flex_1()
                    .min_h_0()
                    .overflow_y_scroll()
                    .p(px(space::L))
                    .gap(px(space::XL))
                    .when(tab == DetailTab::Overview, |d| {
                        d.child(actions)
                            .children(self.render_epic_tickets(s, t, c, cx))
                            .children(images)
                            .children(gallery)
                    })
                    .child(body)
                    .children(timeline),
            )
            .child(ask)
            .children(dock)
            .into_any_element()
    }

    /// Who has the ticket and one sentence about where it stands.
    fn render_glance(&self, s: &Session, t: &Ticket, c: Colors) -> AnyElement {
        let g = glance::glance(t, people::running_role(s, t.id()), s.epic_progress(t.id()));
        let live = s.running.get(t.id()).map(|p| format!("{} · {}", elapsed(p.started), p.activity));
        h_flex()
            .gap_2()
            .py_1()
            .items_center()
            .children(people::for_who(g.who, c, 22.))
            .child(
                div()
                    .t_secondary()
                    .font_weight(FontWeight::MEDIUM)
                    .text_color(match g.who {
                        glance::Who::You => c.needs_you,
                        _ if g.working => c.working,
                        _ => c.fg,
                    })
                    .child(g.headline),
            )
            .when_some(live, |d, l| {
                d.child(div().flex_1().min_w_0().t_tertiary().text_color(c.fg2).truncate().child(l))
            })
            .into_any_element()
    }

    /// An epic's tickets: a progress bar, then one row per ticket with who has
    /// it. Click a row to open that ticket.
    fn render_epic_tickets(&self, s: &Session, t: &Ticket, c: Colors, cx: &mut Context<Self>) -> Option<AnyElement> {
        let mut kids: Vec<&Ticket> = s.tickets.values().filter(|k| k.meta.parent.as_deref() == Some(t.id())).collect();
        if kids.is_empty() {
            return None;
        }
        kids.sort_by(|a, b| a.id().cmp(b.id()));
        let (done, total) = s.epic_progress(t.id());
        let mut list = v_flex().gap_1();
        for k in kids {
            let g = glance::glance(k, people::running_role(s, k.id()), (0, 0));
            let id = k.id().to_string();
            let closed = matches!(k.meta.status, Status::Done | Status::Dismissed);
            list = list.child(
                h_flex()
                    .id(SharedString::from(format!("epic-kid-{id}")))
                    .gap_2()
                    .px_2()
                    .py_1()
                    .rounded_md()
                    .cursor_pointer()
                    .hover(|d| d.bg(c.hover))
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.selected = Some(id.clone());
                        cx.notify();
                    }))
                    .child(div().w(px(18.)).flex_none().children(people::for_who(g.who, c, 18.)))
                    .child(div().w(px(46.)).flex_none().t_tertiary().text_color(c.fg2).child(k.id().to_string()))
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .truncate()
                            .t_secondary()
                            .when(closed, |d| d.text_color(c.fg2).line_through())
                            .child(k.meta.title.clone()),
                    )
                    .child(div().flex_none().t_tertiary().text_color(c.fg2).child(status_label(k.meta.status))),
            );
        }
        Some(
            v_flex()
                .gap_2()
                .child(
                    h_flex()
                        .gap_2()
                        .child(div().t_tertiary().font_weight(FontWeight::BOLD).text_color(c.fg2).child("TICKETS"))
                        .child(div().t_tertiary().text_color(c.fg2).child(format!("{done} of {total} done"))),
                )
                .child(progress_bar(done, total, c))
                .child(list)
                .into_any_element(),
        )
    }

    /// The ticket's history from metrics, decisions and runs: the latest few
    /// rows, or all of them. Click a row to see more.
    fn render_timeline(&self, s: &Session, t: &Ticket, c: Colors, cx: &mut Context<Self>) -> Option<AnyElement> {
        let entries = self.timeline_for(&s.repo, t.id());
        if entries.is_empty() {
            return None;
        }
        let all = self.timeline_all;
        let shown = if all { &entries[..] } else { &entries[entries.len().saturating_sub(5)..] };
        let mut rows = v_flex().gap_0p5();
        for (i, e) in shown.iter().enumerate() {
            let open = self.timeline_open.as_ref().is_some_and(|(id, at)| id == t.id() && *at == e.at);
            let key = (t.id().to_string(), e.at);
            let who = match &e.who {
                timeline::Actor::You => ("You".to_string(), people::you(c, 16.)),
                timeline::Actor::Dibber => ("Dibber".to_string(), people::dibber(c, 16.)),
                timeline::Actor::Agent(r) => (glance_role_name(r), people::agent(r, 16.)),
            };
            let when = e.at.with_timezone(&chrono::Local).format("%b %-d %H:%M").to_string();
            let tokens = (e.tokens > 0).then(|| format!("{}k tokens", e.tokens.div_ceil(1000)));
            let run = e.run.clone();
            rows = rows.child(
                v_flex()
                    .id(SharedString::from(format!("tl-{i}")))
                    .px_2()
                    .py_1()
                    .rounded_md()
                    .cursor_pointer()
                    .hover(|d| d.bg(c.hover))
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.timeline_open =
                            if this.timeline_open.as_ref() == Some(&key) { None } else { Some(key.clone()) };
                        cx.notify();
                    }))
                    .child(
                        h_flex()
                            .gap_2()
                            .items_center()
                            .child(who.1)
                            .child(div().w(px(84.)).flex_none().t_tertiary().text_color(c.fg2).child(when))
                            .child(
                                div()
                                    .flex_1()
                                    .min_w_0()
                                    .truncate()
                                    .t_secondary()
                                    .child(format!("{} · {}", who.0, e.text)),
                            )
                            .when_some(tokens, |d, tk| {
                                d.child(div().flex_none().t_tertiary().text_color(c.fg2).child(tk))
                            }),
                    )
                    .when(open, |d| {
                        d.child(
                            v_flex()
                                .pl(px(26.))
                                .pt_1()
                                .gap_1()
                                .when_some(e.detail.clone(), |d, x| d.child(markdown(&format!("tl-detail-{i}"), &x)))
                                .when_some(run, |d, path| {
                                    let url = format!(
                                        "file:///{}",
                                        path.to_string_lossy().replace('\\', "/").trim_start_matches('/')
                                    );
                                    d.child(
                                        Button::new(SharedString::from(format!("tl-run-{i}")))
                                            .xsmall()
                                            .link()
                                            .label("Open this run's log")
                                            .on_click(move |_, _, cx| cx.open_url(&url)),
                                    )
                                }),
                        )
                    }),
            );
        }
        let more = entries.len() > 5;
        Some(
            v_flex()
                .gap_1()
                .child(
                    h_flex()
                        .gap_2()
                        .child(div().t_tertiary().font_weight(FontWeight::BOLD).text_color(c.fg2).child("TIMELINE"))
                        .when(more, |d| {
                            d.child(
                                Button::new("tl-all")
                                    .xsmall()
                                    .link()
                                    .label(if all {
                                        "Show latest".to_string()
                                    } else {
                                        format!("Show all {}", entries.len())
                                    })
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.timeline_all = !this.timeline_all;
                                        cx.notify();
                                    })),
                            )
                        }),
                )
                .child(rows)
                .into_any_element(),
        )
    }

    /// The ticket's history, read from disk at most every few seconds.
    fn timeline_for(&self, repo: &std::path::Path, id: &str) -> Vec<timeline::Entry> {
        let mut cache = self.timeline_cache.borrow_mut();
        let fresh = cache.as_ref().is_some_and(|(cid, at, _)| cid == id && at.elapsed() < Duration::from_secs(5));
        if !fresh {
            *cache = Some((id.to_string(), Instant::now(), timeline::for_ticket(repo, id)));
        }
        cache.as_ref().map(|(_, _, e)| e.clone()).unwrap_or_default()
    }

    /// "Ask about this ticket": one line under the ticket; the answer comes in
    /// the project chat, which opens with the question.
    fn render_ticket_ask(&self, t: &Ticket, c: Colors, cx: &mut Context<Self>) -> AnyElement {
        let _ = t;
        h_flex()
            .flex_none()
            .px_4()
            .py_2()
            .gap_2()
            .border_t_1()
            .border_color(c.border)
            .child(div().flex_1().child(Input::new(&self.ticket_ask).small()))
            .child(
                Button::new("ticket-ask-send")
                    .small()
                    .label("Ask")
                    .on_click(cx.listener(|this, _, window, cx| this.ask_about_ticket(window, cx))),
            )
            .into_any_element()
    }

    /// Send the ticket question to the project chat, naming the ticket.
    pub(super) fn ask_about_ticket(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let q = self.ticket_ask.read(cx).value().trim().to_string();
        let Some(id) = self.selected.clone() else { return };
        if q.is_empty() {
            return;
        }
        let title = self.session().and_then(|s| s.tickets.get(&id)).map(|t| t.meta.title.clone()).unwrap_or_default();
        self.ticket_ask.update(cx, |st, cx| st.set_value("", window, cx));
        self.show_ask = true;
        self.send_question(Some(format!("About {id} “{title}”: {q}")), window, cx);
    }

    /// The latest round of before/after screenshots, side by side. Click one
    /// to open it full size.
    pub(super) fn render_screenshots(&self, s: &Session, t: &Ticket, c: Colors) -> Option<AnyElement> {
        let (round, shots) = shots::parse_section(t.section(sections::SCREENSHOTS)?).pop()?;
        if shots.is_empty() {
            return None;
        }
        let picture = |id: String, label: &str, path: &Option<String>| -> AnyElement {
            let caption = div().t_tertiary().text_color(c.fg2).child(label.to_string());
            match path.as_ref().map(|p| s.repo.join(p)).filter(|p| p.is_file()) {
                Some(file) => {
                    let url = format!("file:///{}", file.to_string_lossy().replace('\\', "/").trim_start_matches('/'));
                    v_flex()
                        .id(SharedString::from(id))
                        .flex_1()
                        .min_w_0()
                        .gap_1()
                        .cursor_pointer()
                        .on_click(move |_, _, cx| cx.open_url(&url))
                        .child(caption)
                        // An image that is as wide as its column keeps the height of the
                        // file, so the box gets the picture's shape instead.
                        .child(
                            div()
                                .w_full()
                                .aspect_ratio(png_shape(&file))
                                .border_1()
                                .border_color(c.border)
                                .child(img(file).size_full()),
                        )
                        .into_any_element()
                }
                None => v_flex()
                    .flex_1()
                    .min_w_0()
                    .gap_1()
                    .child(caption)
                    .child(div().t_tertiary().text_color(c.fg2).child("(none)"))
                    .into_any_element(),
            }
        };
        let mut list = v_flex().gap_3();
        for (i, shot) in shots.iter().enumerate() {
            list = list.child(
                v_flex()
                    .gap_1()
                    .child(div().t_secondary().font_weight(FontWeight::BOLD).child(shot.name.clone()))
                    .when(!shot.caption.is_empty(), |d| d.child(div().t_secondary().child(shot.caption.clone())))
                    .when(shot.after_failed(), |d| {
                        d.child(
                            div()
                                .t_tertiary()
                                .text_color(c.broken)
                                .child("This screenshot failed on the ticket's branch, so it doesn't show the change."),
                        )
                    })
                    .child(
                        h_flex()
                            .gap_2()
                            .items_start()
                            .child(picture(format!("shot-{i}-before"), "Before", &shot.before))
                            .child(picture(format!("shot-{i}-after"), "After", &shot.after)),
                    )
                    .when(!shot.note.is_empty(), |d| {
                        d.child(div().t_tertiary().text_color(c.fg2).child(shot.note.clone()))
                    }),
            );
        }
        Some(
            v_flex()
                .gap_2()
                .child(
                    div()
                        .t_tertiary()
                        .font_weight(FontWeight::BOLD)
                        .text_color(c.fg2)
                        .child(format!("SCREENSHOTS · ROUND {round}")),
                )
                .child(list)
                .into_any_element(),
        )
    }

    /// The pictures of a look you can pick, above its button on the card.
    pub(super) fn render_look(&self, s: &Session, t: &Ticket, name: &str, side: f32, c: Colors) -> Option<AnyElement> {
        let samples = t.meta.assets.as_ref()?.choosing()?;
        let i = samples.options.iter().position(|o| o.name == name)?;
        let made = samples.options[i].made.iter().flatten().enumerate();
        let pictures = made.map(|(n, file)| asset_picture(s, t, format!("look-{i}-{n}"), Some(file), side, c));
        Some(h_flex().gap(px(space::M)).pt(px(space::M)).flex_wrap().children(pictures).into_any_element())
    }

    /// The images of an asset ticket: each with where it stands, and the
    /// version every look was about. Click one to open it full size.
    pub(super) fn render_images(&self, s: &Session, t: &Ticket, c: Colors) -> Option<AnyElement> {
        let set = t.meta.assets.as_ref().filter(|_| t.meta.kind == Kind::Asset)?;
        let picture = |id: String, name: Option<&String>| asset_picture(s, t, id, name, 96., c);
        let list = set.items.iter().enumerate().map(|(i, a)| {
            // What was drawn since the last look isn't in the history yet.
            let fresh = a.made.first();
            let looks = a.looks.iter().map(|l| {
                let why = if l.defect.is_empty() { &l.saw } else { &l.defect };
                h_flex()
                    .gap(px(space::M))
                    .items_start()
                    .children(l.image.as_ref().map(|n| picture(format!("image-{i}-{}", l.number), Some(n))))
                    .child(
                        v_flex()
                            .flex_1()
                            .min_w_0()
                            .child(div().t_secondary().child(format!("Look {}: {}", l.number, l.said())))
                            .child(div().t_tertiary().text_color(c.fg2).child(why.clone())),
                    )
            });
            v_flex()
                .gap(px(space::S))
                .child(div().t_secondary().font_weight(FontWeight::BOLD).child(a.path.clone()))
                .child(div().t_tertiary().text_color(c.fg2).child(format!(
                    "{}, {}. {}",
                    a.size(),
                    a.standing(),
                    a.prompt
                )))
                .children(looks)
                .children(fresh.map(|n| picture(format!("image-{i}-new"), Some(n))))
        });
        Some(
            v_flex()
                .gap(px(space::L))
                .child(div().t_secondary().font_weight(FontWeight::SEMIBOLD).text_color(c.fg2).child(sections::IMAGES))
                .when(set.choosing().is_none(), |d| d.child(div().t_secondary().child(format!("Style: {}", set.style))))
                .children(list)
                .into_any_element(),
        )
    }

    /// The agent dock: a one-line status strip plus a scrolling run log of fixed
    /// height. The log follows new output unless you've scrolled up to read.
    pub(super) fn render_agent_dock(
        &self,
        s: &Session,
        t: &Ticket,
        c: Colors,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        let running = s.running.get(t.id());
        let lines = s.logs.get(t.id());
        if running.is_none() && lines.is_none() {
            return None;
        }

        // Collapsed to its status line unless you open it; while the ticket
        // waits on you the decision gets the room.
        let open = self.log_open && !(waits_on_human(t) && running.is_none());
        let h = &self.log_scroll;
        let following = -h.offset().y >= h.max_offset().y - px(40.);
        if following {
            h.scroll_to_bottom();
        }

        // Status strip: always exactly one line; the text is truncated rather than wrapped.
        let (dot, dot_color, status) = match running {
            Some(p) => {
                let quiet = p.last_event.elapsed().as_secs();
                let activity = if quiet >= 30 {
                    format!("No output for {quiet}s. The model may be loading or thinking")
                } else {
                    p.activity.clone()
                };
                (
                    "●",
                    if quiet >= 30 { c.fg2 } else { c.working },
                    if p.role == workflow::Role::Artist {
                        format!("{} · {activity} · {}", p.model, elapsed(p.started))
                    } else {
                        format!(
                            "{} · {} · turn {} · {} · {} · {}k in / {}k out",
                            p.role.as_str(),
                            p.model,
                            p.turn,
                            activity,
                            elapsed(p.started),
                            p.tokens_in / 1000,
                            p.tokens_out / 1000
                        )
                    },
                )
            }
            None => ("○", c.fg2, "Last agent run".to_string()),
        };
        let strip = h_flex()
            .flex_none()
            .h(px(40.))
            .px_3()
            .gap_2()
            .border_b_1()
            .border_color(c.border)
            .child(div().flex_none().text_color(dot_color).child(dot))
            .child(div().flex_1().min_w_0().t_tertiary().truncate().child(status))
            .child(
                Button::new("log-toggle")
                    .ghost()
                    .xsmall()
                    .label(if open { "Hide log ▾" } else { "Show log ▴" })
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.log_open = !this.log_open;
                        this.log_scroll.scroll_to_bottom();
                        cx.notify();
                    })),
            )
            .when(open && !following, |d| {
                d.child(Button::new("log-latest").ghost().xsmall().label("↓ Latest").on_click(cx.listener(
                    |this, _, _, cx| {
                        this.log_scroll.scroll_to_bottom();
                        cx.notify();
                    },
                )))
            })
            .when(running.is_some(), |d| {
                d.child(Button::new("stop").xsmall().danger().label("Stop").on_click(cx.listener(|this, _, _, _| {
                    if let (Some(s), Some(id)) = (this.session(), this.selected.clone()) {
                        s.send(Command::Cancel { ticket: id });
                    }
                })))
            });

        let line = |l: &LogLine| match l {
            LogLine::Info(x) => div().pt_1().font_weight(FontWeight::BOLD).child(x.clone()),
            LogLine::Thinking(x) => div().italic().text_color(c.fg2).child(format!("💭 {}", tail(x, 2000))),
            LogLine::Text(x) => div().child(tail(x, 2000)),
            LogLine::Tool(x) => div().text_color(c.fg2).child(x.clone()),
            LogLine::Output(x) => div().text_color(c.fg2).child(x.clone()),
        };
        let log = div()
            .id(SharedString::from(format!("run-log-{}", t.id())))
            .flex_1()
            .min_h_0()
            .overflow_y_scroll()
            .track_scroll(h)
            .child(v_flex().p_3().gap_1().t_tertiary().font_family("monospace").children({
                let all = lines.map(Vec::as_slice).unwrap_or_default();
                all[all.len().saturating_sub(200)..].iter().map(line)
            }));

        Some(
            v_flex()
                .flex_none()
                .when(open, |d| d.h(relative(0.42)))
                .border_t_1()
                .border_color(if running.is_some() { c.working } else { c.border })
                .bg(c.hover)
                .child(strip)
                .when(open, |d| d.child(log))
                .into_any_element(),
        )
    }
}

/// Markdown, rendered (lists, bold, code, links). Line breaks are kept:
/// agents write one line per step (GIVEN / WHEN / THEN), and CommonMark
/// would otherwise join them into one paragraph.
pub(super) fn markdown(id: &str, text: &str) -> AnyElement {
    div()
        .t_secondary()
        .child(TextView::markdown(SharedString::from(format!("md-{id}")), hard_breaks(text)))
        .into_any_element()
}

/// End each line that continues a paragraph with a hard break ("  "),
/// leaving code fences alone.
pub(super) fn hard_breaks(text: &str) -> String {
    let lines: Vec<&str> = text.lines().collect();
    let mut out = String::with_capacity(text.len() + lines.len() * 2);
    let mut fenced = false;
    for (i, line) in lines.iter().enumerate() {
        if line.trim_start().starts_with("```") {
            fenced = !fenced;
        }
        out.push_str(line);
        let next = lines.get(i + 1).map_or("", |l| l.trim());
        if !fenced && !line.trim().is_empty() && !next.is_empty() && !next.starts_with("```") {
            out.push_str("  ");
        }
        out.push('\n');
    }
    out
}

/// One picture from an asset ticket's folder, framed. Click it to open it full size.
fn asset_picture(s: &Session, t: &Ticket, id: String, name: Option<&String>, side: f32, c: Colors) -> AnyElement {
    let folder = s.repo.join(dibber_core::config::DIBBER_DIR).join("assets").join(t.id());
    // Mid grey, so that dark and light art both show.
    let frame = h_flex()
        .flex_none()
        .size(px(side))
        .justify_center()
        .overflow_hidden()
        .border_1()
        .border_color(c.border)
        .bg(gpui_kit::rgb(0x808080));
    match name.map(|n| folder.join(format!("{n}.png"))).filter(|p| p.is_file()) {
        Some(file) => {
            let url = format!("file:///{}", file.to_string_lossy().replace('\\', "/").trim_start_matches('/'));
            frame
                .id(SharedString::from(id))
                .cursor_pointer()
                .on_click(move |_, _, cx| cx.open_url(&url))
                .child(img(file).max_w(px(side - 2.)).max_h(px(side - 2.)))
                .into_any_element()
        }
        None => frame.into_any_element(),
    }
}

/// A Conversation or Escalations section as chat turns: an avatar and who
/// spoke, then what they said as markdown. Your turns sit on the right.
fn render_turns(id: &str, text: &str, c: Colors) -> AnyElement {
    let mut list = v_flex().gap_3();
    for (i, turn) in glance::turns(text).into_iter().enumerate() {
        let md = markdown(&format!("{id}-{i}"), &turn.text);
        let Some(speaker) = turn.speaker else {
            list = list.child(md);
            continue;
        };
        let mine = speaker.eq_ignore_ascii_case("you");
        let name = if speaker.eq_ignore_ascii_case("dibber asks") { "Dibber".to_string() } else { speaker.clone() };
        list = list.child(
            h_flex()
                .gap_2()
                .items_start()
                .when(mine, |d| d.flex_row_reverse())
                .child(people::for_speaker(&speaker, c, 22.))
                .child(
                    v_flex()
                        .flex_1()
                        .min_w_0()
                        .gap_1()
                        .px_3()
                        .py_2()
                        .rounded_lg()
                        .bg(if mine { c.active } else { c.surface })
                        .border_1()
                        .border_color(c.border)
                        .child(div().t_tertiary().font_weight(FontWeight::BOLD).text_color(c.fg2).child(name))
                        .child(md),
                ),
        );
    }
    list.into_any_element()
}

/// A thin bar, `done` of `total` filled.
pub(super) fn progress_bar(done: usize, total: usize, c: Colors) -> Div {
    let frac = if total == 0 { 0. } else { done as f32 / total as f32 };
    div()
        .h(px(4.))
        .w_full()
        .rounded_full()
        .bg(c.hover)
        .child(div().h_full().rounded_full().bg(c.done).w(relative(frac)))
}

/// "coder" -> "Coder", "docs_gardener" -> "Docs gardener".
fn glance_role_name(role: &str) -> String {
    let s = role.replace('_', " ");
    let mut ch = s.chars();
    ch.next().map_or(String::new(), |f| f.to_uppercase().chain(ch).collect())
}

/// The ticket panel's tabs.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub(super) enum DetailTab {
    /// What waits on you, then the spec and the conversation.
    #[default]
    Overview,
    /// Is it ready to merge: proof, follow-ups, the review log, the walkthrough.
    Checks,
    /// What happened: the work log, escalations and the timeline.
    Activity,
}

impl DetailTab {
    pub(super) fn label(self) -> &'static str {
        match self {
            DetailTab::Overview => "Overview",
            DetailTab::Checks => "Checks",
            DetailTab::Activity => "Activity",
        }
    }

    /// Which tab a ticket section belongs on.
    fn of_section(heading: &str) -> Self {
        match heading {
            sections::REVIEW_LOG | sections::WALKTHROUGH | sections::FOLLOW_UPS => DetailTab::Checks,
            sections::WORK_LOG | sections::ESCALATIONS | sections::SUMMARY => DetailTab::Activity,
            _ => DetailTab::Overview,
        }
    }
}

/// Merge readiness at a glance: does a test prove the change, and what did
/// the coder and reviewer leave open. (After Conductor's Checks tab.)
fn render_checks(t: &Ticket, c: Colors) -> AnyElement {
    use dibber_core::tdd::Verdict;
    let line = |color: Hsla, title: String, note: String| {
        h_flex()
            .gap(px(space::S))
            .items_start()
            .child(div().flex_none().mt(px(6.)).size(px(size::DOT)).rounded_full().bg(color))
            .child(
                v_flex()
                    .flex_1()
                    .min_w_0()
                    .child(div().t_label().child(title))
                    .when(!note.is_empty(), |d| d.child(div().t_secondary().text_color(c.fg2).child(note))),
            )
    };
    let proof = match t.meta.red_green {
        Some(Verdict::Proven) => line(c.done, "The new tests fail without the change".into(), String::new()),
        Some(Verdict::NotRed) => line(
            c.broken,
            "The new tests don't test the change".into(),
            "They pass without it, so they wouldn't catch a regression.".into(),
        ),
        Some(Verdict::NoTests) => line(c.broken, "No tests were added".into(), String::new()),
        Some(Verdict::Unchecked) | None => line(c.fg3, "Tests not checked yet".into(), String::new()),
    };
    let open: Vec<_> = t.meta.follow_ups.iter().filter(|l| l.status == dibber_core::ticket::LeadStatus::Open).collect();
    let mut leads = v_flex().gap(px(space::S));
    for l in &open {
        let place = match (&l.file, l.line) {
            (Some(f), Some(n)) => format!("{f}:{n} · "),
            (Some(f), None) => format!("{f} · "),
            _ => String::new(),
        };
        leads = leads.child(line(
            if l.risk { c.broken } else { c.fg3 },
            l.title.clone(),
            format!("{place}from the {}{}", l.from, if l.risk { " · flagged as a risk" } else { "" }),
        ));
    }
    v_flex()
        .gap(px(space::M))
        .child(div().t_secondary().font_weight(FontWeight::SEMIBOLD).text_color(c.fg2).child("Proof"))
        .child(proof)
        .child(
            div().pt(px(space::S)).t_secondary().font_weight(FontWeight::SEMIBOLD).text_color(c.fg2).child(
                if open.is_empty() { "Nothing left open".to_string() } else { format!("{} left open", open.len()) },
            ),
        )
        .child(leads)
        .into_any_element()
}

/// Width over height of a PNG file, from its first bytes. A screen's shape
/// when it can't be read.
fn png_shape(file: &std::path::Path) -> f32 {
    use std::io::Read;
    let mut head = [0u8; 24];
    let read = std::fs::File::open(file).and_then(|mut f| f.read_exact(&mut head));
    let side = |at: usize| u32::from_be_bytes([head[at], head[at + 1], head[at + 2], head[at + 3]]);
    if read.is_err() || !head.starts_with(b"\x89PNG") || side(16) == 0 || side(20) == 0 {
        return 1.6;
    }
    side(16) as f32 / side(20) as f32
}

#[cfg(test)]
mod tests {
    use super::{hard_breaks, png_shape};

    #[test]
    fn keeps_scenario_lines_apart_but_not_code_or_paragraph_gaps() {
        let md = "Scenario: Run counted\nGIVEN a player\nWHEN it ends\n\nNext\n```\nlet a = 1;\nlet b = 2;\n```";
        let out = hard_breaks(md);
        assert!(out.starts_with("Scenario: Run counted  \nGIVEN a player  \nWHEN it ends\n\nNext\n```"), "{out}");
        assert!(out.contains("let a = 1;\nlet b = 2;\n```"), "code fences untouched: {out}");
    }

    #[test]
    fn a_screenshot_keeps_its_shape() {
        let file = std::env::temp_dir().join(format!("dibber-shape-{}.png", std::process::id()));
        let mut png = b"\x89PNG\r\n\x1a\n\0\0\0\rIHDR".to_vec();
        png.extend([0, 0, 1, 0x86, 0, 0, 3, 0x4c]); // 390 x 844, a phone
        std::fs::write(&file, &png).unwrap();
        assert!((png_shape(&file) - 390. / 844.).abs() < 0.001);
        std::fs::write(&file, "not a picture").unwrap();
        assert_eq!(png_shape(&file), 1.6);
        std::fs::remove_file(&file).unwrap();
        assert_eq!(png_shape(&file), 1.6);
    }
}
