//! The intake box, the kanban board and its cards, run controls, and the forecast.

use super::*;
use dibber_core::guide::Example;
use gpui_kit::component::kbd::Kbd;

impl Workspace {
    /// The New request form (Ctrl+N), open only while you write one. A project
    /// without a request always shows it, with examples to start from.
    pub(super) fn render_intake(
        &self,
        first: Option<&'static [Example]>,
        c: Colors,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let title = if first.is_some() { "What should we build first?" } else { "New request" };
        v_flex()
            .mx(px(space::L))
            .mt(px(space::M))
            .p(px(space::M))
            .gap(px(space::S))
            .rounded(px(radius::M))
            .bg(c.surface)
            .border_1()
            .border_color(c.border_strong)
            .on_drop(cx.listener(|this, dropped, window, cx| this.drop_pictures(dropped, window, cx)))
            .child(div().t_strong().child(title))
            .children(first.map(|examples| {
                v_flex()
                    .gap(px(space::S))
                    .child(div().t_secondary().text_color(c.fg2).child(
                        "Say what you want in your own words. Dibber asks about what is unclear, then shows you a \
                         spec to approve before any code is written.",
                    ))
                    .child(
                        h_flex()
                            .flex_wrap()
                            .gap(px(space::S))
                            .child(div().t_secondary().text_color(c.fg2).child("Start from an example:"))
                            .children(examples.iter().map(|e| {
                                Button::new(e.label).small().label(e.label).on_click(cx.listener(
                                    move |this, _, window, cx| {
                                        this.intake_text.update(cx, |s, cx| s.set_value(e.text, window, cx));
                                        window.focus(&this.intake_text.focus_handle(cx), cx);
                                    },
                                ))
                            })),
                    )
            }))
            .child(Input::new(&self.intake_title))
            .child(Textarea::new(&self.intake_text))
            .child(div().t_tertiary().text_color(c.fg2).child("Drop pictures here to show the look you have in mind."))
            .child(
                h_flex()
                    .gap(px(space::S))
                    .justify_end()
                    .when(first.is_none(), |d| {
                        d.child(Button::new("cancel-request").small().ghost().label("Cancel").tooltip("Esc").on_click(
                            cx.listener(|this, _, _, cx| {
                                this.show_intake = false;
                                cx.notify();
                            }),
                        ))
                    })
                    .child(
                        Button::new("submit-request")
                            .small()
                            .primary()
                            .label("Submit request")
                            .on_click(cx.listener(|this, _, window, cx| this.submit_request(window, cx))),
                    ),
            )
            .into_any_element()
    }

    /// Pictures dropped on a request: it names them, and Dibber looks at them
    /// when it plans the look of the project's own (`assets/references.rs`).
    fn drop_pictures(&mut self, dropped: &ExternalPaths, window: &mut Window, cx: &mut Context<Self>) {
        let mut text = self.intake_text.read(cx).value().trim_end().to_string();
        for p in dropped.paths().iter().filter(|p| p.is_file()) {
            text.push_str(&format!("\n{}", p.display()));
        }
        self.intake_text.update(cx, |s, cx| s.set_value(text.trim_start().to_string(), window, cx));
        cx.notify();
    }

    /// Drop `moved` before `before` (or at the end) of `column`: pin the new order.
    pub(super) fn drop_card(
        &mut self,
        moved: &DraggedCard,
        before: Option<&str>,
        column: &'static str,
        cx: &mut Context<Self>,
    ) {
        if moved.column != column || before == Some(moved.id.as_str()) {
            return; // order is per column; dropping on itself changes nothing
        }
        let Some(s) = self.session() else { return };
        let Some((_, statuses)) = COLUMNS.iter().find(|(n, _)| *n == column) else { return };
        let ranks = priority::rerank(&s.column(statuses), &moved.id, before);
        if !ranks.is_empty() {
            self.send(Command::SetRanks(ranks));
        }
        cx.notify();
    }

    pub(super) fn render_card(
        &self,
        s: &Session,
        t: &Ticket,
        column: &'static str,
        c: Colors,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let id = t.id().to_string();
        let reorderable = REORDERABLE.contains(&column);
        let score = matches!(t.meta.status, Status::Backlog | Status::Todo).then(|| priority::score(t, &s.priority));
        let pinned = t.meta.priority.as_ref().and_then(|p| p.rank_override);
        let selected = self.selected.as_deref() == Some(id.as_str());
        let running = s.running.get(&id);
        let needs_you = waits_on_human(t);
        let id_for_click = id.clone();
        // An epic: a request split into tickets.
        let (done, total) = s.epic_progress(&id);
        let epic = t.meta.kind == Kind::Request && total > 0;
        let parent = t.meta.parent.as_ref().map(|p| {
            let title = s.tickets.get(p).map(|pt| pt.meta.title.clone()).unwrap_or_default();
            format!("↳ {p} {title}")
        });
        let g = glance::glance(t, running.map(|p| p.role), (done, total));
        // One badge at most, the one that matters: a proof problem, then
        // epic, then a pinned rank, then a long review (after Geist's badges).
        let badge: Option<(String, Hsla)> = {
            use dibber_core::tdd::Verdict;
            let live = !matches!(t.meta.status, Status::Done | Status::Dismissed);
            match t.meta.red_green.filter(|_| live) {
                Some(Verdict::NotRed) => Some(("Tests don't test it".into(), c.broken)),
                Some(Verdict::NoTests) => Some(("No tests".into(), c.broken)),
                _ if epic => Some(("Epic".into(), c.fg2)),
                _ if t.meta.kind == Kind::Request => Some(("Request".into(), c.fg2)),
                _ => pinned.map(|r| (format!("Pinned #{r}"), c.fg2)).or_else(|| {
                    (t.meta.review_round >= 2).then(|| (format!("Round {}", t.meta.review_round + 1), c.fg2))
                }),
            }
        };
        let tip = {
            let mut tip = vec![status_label(t.meta.status)];
            if let Some(sc) = &score {
                tip.push(format!("Priority {:.1}", sc.score));
            }
            if let Some(p) = &parent {
                tip.push(p.trim_start_matches("↳ ").to_string());
            }
            tip.join("\n")
        };
        v_flex()
            .id(SharedString::from(format!("card-{id}")))
            .px(px(space::M))
            .py(px(10.))
            .gap(px(space::TIGHT))
            .rounded(px(radius::M))
            .border_1()
            .border_color(if selected { c.border_strong } else { c.border })
            .bg(if selected { c.active } else { c.surface })
            .hover(|d| d.border_color(c.border_strong))
            .cursor_pointer()
            .tooltip(move |window, cx| Tooltip::new(tip.clone()).build(window, cx))
            .on_hover({
                let id = id.clone();
                cx.listener(move |this, hovered: &bool, _, _| {
                    if *hovered {
                        this.hovered_card = Some(id.clone());
                    } else if this.hovered_card.as_deref() == Some(id.as_str()) {
                        this.hovered_card = None;
                    }
                })
            })
            .on_click(cx.listener(move |this, _, _, cx| {
                this.selected = Some(id_for_click.clone());
                this.log_scroll.scroll_to_bottom();
                cx.notify();
            }))
            .when(reorderable, |d| {
                let drag = DraggedCard { id: id.clone(), title: t.meta.title.clone(), column };
                let target = id.clone();
                d.on_drag(drag, |p, _, _, cx| cx.new(|_| p.clone()))
                    .drag_over::<DraggedCard>(move |st, _, _, _| st.border_color(c.ring))
                    .on_drop(
                        cx.listener(move |this, p: &DraggedCard, _, cx| this.drop_card(p, Some(&target), column, cx)),
                    )
            })
            .child(
                h_flex()
                    .gap(px(space::S))
                    .t_tertiary()
                    .text_color(c.fg3)
                    .child(id.clone())
                    .when_some(t.meta.size, |d, size| d.child(format!("{size:?}")))
                    .child(div().flex_1())
                    .when_some(badge, |d, (label, hue)| {
                        d.child(
                            div()
                                .px(px(space::TIGHT))
                                .rounded(px(radius::S))
                                .bg(c.tint(hue))
                                .text_color(hue)
                                .child(label),
                        )
                    }),
            )
            .child(div().t_strong().child(t.meta.title.clone()))
            .when(epic, |d| {
                let epic_id = id.clone();
                d.child(
                    h_flex()
                        .gap_2()
                        .items_center()
                        .child(div().flex_1().child(detail::progress_bar(done, total, c)))
                        .child(
                            div()
                                .id(SharedString::from(format!("epic-filter-{id}")))
                                .flex_none()
                                .t_tertiary()
                                .text_color(c.fg2)
                                .cursor_pointer()
                                .hover(|d| d.text_color(c.fg).underline())
                                .tooltip(|window, cx| {
                                    gpui_kit::component::tooltip::Tooltip::new("Show only this epic's tickets")
                                        .build(window, cx)
                                })
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    cx.stop_propagation();
                                    this.epic_filter = Some(epic_id.clone());
                                    cx.notify();
                                }))
                                .child(format!("{done}/{total} tickets")),
                        ),
                )
            })
            // Who has it, and where it stands.
            .child(
                h_flex().gap(px(space::TIGHT)).items_center().children(people::for_who(g.who, c, 16.)).child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .t_secondary()
                        .truncate()
                        .text_color(if running.is_some() {
                            c.working
                        } else if needs_you {
                            c.needs_you
                        } else {
                            c.fg2
                        })
                        .child(match running {
                            Some(p) => format!("{} · {}", elapsed(p.started), p.activity),
                            None => g.headline,
                        }),
                ),
            )
            // ETAs on requests and stand-alone tickets (an epic's children add up to its own).
            .when_some(t.meta.parent.is_none().then(|| s.eta_line(t.id())).flatten(), |d, eta| {
                d.child(div().t_tertiary().text_color(c.fg3).truncate().child(eta))
            })
            .into_any_element()
    }

    /// With several agents at work: one chip per run, oldest first. Clicking
    /// a ticket's chip opens it (and its live log); a ceremony's, the ceremonies.
    pub(super) fn render_running(&self, s: &Session, c: Colors, cx: &mut Context<Self>) -> AnyElement {
        let mut runs: Vec<_> = s.running.iter().collect();
        runs.sort_by_key(|(_, p)| p.started);
        let mut strip = h_flex().id("running-strip").px_4().py_1().gap_2().overflow_x_scroll();
        strip = strip.child(div().t_tertiary().text_color(c.fg2).child("Working:"));
        for (key, p) in runs {
            let key = key.clone();
            let ceremony = key.strip_prefix("ceremony:").map(str::to_string);
            let label = match (&ceremony, s.tickets.get(&key)) {
                (Some(name), _) => format!("{name} · {}", elapsed(p.started)),
                (None, Some(t)) => format!("{key} {} · {} · {}", p.role.as_str(), elapsed(p.started), t.meta.title),
                (None, None) => format!("{key} · {}", elapsed(p.started)),
            };
            let selected = self.selected.as_deref() == Some(key.as_str());
            strip = strip.child(
                div()
                    .id(SharedString::from(format!("run-{key}")))
                    .px_2()
                    .rounded_md()
                    .border_1()
                    .border_color(if selected { c.ring } else { c.working })
                    .t_tertiary()
                    .max_w(px(320.))
                    .truncate()
                    .cursor_pointer()
                    .child(format!("● {label}"))
                    .on_click(cx.listener(move |this, _, _, cx| {
                        if ceremony.is_some() {
                            this.view = View::Ceremonies;
                        } else {
                            this.view = View::Board;
                            this.selected = Some(key.clone());
                            this.log_scroll.scroll_to_bottom();
                        }
                        cx.notify();
                    })),
            );
        }
        strip.into_any_element()
    }

    pub(super) fn render_board(&self, s: &Session, c: Colors, cx: &mut Context<Self>) -> AnyElement {
        // Lanes keep a fixed width; past the window's edge the board scrolls
        // sideways (scrollbar, wheel over a short lane or the gaps, Shift+wheel).
        let mut board =
            h_flex().id("board").size_full().items_start().gap(px(space::M)).px(px(space::L)).py(px(space::M));
        let dragging = cx.has_active_drag();
        let mut hidden: Vec<&'static str> = vec![];
        let filter = self.epic_filter.as_deref();
        for (name, statuses) in COLUMNS {
            let done_lane = *name == "Done";
            let mut tickets = if done_lane { s.finished() } else { s.column(statuses) };
            if let Some(epic) = filter {
                tickets.retain(|t| t.id() == epic || t.meta.parent.as_deref() == Some(epic));
            }
            // The Done lane keeps to the newest few, archived ones on request;
            // the lane's count still says how many there are.
            let mut more = 0;
            if done_lane && !self.show_archived {
                let all = tickets.len();
                tickets.retain(|t| !t.meta.archived);
                tickets.truncate(DONE_SHOWN);
                more = all - tickets.len();
            }
            let hot = tickets.iter().any(|t| waits_on_human(t));
            let working = tickets.iter().any(|t| s.running.contains_key(t.id()));
            let dot = if hot {
                c.needs_you
            } else if working {
                c.working
            } else if *name == "Done" {
                c.done
            } else {
                c.fg3
            };
            // Empty lanes are listed at the end so busy ones get the room.
            // A lane you can drop into opens up while a card is dragged.
            let open =
                !tickets.is_empty() || self.expanded_lanes.contains(name) || (dragging && REORDERABLE.contains(name));
            if !open {
                hidden.push(name);
                continue;
            }
            let lane_scroll = self.lane_scroll.get(name).cloned().unwrap_or_default();
            let list_scroll = lane_scroll.clone();
            let mut cards = v_flex()
                .id(SharedString::from(format!("col-{name}")))
                .flex_1()
                .min_h_0()
                .gap_2()
                .overflow_y_scroll()
                .track_scroll(&lane_scroll)
                // A horizontal wheel (Shift+wheel, trackpad swipe) is the board's, not the lane's.
                .restrict_scroll_to_axis()
                // A vertical wheel scrolls a lane that has more cards than fit;
                // over a short lane it slides the board instead.
                .on_scroll(move |ev: &ScrollEvent, window, cx| {
                    let d = ev.delta.pixel_delta(window.line_height());
                    if d.y.abs() >= d.x.abs() && list_scroll.max_offset().y > px(0.) {
                        cx.stop_propagation();
                    }
                })
                // Dropped below the last card: move it to the end.
                .when(REORDERABLE.contains(name), |d| {
                    d.on_drop(cx.listener(move |this, p: &DraggedCard, _, cx| this.drop_card(p, None, name, cx)))
                });
            for t in tickets.iter() {
                let card = self.render_card(s, t, name, c, cx);
                cards =
                    cards.child(if t.meta.archived { div().opacity(0.6).child(card).into_any_element() } else { card });
            }
            if done_lane && (more > 0 || self.show_archived) {
                let label = match (self.show_archived, more) {
                    (true, _) => "Show only the newest".to_string(),
                    (false, 1) => "Show 1 older ticket".to_string(),
                    (false, n) => format!("Show {n} older tickets"),
                };
                cards = cards.child(
                    div()
                        .id("done-more")
                        .px(px(space::S))
                        .py(px(space::XS))
                        .t_secondary()
                        .text_color(c.fg2)
                        .cursor_pointer()
                        .hover(|d| d.text_color(c.fg))
                        .child(label)
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.show_archived = !this.show_archived;
                            cx.notify();
                        })),
                );
            }
            let empty = tickets.is_empty();
            board = board.child(
                v_flex()
                    .id(SharedString::from(format!("lane-{name}")))
                    .flex_none()
                    .w(px(LANE_WIDTH))
                    .h_full()
                    .gap(px(space::S))
                    .child(
                        h_flex()
                            .h(px(28.))
                            .px(px(space::XS))
                            .gap(px(space::S))
                            .child(div().flex_none().size(px(size::DOT)).rounded_full().bg(dot))
                            .child(div().t_strong().child(name.to_string()))
                            .child(div().t_secondary().text_color(c.fg3).child((tickets.len() + more).to_string()))
                            .when(empty && self.expanded_lanes.contains(name), |d| {
                                d.child(div().flex_1()).child(
                                    Button::new(SharedString::from(format!("collapse-{name}")))
                                        .ghost()
                                        .xsmall()
                                        .label("‹")
                                        .tooltip("Hide this empty lane")
                                        .on_click(cx.listener(move |this, _, _, cx| {
                                            this.expanded_lanes.remove(name);
                                            cx.notify();
                                        })),
                                )
                            }),
                    )
                    .child(cards),
            );
        }
        if !hidden.is_empty() {
            board = board.child(self.render_empty_lanes(&hidden, c, cx));
        }
        let strip = self.render_epic_strip(s, c, cx);
        v_flex()
            .flex_1()
            .min_h_0()
            .min_w_0()
            .children(strip)
            .child(div().flex_1().min_h_0().child(board.overflow_x_scrollbar()))
            .into_any_element()
    }

    /// The epic strip: one chip per request being built (its progress and
    /// what waits on you in it). Click one to see only its tickets; "All"
    /// shows the whole board again. Hidden while there are no epics.
    fn render_epic_strip(&self, s: &Session, c: Colors, cx: &mut Context<Self>) -> Option<AnyElement> {
        let filter = self.epic_filter.as_deref();
        let mut epics: Vec<&Ticket> = s
            .tickets
            .values()
            .filter(|t| t.meta.kind == Kind::Request && s.epic_progress(t.id()).1 > 0)
            .filter(|t| !matches!(t.meta.status, Status::Done | Status::Dismissed) || filter == Some(t.id()))
            .collect();
        if epics.is_empty() {
            return None;
        }
        epics.sort_by(|a, b| a.id().cmp(b.id()));
        let chip = |id: SharedString, on: bool| {
            h_flex()
                .id(id)
                .flex_none()
                .h(px(size::ROW))
                .px(px(space::S))
                .gap(px(space::S))
                .items_center()
                .rounded(px(radius::M))
                .border_1()
                .border_color(if on { c.border_strong } else { c.border })
                .bg(if on { c.active } else { c.surface })
                .cursor_pointer()
                .hover(|d| d.bg(c.hover))
                .t_secondary()
        };
        let mut strip = h_flex()
            .id("epic-strip")
            .flex_none()
            .px(px(space::L))
            .pt(px(space::M))
            .gap(px(space::S))
            .overflow_x_scroll()
            .child(chip("epic-all".into(), filter.is_none()).child("All").on_click(cx.listener(|this, _, _, cx| {
                this.epic_filter = None;
                cx.notify();
            })));
        for e in epics {
            let id = e.id().to_string();
            let (done, total) = s.epic_progress(&id);
            let waiting = s
                .tickets
                .values()
                .filter(|k| k.meta.parent.as_deref() == Some(id.as_str()) && waits_on_human(k))
                .count()
                + usize::from(waits_on_human(e));
            let on = filter == Some(id.as_str());
            let click = id.clone();
            strip = strip.child(
                chip(SharedString::from(format!("epic-chip-{id}")), on)
                    .max_w(px(360.))
                    .tooltip({
                        let tip = format!("{id} {}\n{done} of {total} tickets done", e.meta.title);
                        move |window, cx| Tooltip::new(tip.clone()).build(window, cx)
                    })
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.epic_filter = if this.epic_filter.as_deref() == Some(click.as_str()) {
                            None
                        } else {
                            Some(click.clone())
                        };
                        cx.notify();
                    }))
                    .when(waiting > 0, |d| {
                        d.child(div().flex_none().size(px(size::DOT)).rounded_full().bg(c.needs_you))
                    })
                    .child(div().flex_none().t_tertiary().text_color(c.fg3).child(id.clone()))
                    .child(div().min_w_0().truncate().child(e.meta.title.clone()))
                    .child(div().flex_none().w(px(40.)).child(detail::progress_bar(done, total, c)))
                    .child(div().flex_none().t_tertiary().text_color(c.fg2).child(format!("{done}/{total}"))),
            );
        }
        Some(strip.into_any_element())
    }

    /// Space on the board: peek at the card under the pointer (or the open
    /// one) without leaving the board. Enter opens it; Esc or Space closes.
    pub(super) fn peek_key(&mut self, ev: &KeyDownEvent, window: &mut Window, cx: &mut Context<Self>) -> bool {
        let k = &ev.keystroke;
        let m = &k.modifiers;
        if m.control || m.alt || m.platform || m.shift {
            return false;
        }
        if let Some(id) = self.peek.clone() {
            match k.key.as_str() {
                "space" | "escape" => self.peek = None,
                "enter" => {
                    self.peek = None;
                    self.selected = Some(id);
                    self.log_scroll.scroll_to_bottom();
                }
                _ => return false,
            }
            cx.notify();
            return true;
        }
        let on_board = self.view == View::Board
            && !self.show_inbox
            && !self.show_settings
            && !self.show_intake
            && self.palette.is_none()
            && self.review.is_none();
        // Only when no text box has the keys: Space types a space there.
        if k.key != "space" || !on_board || !self.root_focus.is_focused(window) {
            return false;
        }
        let Some(id) = self.hovered_card.clone().or_else(|| self.selected.clone()) else { return false };
        self.peek = Some(id);
        cx.notify();
        true
    }

    /// The quick look: a card's status, who has it, its ETA, the story and
    /// the acceptance scenarios, over the board.
    pub(super) fn render_peek(&self, s: &Session, c: Colors, cx: &mut Context<Self>) -> Option<AnyElement> {
        let t = s.tickets.get(self.peek.as_deref()?)?;
        let (done, total) = s.epic_progress(t.id());
        let g = glance::glance(t, s.running.get(t.id()).map(|p| p.role), (done, total));
        let section = |name: &str, body: &str| {
            let lines: Vec<&str> = body.lines().filter(|l| !l.trim().is_empty()).collect();
            let more = lines.len().saturating_sub(12);
            v_flex()
                .gap(px(space::XS))
                .child(div().t_tertiary().font_weight(FontWeight::SEMIBOLD).text_color(c.fg2).child(name.to_string()))
                .children(lines.into_iter().take(12).map(|l| div().t_secondary().child(l.trim().to_string())))
                .when(more > 0, |d| d.child(div().t_tertiary().text_color(c.fg3).child(format!("{more} more lines"))))
        };
        let mut meta = vec![status_label(t.meta.status)];
        if let Some(size) = t.meta.size {
            meta.push(format!("Size {size:?}"));
        }
        if let Some(p) = &t.meta.parent {
            meta.push(format!("Part of {p}"));
        }
        let card = v_flex()
            .id("peek")
            .w(px(600.))
            .max_h(px(560.))
            .overflow_y_scroll()
            .p(px(space::XL))
            .gap(px(space::M))
            .rounded(px(radius::L))
            .bg(c.raised)
            .border_1()
            .border_color(c.border)
            .child(
                h_flex()
                    .gap(px(space::S))
                    .t_tertiary()
                    .text_color(c.fg3)
                    .child(t.id().to_string())
                    .child(meta.join(" · "))
                    .child(div().flex_1())
                    .child(Kbd::label("Enter"))
                    .child("open")
                    .child(Kbd::label("Esc"))
                    .child("close"),
            )
            .child(div().t_heading().child(t.meta.title.clone()))
            .child(
                h_flex().gap(px(space::TIGHT)).items_center().children(people::for_who(g.who, c, 18.)).child(
                    div()
                        .t_secondary()
                        .text_color(match g.who {
                            glance::Who::You => c.needs_you,
                            _ if g.working => c.working,
                            _ => c.fg2,
                        })
                        .child(g.headline),
                ),
            )
            .when(total > 0, |d| {
                d.child(
                    h_flex()
                        .gap(px(space::S))
                        .items_center()
                        .child(div().flex_1().child(detail::progress_bar(done, total, c)))
                        .child(div().t_tertiary().text_color(c.fg2).child(format!("{done} of {total} tickets done"))),
                )
            })
            .children(s.eta_line(t.id()).map(|l| div().t_tertiary().text_color(c.fg2).child(l)))
            .children(t.section(sections::USER_STORY).map(|b| section("User story", b)))
            .children(t.section(sections::GOAL).map(|b| section("Goal", b)))
            .children(t.section(sections::ACCEPTANCE).map(|b| section("Acceptance", b)));
        Some(palette::overlay(
            "peek-overlay",
            card,
            c,
            cx.listener(|this, _: &MouseDownEvent, _, cx| {
                this.peek = None;
                cx.notify();
            }),
        ))
    }

    /// The empty lanes, listed by name at the end of the board; click one
    /// to show it.
    fn render_empty_lanes(&self, names: &[&'static str], c: Colors, cx: &mut Context<Self>) -> AnyElement {
        let mut rail = v_flex()
            .flex_none()
            .w(px(150.))
            .gap_1()
            .p_2()
            .rounded_lg()
            .border_1()
            .border_dashed()
            .border_color(c.border)
            .child(div().pb_1().t_tertiary().text_color(c.fg2).child("Empty lanes"));
        for &name in names {
            rail = rail.child(
                h_flex()
                    .id(SharedString::from(format!("empty-lane-{name}")))
                    .px_2()
                    .py_0p5()
                    .rounded_md()
                    .t_secondary()
                    .text_color(c.fg2)
                    .cursor_pointer()
                    .hover(|d| d.bg(c.hover).text_color(c.fg))
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.expanded_lanes.insert(name);
                        cx.notify();
                    }))
                    .child(div().flex_1().child(name))
                    .child(div().t_tertiary().child("0")),
            );
        }
        rail.into_any_element()
    }

    /// Run / Stop · Open for the app: the base branch in the header, or with
    /// `ticket` that ticket's branch (in its panel). One app runs at a time,
    /// and the header shows it whichever branch it is, so a running app is
    /// never out of sight.
    pub(super) fn render_run_controls(&self, s: &Session, ticket: Option<&str>, cx: &mut Context<Self>) -> AnyElement {
        let key = ticket.unwrap_or("main");
        let send = |c: Command| {
            cx.listener(move |this: &mut Self, _: &ClickEvent, _, cx| {
                if let Some(s) = this.session() {
                    s.send(c.clone());
                }
                cx.notify();
            })
        };
        // Is the running (or starting) app this one?
        let mine = |what: &str| match ticket {
            Some(id) => what.starts_with(id),
            None => true,
        };
        let run_label = if ticket.is_some() { "▶ Run this branch" } else { "▶ Run app" };
        let mut row = h_flex().flex_none().gap_1();
        row = match &s.app.state {
            AppState::Running { what, url, .. } if mine(what) => {
                let url = url.clone();
                row.child(
                    Button::new(SharedString::from(format!("app-open-{key}")))
                        .small()
                        .primary()
                        .label(if ticket.is_some() { "Open" } else { "Open app" })
                        .tooltip(format!("Open {what} in your browser at {url}"))
                        .on_click(move |_, _, cx| cx.open_url(&url)),
                )
                .child(
                    Button::new(SharedString::from(format!("app-stop-{key}")))
                        .small()
                        .label("■ Stop")
                        .tooltip("Stop the app and its services")
                        .on_click(send(Command::StopApp)),
                )
            }
            AppState::Starting { what } if mine(what) => row.child(
                Button::new(SharedString::from(format!("app-stop-{key}")))
                    .small()
                    .label("Starting… ■")
                    .tooltip(format!("Starting {what}. Click to cancel."))
                    .on_click(send(Command::StopApp)),
            ),
            // Another branch's app is up: one at a time.
            AppState::Starting { .. } | AppState::Running { .. } => row,
            // Shown anyway, so you know where Run will be and why it waits.
            _ if !s.app.runnable && ticket.is_none() => row.child(
                Button::new(SharedString::from(format!("app-run-{key}")))
                    .small()
                    .label(run_label)
                    .disabled(true)
                    .tooltip("Dibber can't start this app until there is code to run."),
            ),
            _ if !s.app.runnable => row,
            _ => row.child(
                Button::new(SharedString::from(format!("app-run-{key}")))
                    .small()
                    .label(run_label)
                    .tooltip(if ticket.is_some() {
                        "Try this branch yourself before it merges"
                    } else {
                        "Start the app from the base branch and open it in your browser. Ctrl+R"
                    })
                    .on_click(send(Command::RunApp { ticket: ticket.map(str::to_string) })),
            ),
        };
        // A start that failed is work for the agents (the base files a fix
        // ticket), not an error to read: a quiet note, the details on hover.
        if let AppState::Failed(why) = &s.app.state {
            let why = why.clone();
            let note = if ticket.is_some() { "didn't start" } else { "didn't start · a fix is queued" };
            row = row.child(
                div()
                    .id(SharedString::from(format!("app-failed-{key}")))
                    .px_1()
                    .t_tertiary()
                    .text_color(cx.theme().muted_foreground)
                    .child(note)
                    .tooltip(move |window, cx| {
                        gpui_kit::component::tooltip::Tooltip::new(tail(&why, 600)).build(window, cx)
                    }),
            );
        }
        row.into_any_element()
    }

    /// A header button that switches the main area to `view` (or back to the board).
    pub(super) fn send(&self, c: Command) {
        if let Some(s) = self.session() {
            s.send(c);
        }
    }

    /// "What ships by Friday?" and how past forecasts held up.
    pub(super) fn render_forecast(&self, s: &Session, c: Colors, cx: &mut Context<Self>) -> AnyElement {
        let heading = |text: &str| div().font_weight(FontWeight::BOLD).child(text.to_string());
        let mut panel =
            v_flex().id("forecast").flex_1().min_h_0().max_w(px(size::PAGE)).p_4().gap_4().overflow_y_scroll();

        let Some(f) = &s.forecast else {
            return panel.child(div().text_color(c.fg2).child("Working out the forecast…")).into_any_element();
        };
        let finished: usize = f.history.values().sum();
        panel = panel.child(
            v_flex()
                .gap_1()
                .child(div().t_heading().font_weight(FontWeight::BOLD).child("Forecast"))
                .when(f.low_confidence || finished == 0, |d| {
                    d.child(div().t_tertiary().text_color(c.fg2).child("Rough guesses until more tickets finish."))
                })
                .child(
                    div()
                        .t_tertiary()
                        .text_color(c.fg2)
                        .child("Likely is an even bet. At the latest holds about 85% of the time."),
                ),
        );

        let row = |id: String, title: String, line: String, color: Hsla, cx: &mut Context<Self>| {
            let click = id.clone();
            h_flex()
                .id(SharedString::from(format!("fc-{id}-{line}")))
                .gap_2()
                .cursor_pointer()
                .on_click(cx.listener(move |this, _, _, cx| {
                    this.selected = Some(click.clone());
                    cx.notify();
                }))
                .child(div().w(px(56.)).flex_none().t_tertiary().text_color(c.fg2).child(id))
                .child(div().flex_1().min_w_0().truncate().child(title))
                .child(div().flex_none().t_tertiary().text_color(color).child(line))
        };

        // What ships when, grouped by the latest it should be done.
        let mut ships = v_flex().gap_2().child(heading("What ships when"));
        let groups = s.ship_groups();
        if groups.iter().all(|(_, g)| g.is_empty()) {
            ships = ships.child(
                div()
                    .t_tertiary()
                    .text_color(c.fg2)
                    .child("Nothing scheduled. Requests get a date once you approve their spec."),
            );
        }
        for (name, items) in groups {
            if items.is_empty() {
                continue;
            }
            let mut list = v_flex().gap_1().child(div().t_tertiary().text_color(c.fg2).child(name.to_uppercase()));
            for (t, fin) in items {
                let mut line = sentence(&crate::session::by_when(fin.p50, fin.p85));
                if fin.human_secs >= 60.0 {
                    line.push_str(&format!(" · {} waits on you", human_duration(fin.human_secs)));
                }
                list = list.child(row(t.id().to_string(), t.meta.title.clone(), line, c.fg, cx));
            }
            ships = ships.child(list);
        }
        panel = panel.child(ships);

        // Forecast vs. actual: does the forecast deserve your trust?
        let mut history = v_flex().gap_1().child(heading("Forecast vs. actual"));
        let checks = s.forecast_checks();
        if checks.is_empty() {
            history = history.child(div().t_tertiary().text_color(c.fg2).child("No finished requests to compare yet."));
        }
        for (id, title, line, ok) in checks {
            let color = match ok {
                Some(true) => c.done,
                Some(false) => c.broken,
                None => c.fg2,
            };
            history = history.child(row(id, title, line, color, cx));
        }
        panel.child(history).into_any_element()
    }
}
