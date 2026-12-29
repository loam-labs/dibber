//! Settings > Models > Images: which model makes a project's images, whether
//! it takes turns with the chat model, and a Test button that does one real turn.

use std::path::PathBuf;

use dibber_core::assets::swap::{AssetSetup, Trial, try_out};
use gpui_kit::component::button::Button;
use gpui_kit::component::select::Select;
use gpui_kit::component::switch::Switch;
use gpui_kit::component::{ActiveTheme, Disableable, Sizable, h_flex, v_flex};
use gpui_kit::prelude::FluentBuilder;
use gpui_kit::*;

use crate::settings::{SettingsView, section};
use crate::theme::{Type, radius};

/// The Test button's state, kept on `SettingsView`.
#[derive(Default)]
pub struct ImageTest {
    running: bool,
    /// Is batching on? Worked out when the page changes, not per frame: it
    /// looks at network addresses.
    batch: bool,
    /// The image it made, and what to say about it; or what went wrong.
    result: Option<Result<(PathBuf, String), String>>,
}

impl SettingsView {
    /// The dropdown's entries: value and title.
    pub(crate) fn image_choices(&self) -> Vec<(String, String)> {
        let mut out = vec![(String::new(), "None: agents work without images".to_string())];
        for (provider, ids) in &self.image_models {
            out.extend(ids.iter().map(|id| (format!("{provider}\n{id}"), format!("{provider}/{id}"))));
        }
        // Keep showing the saved model while its server is off.
        let current = self.current_image_model();
        if !out.iter().any(|(v, _)| *v == current) {
            out.push((current.clone(), current.replace('\n', "/")));
        }
        out
    }

    pub(crate) fn current_image_model(&self) -> String {
        let a = &self.draft.assets;
        if a.image_model.is_empty() { String::new() } else { format!("{}\n{}", a.image_provider, a.image_model) }
    }

    pub(crate) fn check_batching(&mut self) {
        self.image_test.batch = self.draft.batches_assets();
    }

    pub(crate) fn pick_image_model(&mut self, value: &str) {
        let (provider, model) = value.split_once('\n').unwrap_or(("", ""));
        self.draft.assets.image_provider = provider.to_string();
        self.draft.assets.image_model = model.to_string();
        self.image_test.result = None;
        self.check_batching();
    }

    /// Make one image with what the page says now, saved or not.
    fn test_images(&mut self, cx: &mut Context<Self>) {
        if let Err(e) = self.read_inputs(cx) {
            self.message = Some((false, e));
            cx.notify();
            return;
        }
        let draft = self.draft.clone();
        self.image_test.running = true;
        self.image_test.result = None;
        cx.notify();
        cx.spawn(async move |this, cx| {
            let result = cx
                .background_executor()
                .spawn(async move {
                    let setup =
                        AssetSetup::from_config(&draft)?.ok_or(anyhow::anyhow!("Pick an image model first."))?;
                    let trial = try_out(&setup)?;
                    // A new name each time, or the old picture stays cached.
                    let name = format!("dibber-image-test-{}.png", chrono::Utc::now().timestamp_millis());
                    let file = std::env::temp_dir().join(name);
                    std::fs::write(&file, &trial.image)?;
                    Ok::<_, anyhow::Error>((file, describe(&trial, setup.batch)))
                })
                .await;
            let _ = this.update(cx, |v, cx| {
                v.image_test.running = false;
                v.image_test.result = Some(result.map_err(|e| format!("{e:#}")));
                cx.notify();
            });
        })
        .detach();
    }

    pub(crate) fn render_images(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let t = cx.theme().clone();
        let muted = |s: String| div().t_tertiary().text_color(t.muted_foreground).child(s);
        let picked = !self.draft.assets.image_model.is_empty();
        let running = self.image_test.running;
        let row = h_flex()
            .gap_2()
            .items_center()
            .child(div().w(px(220.)).font_weight(FontWeight::BOLD).child("Image model"))
            .children(
                self.image_select().map(|s| div().w(px(420.)).child(Select::new(&s).small().menu_max_h(px(360.)))),
            )
            .child(
                Button::new("test-images")
                    .small()
                    .label(if running { "Making an image…" } else { "Test" })
                    .disabled(!picked || running)
                    .on_click(cx.listener(|this, _, _, cx| this.test_images(cx))),
            );
        let batch = v_flex()
            .gap_1()
            .child(
                Switch::new("batch-assets")
                    .small()
                    .checked(self.image_test.batch)
                    .label("Batch asset generation")
                    .on_click(cx.listener(|this, on: &bool, _, cx| {
                        this.draft.assets.batch = Some(*on);
                        this.check_batching();
                        this.dirty = true;
                        cx.notify();
                    })),
            )
            .child(muted(
                "Dibber unloads the chat model, makes every image that is ready, then brings the chat model back. \
                 Agents wait during that time. Turn it off if both models fit on your graphics card."
                    .into(),
            ));
        section("Images", &t).child(row).when(picked, |d| d.child(batch)).children(self.image_test.result.as_ref().map(
            |r| {
                match r {
                    Ok((file, text)) => h_flex()
                        .gap_2()
                        .items_center()
                        .child(img(file.clone()).size(px(96.)).rounded(px(radius::M)))
                        .child(div().t_secondary().child(text.clone())),
                    Err(e) => h_flex().child(div().t_secondary().text_color(t.danger).child(e.clone())),
                }
            },
        ))
    }
}

fn describe(t: &Trial, batch: bool) -> String {
    let mut s = format!("It works. The image took {:.0} seconds", t.made_in.as_secs_f64());
    if batch {
        s.push_str(&format!(" and the whole turn took {:.0}", t.total.as_secs_f64()));
    }
    s.push('.');
    if !t.stuck.is_empty() {
        s.push_str(&format!(
            " Dibber has no way to unload {} from memory, so batching can't make room for it.",
            t.stuck.join(" or ")
        ));
    }
    s
}
