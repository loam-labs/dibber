//! The Inbox and Home views: what waits on you across projects, and deciding it in place.

use super::*;
use gpui_kit::component::kbd::Kbd;

impl Workspace {
    /// Show the Inbox and give it the keyboard.
    pub(super) fn show_inbox(&mut self) {
        self.show_inbox = true;
        self.show_settings = false;
        self.focus_inbox = true;
    }

    /// Everything waiting on you in every project, most urgent first: open
    /// projects live, the others read from disk every few seconds (reading
    /// doesn't start their agents).
    /// What happened in each project since you last looked (from its
    /// metrics and tickets on disk, so closed projects count too).
    pub(super) fn digests(&mut self) -> Vec<(usize, Digest)> {
        let mut out = vec![];
        let since = self.last_seen.unwrap_or_else(|| chrono::Utc::now() - chrono::Duration::days(1));
        for i in 0..self.projects.len() {
            if !self.digests.get(&i).is_some_and(|(at, _)| at.elapsed() < DISK_PEEK) {
                let repo = self.projects[i].path.clone();
                let transitions = metrics::load(&repo).unwrap_or_default();
                let records = dibber_core::forecast::load_records(&repo);
                let d = match self.sessions.get(&i) {
                    Some(s) => digest::since(s.tickets.values(), &transitions, &records, since),
                    None if Board::tickets_dir(&repo).is_dir() => Board::load(&repo)
                        .map(|b| digest::since(b.all(), &transitions, &records, since))
                        .unwrap_or_default(),
                    None => Digest::default(),
                };
                self.digests.insert(i, (Instant::now(), d));
            }
            let d = &self.digests[&i].1;
            if !d.is_empty() {
                out.push((i, d.clone()));
            }
        }
        out
    }

    pub(super) fn mark_seen(&mut self, cx: &mut Context<Self>) {
        let now = chrono::Utc::now();
        if let Err(e) = digest::mark_seen(now) {
            self.notice = Some(format!("Could not save ~/.dibber/last_seen: {e:#}"));
        }
        self.last_seen = Some(now);
        self.digests.clear();
        cx.notify();
    }

    /// "Since you last looked": per project, what shipped, what was decided
    /// for you, what was escalated, and new ideas.
    pub(super) fn render_digest(
        &self,
        digests: &[(usize, Digest)],
        c: Colors,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        if digests.is_empty() {
            return None;
        }
        let heading = match self.last_seen {
            Some(at) => {
                let ago = human_duration((chrono::Utc::now() - at).num_seconds().max(0) as f64);
                format!("Since you last looked {ago} ago")
            }
            None => "In the last day".to_string(),
        };
        let mut card = v_flex().pt(px(space::L)).gap(px(space::S)).child(
            h_flex()
                .justify_between()
                .child(div().t_secondary().font_weight(FontWeight::SEMIBOLD).text_color(c.fg2).child(heading))
                .child(
                    Button::new("mark-seen")
                        .small()
                        .ghost()
                        .label("Mark as seen")
                        .on_click(cx.listener(|this, _, _, cx| this.mark_seen(cx))),
                ),
        );
        for (i, d) in digests {
            let name = self.projects.get(*i).map(|p| p.name.clone()).unwrap_or_default();
            let mut block = v_flex().gap(px(space::HAIR)).px(px(space::S)).child(
                h_flex()
                    .gap(px(space::S))
                    .child(div().t_label().child(name))
                    .child(div().t_secondary().text_color(c.fg2).child(d.headline())),
            );
            for (label, lines) in d.groups() {
                for l in lines.iter().take(5) {
                    let note = if l.note.is_empty() { String::new() } else { format!(" — {}", l.note) };
                    block = block.child(
                        div()
                            .pl(px(space::S))
                            .t_secondary()
                            .text_color(c.fg3)
                            .truncate()
                            .child(format!("{label}: {} {}{note}", l.id, l.title)),
                    );
                }
                if lines.len() > 5 {
                    block = block.child(
                        div().pl_2().t_tertiary().text_color(c.fg2).child(format!("…and {} more", lines.len() - 5)),
                    );
                }
            }
            card = card.child(block);
        }
        Some(card.into_any_element())
    }

    pub(super) fn inbox_items(&mut self) -> Vec<(usize, inbox::Item)> {
        let mut all = vec![];
        for i in 0..self.projects.len() {
            if let Some(s) = self.sessions.get(&i) {
                all.extend(s.inbox().into_iter().map(|it| (i, it)));
                continue;
            }
            if !self.disk_inbox.get(&i).is_some_and(|(at, _)| at.elapsed() < DISK_PEEK) {
                let repo = &self.projects[i].path;
                let items = if Board::tickets_dir(repo).is_dir() {
                    let cfg = ProjectConfig::load(repo).unwrap_or_default();
                    let est = load_estimates(repo, &cfg.forecast);
                    Board::load(repo).map(|b| inbox::items(b.all(), &cfg.priority, &est)).unwrap_or_default()
                } else {
                    vec![]
                };
                self.disk_inbox.insert(i, (Instant::now(), items));
            }
            all.extend(self.disk_inbox[&i].1.iter().cloned().map(|it| (i, it)));
        }
        all.sort_by(|a, b| inbox::order(&a.1, &b.1));
        // Hide what you just decided until its project catches up (a few seconds at most).
        self.inbox_sent.retain(|_, sent| !sent.expired());
        all.retain(|(i, it)| !self.inbox_sent.get(&(*i, it.id.clone())).is_some_and(|sent| sent.hides(it)));
        // And what you snoozed, until office hours.
        let now = chrono::Utc::now();
        if self.snoozes.prune(now) {
            let _ = self.snoozes.save();
        }
        self.snoozed.clear();
        all.retain(|(i, it)| {
            let hidden = self.snoozes.hides(&self.projects[*i].path, &it.id, &it.ask, now);
            if hidden {
                *self.snoozed.entry(*i).or_default() += 1;
            }
            !hidden
        });
        all
    }

    /// Put one Inbox item off until the next office-hours time (or tomorrow
    /// morning), and move on to the next.
    pub(super) fn snooze(&mut self, i: usize, item: &inbox::Item, cx: &mut Context<Self>) {
        let items = self.inbox_items();
        let pos = items.iter().position(|(j, it)| *j == i && it.id == item.id);
        self.inbox_focus = pos
            .and_then(|p| items.get(p + 1).or_else(|| p.checked_sub(1).and_then(|q| items.get(q))))
            .map(|(j, it)| (*j, it.id.clone()));
        let until = snooze::wake_from_now(&self.notify_cfg);
        self.snoozes.add(&self.projects[i].path, &item.id, &item.ask, until);
        if let Err(e) = self.snoozes.save() {
            self.notice = Some(format!("Could not save ~/.dibber/snoozed.json: {e:#}"));
        }
        self.focus_inbox = true;
        cx.notify();
    }

    /// Bring every snoozed item back now.
    pub(super) fn unsnooze_all(&mut self, cx: &mut Context<Self>) {
        self.snoozes.entries.clear();
        if let Err(e) = self.snoozes.save() {
            self.notice = Some(format!("Could not save ~/.dibber/snoozed.json: {e:#}"));
        }
        cx.notify();
    }

    /// "2 snoozed until 16:00", or None.
    pub(super) fn snoozed_line(&self) -> Option<String> {
        let n: usize = self.snoozed.values().sum();
        let until = self.snoozes.next_wake(chrono::Utc::now())?;
        (n > 0).then(|| format!("{n} snoozed until {}", wake_words(until)))
    }

    /// Each project's light and today's token use, for the Home strip. Open
    /// projects are live; the others are read from disk every few seconds.
    pub(super) fn home_rows(&mut self) -> Vec<HomeRow> {
        let midnight = chrono::Local::now()
            .date_naive()
            .and_hms_opt(0, 0, 0)
            .and_then(|t| t.and_local_timezone(chrono::Local).earliest())
            .map_or_else(chrono::Utc::now, |t| t.with_timezone(&chrono::Utc));
        let mut out = vec![];
        for i in 0..self.projects.len() {
            if !self.home.get(&i).is_some_and(|h| h.at.elapsed() < DISK_PEEK) {
                let repo = &self.projects[i].path;
                let log = metrics::load(repo).unwrap_or_default();
                let (tokens, asked) = (health::tokens_since(&log, midnight), health::asked_since(&log, midnight));
                let closed = (!self.sessions.contains_key(&i) && Board::tickets_dir(repo).is_dir())
                    .then(|| Board::load(repo).ok())
                    .flatten()
                    .map(|b| b.all().cloned().collect::<Vec<_>>());
                self.home.insert(i, HomeCache { at: Instant::now(), closed, tokens, asked });
            }
            let HomeCache { closed, tokens, asked, .. } = &self.home[&i];
            let snoozed = self.snoozed.get(&i).copied().unwrap_or(0);
            let health = match (self.sessions.get(&i), closed) {
                (Some(s), _) => s.health(snoozed),
                (None, Some(tickets)) => health::health(tickets, health::State { snoozed, ..Default::default() }),
                (None, None) => Health { light: Light::Idle, summary: "no board yet".into() },
            };
            // The current goal: the first request being built that has an ETA.
            let goal = self.sessions.get(&i).and_then(|s| {
                let req = s
                    .column(&[Status::FannedOut])
                    .into_iter()
                    .find(|t| t.meta.kind == Kind::Request && s.finish(t.id()).is_some())?;
                let fin = s.finish(req.id())?;
                Some(format!("{} {}", req.id(), crate::session::by_when(fin.p50, fin.p85)))
            });
            out.push(HomeRow { project: i, health, tokens: *tokens, asked: *asked, goal });
        }
        out
    }

    /// Make a decision from the Inbox. A project that isn't open is opened
    /// in the background (its orchestrator applies the decision).
    pub(super) fn decide(&mut self, i: usize, id: String, action: HumanAction, cx: &mut Context<Self>) {
        if !self.ensure_session(i) {
            cx.notify();
            return;
        }
        // Focus moves to the next item, so a run of decisions is all keys.
        let items = self.inbox_items();
        let pos = items.iter().position(|(j, it)| *j == i && it.id == id);
        self.inbox_focus = pos
            .and_then(|p| items.get(p + 1).or_else(|| p.checked_sub(1).and_then(|q| items.get(q))))
            .map(|(j, it)| (*j, it.id.clone()));
        self.sessions[&i].send(Command::Human { ticket: id.clone(), action });
        if let Some(p) = pos {
            self.inbox_sent.insert((i, id), inbox::Sent::now(items[p].1.since));
            // If the decision doesn't land, the item comes back: draw that too.
            cx.spawn(async move |this, cx| {
                cx.background_executor().timer(inbox::DECISION_LANDS).await;
                let _ = this.update(cx, |_, cx| cx.notify());
            })
            .detach();
        }
        self.digests.clear();
        self.focus_inbox = true;
        cx.notify();
    }

    pub(super) fn inbox_note_text(&self, cx: &App) -> String {
        self.inbox_note.read(cx).value().trim().to_string()
    }

    /// Follow a `dibber://` link: the Inbox, or a ticket in its project (by
    /// name; an unknown project or ticket just shows the Inbox).
    pub(super) fn open_link(&mut self, link: DeepLink) {
        match link {
            DeepLink::Inbox => self.show_inbox(),
            DeepLink::Ticket { project, id } => {
                let Some(i) = self.projects.iter().position(|p| p.name == project) else {
                    return self.show_inbox();
                };
                if !self.ensure_session(i) {
                    return self.show_inbox();
                }
                if self.sessions[&i].tickets.contains_key(&id) {
                    self.open_item(i, id);
                } else {
                    self.show_inbox();
                }
            }
        }
    }

    /// Open an Inbox item's ticket in its project.
    pub(super) fn open_item(&mut self, i: usize, id: String) {
        self.open_project(i);
        self.view = View::Board;
        self.selected = Some(id);
        self.log_scroll.scroll_to_bottom();
    }

    /// Keys in the Inbox: 1-4 pick an option, a approves, n/j/↓ next,
    /// k/↑ previous, o/Enter open, r writes a note, s snoozes until office hours.
    pub(super) fn inbox_key(&mut self, ev: &KeyDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        let m = &ev.keystroke.modifiers;
        if m.control || m.alt || m.platform || self.inbox_note.read(cx).focus_handle(cx).is_focused(window) {
            return;
        }
        let items = self.inbox_items();
        if items.is_empty() {
            return;
        }
        let pos = self
            .inbox_focus
            .as_ref()
            .and_then(|(fi, fid)| items.iter().position(|(i, it)| i == fi && &it.id == fid))
            .unwrap_or(0);
        let (i, item) = items[pos].clone();
        let key = ev.keystroke.key.as_str();
        match key {
            "n" | "j" | "down" => {
                let next = &items[(pos + 1).min(items.len() - 1)];
                self.inbox_focus = Some((next.0, next.1.id.clone()));
            }
            "k" | "up" => {
                let prev = &items[pos.saturating_sub(1)];
                self.inbox_focus = Some((prev.0, prev.1.id.clone()));
            }
            "o" | "enter" => self.open_item(i, item.id),
            "s" => self.snooze(i, &item, cx),
            "r" => window.focus(&self.inbox_note.read(cx).focus_handle(cx), cx),
            _ => {
                let Some(qa) = item.actions.iter().find(|a| a.key.to_string() == key) else { return };
                let action = qa.with_note(&self.inbox_note_text(cx));
                self.inbox_note.update(cx, |s, cx| s.set_value("", window, cx));
                self.decide(i, item.id, action, cx);
            }
        }
        cx.stop_propagation();
        cx.notify();
    }

    /// The Home strip: one light per project, what it's doing, its current
    /// goal's ETA and today's token use. Click a row to open the project.
    pub(super) fn render_home(&self, home: &[HomeRow], c: Colors, cx: &mut Context<Self>) -> Option<AnyElement> {
        if home.is_empty() {
            return None;
        }
        let mut card = v_flex().gap(px(space::HAIR)).child(
            div().pb(px(space::XS)).t_secondary().font_weight(FontWeight::SEMIBOLD).text_color(c.fg2).child("Projects"),
        );
        for row in home {
            let (i, h) = (row.project, &row.health);
            let color = light_color(h.light, c);
            let name = self.projects.get(i).map(|p| p.name.clone()).unwrap_or_default();
            let mut meta = vec![h.summary.clone()];
            meta.extend(row.goal.clone());
            if row.tokens > 0 {
                meta.push(format!("{} tokens today", health::short_count(row.tokens)));
            }
            card = card.child(
                h_flex()
                    .id(SharedString::from(format!("home-{i}")))
                    .h(px(size::ROW))
                    .gap(px(space::S))
                    .px(px(space::S))
                    .rounded(px(radius::M))
                    .cursor_pointer()
                    .hover(|d| d.bg(c.hover))
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.open_project(i);
                        this.view = View::Board;
                        cx.notify();
                    }))
                    .child(div().flex_none().size(px(size::DOT)).rounded_full().bg(color))
                    .child(div().w(px(160.)).flex_none().truncate().t_label().child(name))
                    .child(
                        div().w(px(120.)).flex_none().t_secondary().text_color(color).child(sentence(h.light.label())),
                    )
                    .child(div().flex_1().min_w_0().truncate().t_secondary().text_color(c.fg3).child(meta.join(" · "))),
            );
        }
        Some(card.into_any_element())
    }

    /// Everything waiting on you, across projects, most urgent first. The
    /// focused item opens up with its decisions, one key each.
    pub(super) fn render_inbox(
        &self,
        items: &[(usize, inbox::Item)],
        digests: &[(usize, Digest)],
        home: &[HomeRow],
        open: Option<(usize, &Session)>,
        c: Colors,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let digest = self.render_digest(digests, c, cx);
        let mut panel = v_flex()
            .id("inbox-panel")
            .track_focus(&self.inbox_keys)
            .on_key_down(cx.listener(|this, ev: &KeyDownEvent, window, cx| this.inbox_key(ev, window, cx)))
            .flex_1()
            .min_h_0()
            .px(px(space::XXL))
            .py(px(space::XL))
            .gap(px(space::M))
            .overflow_y_scroll()
            .child(
                v_flex()
                    .gap(px(space::XS))
                    .pb(px(space::S))
                    .child(
                        h_flex()
                            .gap(px(space::S))
                            .child(div().t_title().child("Inbox"))
                            .when(!items.is_empty(), |d| {
                                d.child(div().t_heading().text_color(c.fg3).child(items.len().to_string()))
                            })
                            .child(div().flex_1())
                            .child(div().t_secondary().text_color(c.fg3).child(asked_today(home))),
                    )
                    .when(!items.is_empty(), |d| {
                        let chip = |keys: &'static str, what: &'static str| {
                            h_flex()
                                .gap(px(space::TIGHT))
                                .child(Kbd::label(keys))
                                .child(div().t_tertiary().text_color(c.fg2).child(what))
                        };
                        d.child(
                            h_flex()
                                .pt(px(space::XS))
                                .gap(px(space::L))
                                .flex_wrap()
                                .child(chip("1-4", "Pick an option"))
                                .child(chip("A", "Approve"))
                                .child(chip("J / K", "Next, back"))
                                .child(chip("R", "Write a note"))
                                .child(chip("S", "Snooze"))
                                .child(chip("O", "Open the ticket")),
                        )
                    }),
            );
        let need_model = home.iter().any(|r| r.health.light == Light::NoModel);
        let flowing = home.iter().any(|r| r.health.light == Light::Flowing);
        let home = self.render_home(home, c, cx);
        if items.is_empty() {
            let idle = if need_model {
                "Agents can't start until you choose a model. Open the project to pick one."
            } else if self.snoozed_line().is_some() || !flowing {
                "Nothing needs you right now."
            } else {
                "Nothing needs you. Agents are on it."
            };
            return panel
                .child(div().py(px(space::L)).t_label().text_color(c.fg2).child(idle))
                .children(self.render_snoozed(c, cx))
                .children(home)
                .children(digest)
                .into_any_element();
        }
        let focused = self
            .inbox_focus
            .as_ref()
            .filter(|(fi, fid)| items.iter().any(|(i, it)| i == fi && &it.id == fid))
            .cloned()
            .or_else(|| items.first().map(|(i, it)| (*i, it.id.clone())));
        let now = chrono::Utc::now();
        for (i, item) in items {
            let (i, id) = (*i, item.id.clone());
            let is_focused = focused.as_ref().is_some_and(|(fi, fid)| *fi == i && *fid == id);
            let project = self.projects.get(i).map(|p| p.name.clone()).unwrap_or_default();
            let waited = human_duration((now - item.since).num_seconds().max(0) as f64);
            let mut meta = format!("waiting {waited}");
            if item.held_secs >= 60.0 {
                meta = format!("holds up ~{} of work · {meta}", human_duration(item.held_secs));
            }
            if item.blocks > 0 {
                meta = format!("{} ticket{} · {meta}", item.blocks, if item.blocks == 1 { "" } else { "s" });
            }
            let head = v_flex()
                .flex_1()
                .min_w_0()
                .gap_0p5()
                .child(
                    h_flex()
                        .gap(px(space::S))
                        .t_secondary()
                        .text_color(c.fg3)
                        .child(project)
                        .child(item.id.clone())
                        .child(div().min_w_0().truncate().text_color(c.fg2).child(item.title.clone())),
                )
                .child(div().t_strong().child(item.ask.clone()))
                .when(!item.detail.is_empty() && !(is_focused && !item.questions.is_empty()), |d| {
                    // The focused card has room for all of it.
                    d.child(
                        div()
                            .t_secondary()
                            .text_color(c.fg2)
                            .when(!is_focused, |d| d.truncate())
                            .child(item.detail.clone()),
                    )
                });
            let mut card = v_flex()
                .id(SharedString::from(format!("inbox-{i}-{id}")))
                .px(px(space::L))
                .py(px(space::M))
                .gap(px(space::M))
                .rounded(px(radius::M))
                .border_1()
                .border_color(if is_focused { c.border_strong } else { c.border })
                .bg(if is_focused { c.raised } else { c.surface })
                .child(
                    h_flex()
                        .gap(px(space::M))
                        .items_start()
                        .child(div().flex_none().mt(px(5.)).size(px(size::DOT)).rounded_full().bg(c.needs_you))
                        .child(head)
                        .child(div().flex_none().t_tertiary().text_color(c.fg3).child(meta)),
                );
            if is_focused && !item.brief.is_empty() {
                card = card.child(render_brief(&item.brief, c));
            }
            if is_focused {
                card = card.child(self.render_inbox_actions(i, item, open, c, cx));
            } else {
                let focus_id = id.clone();
                card = card.cursor_pointer().hover(|d| d.bg(c.hover)).on_click(cx.listener(move |this, _, _, cx| {
                    this.inbox_focus = Some((i, focus_id.clone()));
                    this.focus_inbox = true;
                    cx.notify();
                }));
            }
            panel = panel.child(card);
        }
        panel
            .children(self.render_snoozed(c, cx))
            .child(div().h(px(space::M)))
            .children(home)
            .children(digest)
            .into_any_element()
    }

    /// "2 snoozed until 16:00 · Show them now".
    fn render_snoozed(&self, c: Colors, cx: &mut Context<Self>) -> Option<AnyElement> {
        let line = self.snoozed_line()?;
        let one = self.snoozed.values().sum::<usize>() == 1;
        Some(
            h_flex()
                .gap(px(space::S))
                .items_center()
                .child(div().t_secondary().text_color(c.fg2).child(line))
                .child(
                    Button::new("unsnooze")
                        .small()
                        .ghost()
                        .label(if one { "Show it now" } else { "Show them now" })
                        .on_click(cx.listener(|this, _, _, cx| this.unsnooze_all(cx))),
                )
                .into_any_element(),
        )
    }

    /// The focused Inbox item's decisions: its options and approvals (with
    /// their keys), a note box, sending work back, and opening the ticket.
    /// `open` is the project on screen, which is not in `sessions` while drawing.
    pub(super) fn render_inbox_actions(
        &self,
        i: usize,
        item: &inbox::Item,
        open: Option<(usize, &Session)>,
        c: Colors,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        // The looks to choose from. Without them, in a project that isn't open,
        // the ticket is the place to pick one.
        let session = open.filter(|(at, _)| *at == i).map(|(_, s)| s).or_else(|| self.sessions.get(&i));
        let ticket = session.and_then(|s| Some((s, s.tickets.get(&item.id)?)));
        let looks = ticket.filter(|_| item.pictures).map(|(s, t)| {
            let options = t.meta.escalation.iter().flat_map(|e| &e.options);
            let sheets = options.filter_map(|o| Some((o.label.clone(), self.render_look(s, t, &o.label, 120., c)?)));
            h_flex()
                .gap(px(space::XL))
                .flex_wrap()
                .children(sheets.map(|(name, pictures)| v_flex().child(div().t_label().child(name)).child(pictures)))
        });
        let unseen = item.pictures && looks.is_none();
        let mut buttons = h_flex().gap_2().flex_wrap();
        for (n, qa) in item.actions.iter().enumerate() {
            let (id, qa2) = (item.id.clone(), qa.clone());
            let mut b = Button::new(SharedString::from(format!("qa-{i}-{}-{n}", item.id)))
                .small()
                .label(format!("{}  {}", qa.key, qa.label))
                .on_click(cx.listener(move |this, _, window, cx| {
                    let action = qa2.with_note(&this.inbox_note_text(cx));
                    this.inbox_note.update(cx, |s, cx| s.set_value("", window, cx));
                    this.decide(i, id.clone(), action, cx);
                }));
            if n == 0 && !unseen {
                b = b.primary();
            }
            if !qa.hint.is_empty() {
                b = b.tooltip(qa.hint.clone());
            }
            buttons = buttons.child(b);
        }
        if let Some(back) = item.send_back {
            let id = item.id.clone();
            buttons = buttons.child(
                Button::new(SharedString::from(format!("back-{i}-{}", item.id)))
                    .small()
                    .label(back.label())
                    .tooltip("Sends your note as the comment. Press r to write one.")
                    .on_click(cx.listener(move |this, _, window, cx| {
                        let note = this.inbox_note_text(cx);
                        if note.is_empty() {
                            window.focus(&this.inbox_note.read(cx).focus_handle(cx), cx);
                            return;
                        }
                        this.inbox_note.update(cx, |s, cx| s.set_value("", window, cx));
                        this.decide(i, id.clone(), back.action(note), cx);
                    })),
            );
        }
        let snoozed = item.clone();
        buttons = buttons.child(
            Button::new(SharedString::from(format!("snooze-{i}-{}", item.id)))
                .small()
                .ghost()
                .label(format!("s  Snooze until {}", wake_words(snooze::wake_from_now(&self.notify_cfg))))
                .on_click(cx.listener(move |this, _, _, cx| this.snooze(i, &snoozed, cx))),
        );
        let id = item.id.clone();
        buttons = buttons.child(
            Button::new(SharedString::from(format!("open-{i}-{}", item.id)))
                .small()
                .map(|b| if unseen { b.primary() } else { b.ghost() })
                .label(if unseen { "o  Open to see the looks" } else { "o  Open" })
                .on_click(cx.listener(move |this, _, _, cx| {
                    this.open_item(i, id.clone());
                    cx.notify();
                })),
        );
        let takes_note = item.actions.iter().any(|a| a.takes_note) || item.send_back.is_some();
        // Every question with its recommended answer: taking them all is one key.
        let questions = item.questions.iter().map(|q| {
            v_flex().gap(px(space::HAIR)).child(div().t_label().child(q.question.clone())).children(
                q.options.first().map(|o| div().t_secondary().text_color(c.fg2).child(format!("Recommended: {o}"))),
            )
        });
        v_flex()
            .gap_2()
            .children(questions)
            .children(looks)
            .when(item.actions.is_empty(), |d| {
                d.child(div().t_tertiary().text_color(c.fg2).child("Press o to answer this one from its ticket."))
            })
            .when(takes_note, |d| d.child(Textarea::new(&self.inbox_note)))
            .child(buttons)
            .into_any_element()
    }
}

/// When a snooze ends, as you'd say it: "16:00", "tomorrow 09:30", "Thu 09:30".
fn wake_words(until: chrono::DateTime<chrono::Utc>) -> String {
    let at = until.with_timezone(&chrono::Local);
    let today = chrono::Local::now().date_naive();
    match (at.date_naive() - today).num_days() {
        0 => at.format("%H:%M").to_string(),
        1 => format!("tomorrow {}", at.format("%H:%M")),
        _ => at.format("%a %H:%M").to_string(),
    }
}

/// "3 decisions asked of you today", across projects.
fn asked_today(home: &[HomeRow]) -> String {
    match home.iter().map(|r| r.asked).sum::<usize>() {
        0 => "Nothing asked of you today".into(),
        1 => "1 decision asked of you today".into(),
        n => format!("{n} decisions asked of you today"),
    }
}

/// What to know before you approve: a label on the left, once per group.
fn render_brief(lines: &[inbox::BriefLine], c: Colors) -> AnyElement {
    let mut list = v_flex().gap(px(space::XS)).pl(px(size::DOT + space::M));
    let mut last = "";
    for line in lines {
        let label = if line.label == last { "" } else { line.label };
        last = line.label;
        list = list.child(
            h_flex()
                .items_start()
                .gap(px(space::M))
                .t_secondary()
                .child(div().w(px(96.)).flex_none().text_color(c.fg3).child(label))
                .child(div().flex_1().min_w_0().text_color(c.fg).child(line.text.clone())),
        );
    }
    list.into_any_element()
}
