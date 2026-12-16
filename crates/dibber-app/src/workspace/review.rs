//! The review screen: a ticket's changes, reviewed like a GitHub pull request.
//!
//! Overview (the request, the coder's summary, screenshots, the reviewer's
//! findings) and Files changed (a file list with "viewed" boxes, then the
//! diff with every note on its line). You comment on lines, then finish with
//! Approve & merge, Request changes or Comment: one `HumanAction::FinishReview`,
//! so the orchestrator stays the only writer. Reading the diff is plain git.

use dibber_core::review as rv;
use dibber_core::workflow::{ReviewComment, ReviewVerdict};
use dibber_core::{assumptions, autonomy};
use gpui_kit::component::checkbox::Checkbox;
use gpui_kit::component::diff::{
    Diff, DiffAnnotation, DiffFile, DiffLinePosition, DiffLineRange, DiffMode, DiffSide, DiffState,
};
use gpui_kit::component::input::InputEvent;

use super::*;

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum ReviewTab {
    Overview,
    Files,
}

/// Where your next comment goes: new-file lines `first..=last` of `file`
/// (`old`: the base's numbering, for a removed line).
#[derive(Clone)]
struct Target {
    file: String,
    first: u32,
    last: u32,
    old: bool,
}

impl Target {
    fn label(&self) -> String {
        let side = if self.old { " (removed lines)" } else { "" };
        if self.last > self.first {
            format!("{}:{}-{}{side}", self.file, self.first, self.last)
        } else {
            format!("{}:{}{side}", self.file, self.first)
        }
    }
}

pub(super) struct ReviewScreen {
    pub(super) ticket: String,
    tab: ReviewTab,
    review: rv::Review,
    /// Why the merge waits and how closely to look: the merge gate's own
    /// reasons, or why they couldn't be read.
    risks: Result<(Vec<autonomy::Risk>, autonomy::ReviewPlan), String>,
    diff: Entity<DiffState>,
    split: bool,
    viewed: HashSet<String>,
    /// Your comments so far; they go with the verdict.
    drafts: Vec<ReviewComment>,
    target: Option<Target>,
    comment: Entity<InputState>,
    note: Entity<TextareaState>,
    /// A file shown whole at the branch tip, read-only: (path, text).
    code: Option<(String, String)>,
    error: Option<String>,
    /// Enter in the comment box adds the comment.
    _enter: Subscription,
}

/// One card under a line of the diff.
#[derive(Clone)]
struct Card {
    id: ElementId,
    label: String,
    text: String,
    color: Hsla,
    /// A draft of yours: its index, for "Remove".
    draft: Option<usize>,
}

impl Workspace {
    /// Open the review screen for the selected ticket's branch.
    pub(super) fn open_review(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(id) = self.selected.clone() else { return };
        let Some((repo, t)) = self.session().and_then(|s| Some((s.repo.clone(), s.tickets.get(&id)?.clone()))) else {
            return;
        };
        let project = ProjectConfig::load(&repo).ok();
        let base = project.as_ref().map_or_else(|| "main".to_string(), |p| p.base_branch.clone());
        match rv::load(&repo, &base, &t) {
            Ok(review) => {
                let risks = {
                    let a = project.as_ref().map(|p| p.autonomy.clone()).unwrap_or_default();
                    let has_checks = project.as_ref().is_some_and(|p| !p.checks.is_empty());
                    let x = rv::ticket_signals(&repo, &t);
                    rv::merge_risks(&repo, &rv::resolve_base(&repo, &base), &review.branch, &t, x, has_checks, &a)
                        .map(|(risks, changed)| {
                            let plan = autonomy::review_plan(&t, &risks, &changed, &a);
                            (risks, plan)
                        })
                        .map_err(|e| format!("{e:#}"))
                };
                let files = DiffFile::parse(&review.diff).unwrap_or_default();
                let diff = cx.new(|cx| DiffState::new(files, cx));
                let comment = cx.new(|cx| InputState::new(window, cx).placeholder("Your comment on these lines…"));
                let enter = cx.subscribe_in(&comment, window, |this, _, ev: &InputEvent, window, cx| {
                    if matches!(ev, InputEvent::PressEnter { .. }) {
                        this.add_draft(window, cx);
                    }
                });
                let note = cx.new(|cx| {
                    TextareaState::new(window, cx).auto_grow(2, 6).placeholder("An overall note, if you like…")
                });
                self.notice = None;
                self.review = Some(ReviewScreen {
                    ticket: id,
                    tab: if review.files.is_empty() { ReviewTab::Overview } else { ReviewTab::Files },
                    review,
                    risks,
                    diff,
                    split: false,
                    viewed: HashSet::new(),
                    drafts: vec![],
                    target: None,
                    comment,
                    note,
                    code: None,
                    error: None,
                    _enter: enter,
                });
            }
            Err(e) => self.notice = Some(format!("Couldn't open the changes: {e:#}")),
        }
        cx.notify();
    }

    fn review_mut(&mut self) -> Option<&mut ReviewScreen> {
        self.review.as_mut()
    }

    /// The diff's add button (or a drag over line numbers) picked lines to comment on.
    fn target_lines(&mut self, range: &DiffLineRange, window: &mut Window, cx: &mut Context<Self>) {
        let Some(r) = self.review_mut() else { return };
        let (a, b) = (range.start().min(range.end()), range.start().max(range.end()));
        r.target = Some(Target {
            file: range.path().to_string(),
            first: a as u32,
            last: b as u32,
            old: range.side() == DiffSide::Original,
        });
        let input = r.comment.clone();
        input.update(cx, |s, cx| s.set_value("", window, cx));
        window.focus(&input.focus_handle(cx), cx);
        cx.notify();
    }

    fn add_draft(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(r) = self.review_mut() else { return };
        let body = r.comment.read(cx).value().trim().to_string();
        let Some(t) = r.target.take().filter(|_| !body.is_empty()) else { return };
        let draft = if t.old {
            // The comment is about lines the change removed: say which, on the file.
            let lines = if t.last > t.first { format!("{}-{}", t.first, t.last) } else { t.first.to_string() };
            ReviewComment { file: t.file, line: 0, end_line: None, body: format!("(removed line {lines}) {body}") }
        } else {
            ReviewComment { file: t.file, line: t.first, end_line: (t.last > t.first).then_some(t.last), body }
        };
        r.drafts.push(draft);
        r.comment.clone().update(cx, |s, cx| s.set_value("", window, cx));
        cx.notify();
    }

    fn finish_review(&mut self, verdict: ReviewVerdict, window: &mut Window, cx: &mut Context<Self>) {
        let Some(r) = self.review.as_mut() else { return };
        let note = r.note.read(cx).value().trim().to_string();
        if verdict == ReviewVerdict::RequestChanges && note.is_empty() && r.drafts.is_empty() {
            r.error = Some("Add a comment or a note saying what to change.".into());
            return cx.notify();
        }
        if verdict == ReviewVerdict::Comment && note.is_empty() && r.drafts.is_empty() {
            r.error = Some("Write a comment first.".into());
            return cx.notify();
        }
        let action = HumanAction::FinishReview { verdict, comments: std::mem::take(&mut r.drafts), note };
        let ticket = r.ticket.clone();
        r.note.clone().update(cx, |s, cx| s.set_value("", window, cx));
        r.error = None;
        if let Some(s) = self.session() {
            s.send(Command::Human { ticket, action });
        }
        if verdict != ReviewVerdict::Comment {
            self.review = None;
        }
        cx.notify();
    }

    fn show_code(&mut self, path: String, cx: &mut Context<Self>) {
        let Some(repo) = self.session().map(|s| s.repo.clone()) else { return };
        let Some(r) = self.review_mut() else { return };
        match rv::file_at(&repo, &r.review.branch, &path) {
            Ok(text) => r.code = Some((path, text)),
            Err(e) => r.error = Some(format!("Couldn't show {path}: {e:#}")),
        }
        cx.notify();
    }

    pub(super) fn render_review(&self, s: &Session, c: Colors, cx: &mut Context<Self>) -> Option<AnyElement> {
        let r = self.review.as_ref()?;
        let t = s.tickets.get(&r.ticket)?;
        let (added, removed) = r.review.files.iter().fold((0, 0), |(a, d), f| (a + f.added, d + f.removed));
        let tab = |id: &'static str, label: String, which: ReviewTab| {
            let b = Button::new(id).small().label(label);
            let b = if r.tab == which { b.primary() } else { b.ghost() };
            b.on_click(cx.listener(move |this, _, _, cx| {
                if let Some(r) = this.review_mut() {
                    r.tab = which;
                }
                cx.notify();
            }))
        };
        let header = h_flex()
            .px_4()
            .py_2()
            .gap_2()
            .items_center()
            .border_b_1()
            .border_color(c.border)
            .child(Button::new("review-back").small().ghost().label("← Board").on_click(cx.listener(
                |this, _, _, cx| {
                    this.review = None;
                    cx.notify();
                },
            )))
            .child(div().font_weight(FontWeight::BOLD).child(format!("{} · {}", t.id(), t.meta.title)))
            .child(div().t_tertiary().text_color(c.fg2).child(r.review.branch.clone()))
            .children(r.risks.as_ref().ok().map(|(_, plan)| {
                let (label, hue) = lane_words(plan.lane, c);
                div()
                    .px(px(space::TIGHT))
                    .rounded(px(radius::S))
                    .bg(c.tint(hue))
                    .text_color(hue)
                    .t_tertiary()
                    .child(label)
            }))
            .child(div().flex_1())
            .child(tab("review-tab-overview", "Overview".into(), ReviewTab::Overview))
            .child(tab("review-tab-files", format!("Files changed ({})", r.review.files.len()), ReviewTab::Files))
            .child(div().t_tertiary().child(span_pair(format!("+{added}"), c.done, format!(" −{removed}"), c.broken)));
        let body = match r.tab {
            ReviewTab::Overview => self.render_review_overview(s, t, r, c, cx),
            ReviewTab::Files => self.render_review_files(r, c, cx),
        };
        Some(
            v_flex()
                .flex_1()
                .min_h_0()
                .child(header)
                .child(body)
                .child(self.render_review_finish(t, r, c, cx))
                .into_any_element(),
        )
    }

    fn render_review_overview(
        &self,
        s: &Session,
        t: &Ticket,
        r: &ReviewScreen,
        c: Colors,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let block = |title: &str, text: Option<&str>| -> Option<AnyElement> {
            let text = text.map(str::trim).filter(|x| !x.is_empty())?;
            Some(
                v_flex()
                    .gap_1()
                    .child(
                        div()
                            .t_secondary()
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(c.fg2)
                            .child(title.to_string()),
                    )
                    .child(div().t_label().child(text.to_string()))
                    .into_any_element(),
            )
        };
        let notes = r.review.notes.iter().map(|n| {
            let at = if n.line > 0 { format!("{}:{}", n.file, n.line) } else { n.file.clone() };
            let color = if n.open { c.needs_you } else { c.fg2 };
            h_flex()
                .gap_2()
                .items_start()
                .child(div().t_tertiary().font_weight(FontWeight::BOLD).text_color(color).child(n.id.clone()))
                .child(div().t_tertiary().text_color(c.fg2).child(at))
                .child(div().t_secondary().flex_1().child(n.text.clone()))
        });
        v_flex()
            .id("review-overview")
            .flex_1()
            .min_h_0()
            .p_4()
            .gap_4()
            .overflow_y_scroll()
            .child(self.render_review_plan(r, c, cx))
            .children(block("Goal", t.section(sections::GOAL)))
            .children(block("User story", t.section(sections::USER_STORY)))
            .children(block("Acceptance", t.section(sections::ACCEPTANCE)))
            .children(block("The coder's summary", t.section(sections::SUMMARY)))
            .children(self.render_screenshots(s, t, c))
            .children(block("Demo", t.section(sections::DEMO)))
            .when(!r.review.notes.is_empty(), |d| {
                d.child(
                    v_flex()
                        .gap_1()
                        .child(
                            div()
                                .t_secondary()
                                .font_weight(FontWeight::SEMIBOLD)
                                .text_color(c.fg2)
                                .child("On the code"),
                        )
                        .children(notes),
                )
            })
            .children(self.render_assumptions(s, t, c, cx))
            .children(block("Review log", t.section(sections::REVIEW_LOG)))
            .into_any_element()
    }

    /// The ticket's assumptions from the ledger; the unreviewed ones can be confirmed or rejected.
    fn render_assumptions(&self, s: &Session, t: &Ticket, c: Colors, cx: &mut Context<Self>) -> Option<AnyElement> {
        let entries: Vec<assumptions::Entry> =
            assumptions::load(&s.repo).into_iter().filter(|e| e.ticket == t.id()).collect();
        if entries.is_empty() {
            return None;
        }
        let rows = entries.into_iter().map(|e| {
            let open = e.status == assumptions::Status::Open;
            let kind = if e.one_way { "one-way" } else { "reversible" };
            let state = match e.status {
                assumptions::Status::Open => String::new(),
                assumptions::Status::Noted => " · noted".into(),
                assumptions::Status::Confirmed => " · confirmed".into(),
                assumptions::Status::Rejected => format!(" · rejected {}", e.follow_up),
            };
            let button = |label: &'static str, confirm: bool| {
                let id = e.id.clone();
                let b = Button::new(SharedString::from(format!("assume-{}-{label}", e.id))).small().label(label);
                let b = if confirm { b.ghost() } else { b.ghost().danger() };
                b.on_click(cx.listener(move |this, _, _, cx| {
                    if let Some(s) = this.session() {
                        s.send(Command::ReviewAssumption { id: id.clone(), confirm });
                    }
                    cx.notify();
                }))
            };
            h_flex()
                .gap_2()
                .items_center()
                .child(div().t_tertiary().text_color(if e.one_way { c.needs_you } else { c.fg2 }).child(kind))
                .child(div().t_secondary().flex_1().child(format!("{}{state}", e.text)))
                .when(open, |d| d.child(button("Confirm", true)).child(button("Reject", false)))
        });
        Some(
            v_flex()
                .gap_1()
                .child(div().t_tertiary().font_weight(FontWeight::BOLD).text_color(c.fg2).child("ASSUMPTIONS"))
                .children(rows)
                .into_any_element(),
        )
    }

    /// How to review this merge: the lane, why it waits, and the files to
    /// read first (click one to jump to it).
    fn render_review_plan(&self, r: &ReviewScreen, c: Colors, cx: &mut Context<Self>) -> AnyElement {
        let (risks, plan) = match &r.risks {
            Ok(x) => x,
            Err(e) => {
                return div()
                    .t_secondary()
                    .text_color(c.broken)
                    .child(format!("Couldn't work out the merge's risk: {e}"))
                    .into_any_element();
            }
        };
        let (label, hue) = lane_words(plan.lane, c);
        let advice = match plan.lane {
            autonomy::Lane::Auto => "Nothing flagged. Read the summary and try the demo.",
            autonomy::Lane::Targeted => "Look at the files below; the rest can be skimmed.",
            autonomy::Lane::Deep => "A one-way door or risk on several fronts. Read every file.",
        };
        let mut files = v_flex().gap(px(space::HAIR));
        for path in &plan.look_here {
            let first = r
                .review
                .files
                .iter()
                .find(|f| f.path == *path)
                .and_then(|f| f.hunks.first().and_then(|h| h.lines.iter().find_map(|l| l.new)))
                .unwrap_or(1);
            let path = path.clone();
            files = files.child(
                div()
                    .id(SharedString::from(format!("look-{path}")))
                    .t_secondary()
                    .cursor_pointer()
                    .hover(|d| d.underline())
                    .child(path.clone())
                    .on_click(cx.listener(move |this, _, _, cx| {
                        let Some(r) = this.review_mut() else { return };
                        r.tab = ReviewTab::Files;
                        r.code = None;
                        let pos = DiffLinePosition::new(path.clone(), DiffSide::Modified, first as usize);
                        r.diff.clone().update(cx, |st, cx| st.scroll_to_line(pos, cx));
                        cx.notify();
                    })),
            );
        }
        v_flex()
            .p(px(space::M))
            .gap(px(space::S))
            .rounded(px(radius::M))
            .border_1()
            .border_color(c.border)
            .bg(c.surface)
            .child(
                h_flex()
                    .gap(px(space::S))
                    .child(
                        div()
                            .px(px(space::TIGHT))
                            .rounded(px(radius::S))
                            .bg(c.tint(hue))
                            .text_color(hue)
                            .t_tertiary()
                            .child(label),
                    )
                    .child(div().t_label().child(advice)),
            )
            .children(
                autonomy::grouped(risks)
                    .into_iter()
                    .map(|line| div().t_secondary().text_color(c.fg2).child(sentence(&line))),
            )
            .when(!plan.look_here.is_empty(), |d| {
                d.child(div().pt(px(space::XS)).t_secondary().font_weight(FontWeight::SEMIBOLD).child("Look here"))
                    .child(files)
            })
            .into_any_element()
    }

    fn render_review_files(&self, r: &ReviewScreen, c: Colors, cx: &mut Context<Self>) -> AnyElement {
        // The file list: viewed boxes collapse a file, a click scrolls to it.
        let mut list = v_flex().id("review-files").w(px(280.)).min_h_0().p_2().gap_1().overflow_y_scroll();
        let look: &[String] = r.risks.as_ref().map_or(&[], |(_, p)| p.look_here.as_slice());
        let mut order: Vec<(usize, &rv::FileDiff)> = r.review.files.iter().enumerate().collect();
        order.sort_by_key(|(_, f)| look.iter().position(|p| *p == f.path).unwrap_or(usize::MAX));
        for (i, f) in order {
            let path = f.path.clone();
            let flagged = look.contains(&path);
            let first = f.hunks.first().and_then(|h| h.lines.iter().find_map(|l| l.new)).unwrap_or(1);
            let viewed = r.viewed.contains(&path);
            let notes = r.review.notes.iter().filter(|n| n.file == path).count()
                + r.drafts.iter().filter(|d| d.file == path).count();
            list = list.child(
                h_flex()
                    .gap_1()
                    .items_center()
                    .child(div().flex_none().size(px(6.)).rounded_full().when(flagged, |d| d.bg(c.needs_you)))
                    .child(Checkbox::new(SharedString::from(format!("viewed-{i}"))).checked(viewed).on_click(
                        cx.listener({
                            let path = path.clone();
                            move |this, checked: &bool, _, cx| {
                                let Some(r) = this.review_mut() else { return };
                                if *checked {
                                    r.viewed.insert(path.clone());
                                } else {
                                    r.viewed.remove(&path);
                                }
                                let (diff, checked, path) = (r.diff.clone(), *checked, path.clone());
                                diff.update(cx, |st, cx| st.set_file_collapsed(&path, checked, cx));
                                cx.notify();
                            }
                        }),
                    ))
                    .child(
                        div()
                            .id(SharedString::from(format!("file-{i}")))
                            .flex_1()
                            .min_w_0()
                            .truncate()
                            .t_tertiary()
                            .cursor_pointer()
                            .text_color(if viewed { c.fg2 } else { c.fg })
                            .when(flagged, |d| {
                                d.tooltip(|window, cx| {
                                    Tooltip::new("Look here: the merge's risk is in this file").build(window, cx)
                                })
                            })
                            .child(path.clone())
                            .on_click(cx.listener({
                                let path = path.clone();
                                move |this, _, _, cx| {
                                    let Some(r) = this.review_mut() else { return };
                                    r.code = None;
                                    let pos = DiffLinePosition::new(path.clone(), DiffSide::Modified, first as usize);
                                    r.diff.clone().update(cx, |st, cx| st.scroll_to_line(pos, cx));
                                    cx.notify();
                                }
                            })),
                    )
                    .when(notes > 0, |d| {
                        d.child(div().t_tertiary().text_color(c.needs_you).child(format!("💬{notes}")))
                    })
                    .child(span_pair(format!("+{}", f.added), c.done, format!(" −{}", f.removed), c.broken))
                    .when(!f.binary && f.removed + f.added > 0 || f.from.is_some(), |d| {
                        d.child(
                            Button::new(SharedString::from(format!("code-{i}")))
                                .xsmall()
                                .ghost()
                                .label("Code")
                                .on_click(cx.listener(move |this, _, _, cx| this.show_code(path.clone(), cx))),
                        )
                    }),
            );
        }

        let right = match &r.code {
            Some((path, text)) => self.render_review_code(path, text, c, cx),
            None => self.render_review_diff(r, c, cx),
        };
        h_flex()
            .flex_1()
            .min_h_0()
            .items_stretch()
            .child(list.border_r_1().border_color(c.border))
            .child(right)
            .into_any_element()
    }

    fn render_review_diff(&self, r: &ReviewScreen, c: Colors, cx: &mut Context<Self>) -> AnyElement {
        // Every note and draft as a card under its line (or its file's header).
        let mut cards: Vec<(DiffAnnotation, Card)> = vec![];
        let mut place = |id: String, file: &str, line: u32, card: Card| {
            let id = ElementId::from(SharedString::from(id));
            let ann = if line > 0 {
                DiffAnnotation::line(
                    id.clone(),
                    DiffLinePosition::new(file.to_string(), DiffSide::Modified, line as usize),
                )
            } else {
                DiffAnnotation::file(id.clone(), file.to_string())
            };
            cards.push((ann, Card { id, ..card }));
        };
        for (i, n) in r.review.notes.iter().enumerate() {
            let color = if n.open { c.needs_you } else { c.fg2 };
            let label = if n.open { format!("{} · open", n.id) } else { n.id.clone() };
            let card = Card { id: ElementId::from(0usize), label, text: n.text.clone(), color, draft: None };
            place(format!("note-{i}"), &n.file, n.line, card);
        }
        for (i, d) in r.drafts.iter().enumerate() {
            let card = Card {
                id: ElementId::from(0usize),
                label: "You · pending".into(),
                text: d.body.clone(),
                color: c.active,
                draft: Some(i),
            };
            place(format!("draft-{i}"), &d.file, d.line, card);
        }
        let (annotations, cards): (Vec<_>, Vec<_>) = cards.into_iter().unzip();
        let weak = cx.entity().downgrade();
        let surface = c.surface;
        let render_card = move |a: &DiffAnnotation, _: &mut Window, _: &mut App| {
            let Some(card) = cards.iter().find(|k| &k.id == a.id()).cloned() else {
                return div().into_any_element();
            };
            let weak = weak.clone();
            v_flex()
                .mx_3()
                .my_1()
                .p_2()
                .gap_1()
                .rounded_md()
                .border_1()
                .border_color(card.color)
                .bg(surface)
                .child(
                    h_flex()
                        .gap_2()
                        .child(
                            div().t_tertiary().font_weight(FontWeight::BOLD).text_color(card.color).child(card.label),
                        )
                        .child(div().flex_1())
                        .when_some(card.draft, |d, i| {
                            d.child(
                                Button::new(SharedString::from(format!("rm-draft-{i}")))
                                    .xsmall()
                                    .ghost()
                                    .label("Remove")
                                    .on_click(move |_, _, cx| {
                                        let _ = weak.update(cx, |this, cx| {
                                            if let Some(r) = this.review_mut()
                                                && i < r.drafts.len()
                                            {
                                                r.drafts.remove(i);
                                            }
                                            cx.notify();
                                        });
                                    }),
                            )
                        }),
                )
                .child(div().t_secondary().child(card.text))
                .into_any_element()
        };
        let weak = cx.entity().downgrade();
        let diff = Diff::new(&r.diff)
            .flex_1()
            .min_h_0()
            .annotations(annotations)
            .render_annotation(render_card)
            .on_add_annotation(move |range, window, cx| {
                let _ = weak.update(cx, |this, cx| this.target_lines(range, window, cx));
            });

        let compose = r.target.as_ref().map(|t| {
            h_flex()
                .px_3()
                .py_2()
                .gap_2()
                .items_center()
                .border_b_1()
                .border_color(c.border)
                .child(div().t_tertiary().text_color(c.fg2).child(format!("Comment on {}", t.label())))
                .child(div().flex_1().child(Input::new(&r.comment)))
                .child(
                    Button::new("add-comment")
                        .small()
                        .primary()
                        .label("Add comment")
                        .on_click(cx.listener(|this, _, window, cx| this.add_draft(window, cx))),
                )
                .child(Button::new("cancel-comment").small().ghost().label("Cancel").on_click(cx.listener(
                    |this, _, _, cx| {
                        if let Some(r) = this.review_mut() {
                            r.target = None;
                        }
                        cx.notify();
                    },
                )))
        });
        let mode =
            Button::new("diff-mode").xsmall().ghost().label(if r.split { "Unified" } else { "Side by side" }).on_click(
                cx.listener(|this, _, _, cx| {
                    let Some(r) = this.review_mut() else { return };
                    r.split = !r.split;
                    let mode = if r.split { DiffMode::Split } else { DiffMode::Unified };
                    r.diff.clone().update(cx, |st, cx| st.set_mode(mode, cx));
                    cx.notify();
                }),
            );
        v_flex()
            .flex_1()
            .min_w_0()
            .min_h_0()
            .child(
                h_flex()
                    .px_3()
                    .py_1()
                    .gap_2()
                    .items_center()
                    .child(
                        div()
                            .t_tertiary()
                            .text_color(c.fg2)
                            .child("Hover a line and press + to comment; drag over line numbers for a range."),
                    )
                    .child(div().flex_1())
                    .child(mode),
            )
            .children(compose)
            .child(diff)
            .into_any_element()
    }

    fn render_review_code(&self, path: &str, text: &str, c: Colors, cx: &mut Context<Self>) -> AnyElement {
        const MAX_LINES: usize = 5000;
        let mono = cx.theme().mono_font_family.clone();
        let lines = text.lines().take(MAX_LINES).enumerate().map(|(i, l)| {
            h_flex()
                .gap_3()
                .child(div().w(px(48.)).flex_none().text_color(c.fg2).child(format!("{:>5}", i + 1)))
                .child(div().whitespace_nowrap().child(l.replace('\t', "    ")))
        });
        v_flex()
            .flex_1()
            .min_w_0()
            .min_h_0()
            .child(
                h_flex()
                    .px_3()
                    .py_1()
                    .gap_2()
                    .items_center()
                    .border_b_1()
                    .border_color(c.border)
                    .child(div().t_tertiary().font_weight(FontWeight::BOLD).child(path.to_string()))
                    .child(div().t_tertiary().text_color(c.fg2).child("as on the branch, read-only"))
                    .child(div().flex_1())
                    .child(Button::new("close-code").xsmall().ghost().label("Back to the diff").on_click(cx.listener(
                        |this, _, _, cx| {
                            if let Some(r) = this.review_mut() {
                                r.code = None;
                            }
                            cx.notify();
                        },
                    ))),
            )
            .child(
                v_flex()
                    .id("review-code")
                    .flex_1()
                    .min_h_0()
                    .p_2()
                    .overflow_scroll()
                    .font_family(mono)
                    .t_tertiary()
                    .children(lines)
                    .when(text.lines().count() > MAX_LINES, |d| {
                        d.child(div().text_color(c.fg2).child(format!("(first {MAX_LINES} lines)")))
                    }),
            )
            .into_any_element()
    }

    fn render_review_finish(&self, t: &Ticket, r: &ReviewScreen, c: Colors, cx: &mut Context<Self>) -> AnyElement {
        let gate = t.meta.status == Status::MergeReview;
        let pending = match r.drafts.len() {
            0 => String::new(),
            1 => "1 comment pending".into(),
            n => format!("{n} comments pending"),
        };
        v_flex()
            .px_4()
            .py_2()
            .gap_2()
            .border_t_1()
            .border_color(c.border)
            .bg(c.raised)
            .child(Textarea::new(&r.note))
            .child(
                h_flex()
                    .gap_2()
                    .items_center()
                    .when(gate, |d| {
                        d.child(Button::new("review-approve").primary().label("Approve & merge").on_click(
                            cx.listener(|this, _, window, cx| this.finish_review(ReviewVerdict::Approve, window, cx)),
                        ))
                        .child(
                            Button::new("review-changes").label("Request changes").on_click(cx.listener(
                                |this, _, window, cx| this.finish_review(ReviewVerdict::RequestChanges, window, cx),
                            )),
                        )
                    })
                    .child(Button::new("review-comment").ghost().label("Comment").on_click(
                        cx.listener(|this, _, window, cx| this.finish_review(ReviewVerdict::Comment, window, cx)),
                    ))
                    .child(div().t_tertiary().text_color(c.fg2).child(pending))
                    .when(!gate, |d| {
                        d.child(div().t_tertiary().text_color(c.fg2).child(format!(
                            "It's {}: you can comment now; approving waits until it reaches merge review.",
                            status_label(t.meta.status).to_lowercase()
                        )))
                    })
                    .children(r.error.clone().map(|e| div().t_tertiary().text_color(c.broken).child(e))),
            )
            .into_any_element()
    }
}

/// "+3" in one color and " −1" in another.
fn span_pair(a: String, ca: Hsla, b: String, cb: Hsla) -> Div {
    h_flex().t_tertiary().child(div().text_color(ca).child(a)).child(div().text_color(cb).child(b))
}

/// A review lane's badge text and hue.
fn lane_words(lane: autonomy::Lane, c: Colors) -> (&'static str, Hsla) {
    match lane {
        autonomy::Lane::Auto => ("Skim", c.done),
        autonomy::Lane::Targeted => ("Targeted review", c.working),
        autonomy::Lane::Deep => ("Deep review", c.needs_you),
    }
}
