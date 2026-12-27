//! Settings → Agent cursor: the presets, the values of `agent-cursor.json`
//! and their live preview.

use clast_browser_cursor::presets::Library;
use clast_browser_cursor::{Knob, Settings as CursorSettings};
use gpui_component::slider::{Slider, SliderEvent, SliderState};

use super::*;
use crate::settings::CURSOR_GROUPS;

mod preview;

/// The least window height at which the cursor preview stays in view.
const PINNED_PREVIEW: f32 = 600.;

const TINT: &str = "colour.tint";
/// The presets card's error key.
const PRESETS: &str = "presets";

pub(super) struct CursorUi {
    cursor: Result<CursorSettings, String>,
    presets: Library,
    /// Set when the presets file was unreadable and was kept aside.
    preset_notice: Option<String>,
    /// The cursor values before the last preset was used or the defaults
    /// came back; kept while this view is open.
    undo: Option<model::Undo>,
    preset_name: Entity<InputState>,
    preview: Entity<preview::Preview>,
    advanced: bool,
    sliders: Vec<(&'static Knob, Entity<SliderState>)>,
    tint: Entity<InputState>,
    /// The cursor files' modification times when last read.
    read: [Option<SystemTime>; 2],
    _subscriptions: Vec<Subscription>,
}

fn knob_id(knob: &Knob) -> String {
    format!("{}.{}", knob.group, knob.name)
}

/// Whether the setting shows without Advanced.
fn is_primary(name: &str) -> bool {
    matches!(name, "size_px" | "glide_speed")
}

impl CursorUi {
    pub(super) fn new(
        reduce_motion: fn() -> bool,
        window: &mut Window,
        cx: &mut Context<SettingsView>,
    ) -> Self {
        let mut subscriptions = Vec::new();
        let tint = cx.new(|cx| InputState::new(window, cx).placeholder("#8ccaff"));
        subscriptions.push(
            cx.subscribe_in(&tint, window, |view, input, event, window, cx| {
                if view.saves(TINT, event) {
                    let text = input.read(cx).value();
                    view.edit_cursor(TINT, window, cx, |dir| model::set_tint(dir, &text));
                } else if matches!(event, InputEvent::Change) {
                    cx.notify();
                }
            }),
        );
        let preset_name = cx.new(|cx| InputState::new(window, cx).placeholder("Preset name"));
        subscriptions.push(
            cx.subscribe_in(&preset_name, window, |view, _, event, window, cx| {
                if matches!(event, InputEvent::PressEnter { .. }) {
                    view.save_preset(window, cx);
                }
            }),
        );
        let sliders = CursorSettings::knobs()
            .map(|knob| {
                let step = ((knob.max - knob.min) / 200.).max(0.001);
                let slider = cx.new(|_| {
                    SliderState::new()
                        .min(knob.min)
                        .max(knob.max)
                        .step(step)
                        .default_value(knob.default)
                });
                subscriptions.push(cx.subscribe_in(
                    &slider,
                    window,
                    move |view, _, event: &SliderEvent, window, cx| match event {
                        SliderEvent::Release(value) => {
                            let value = value.start();
                            view.edit_cursor(&knob_id(knob), window, cx, |dir| {
                                model::set_knob(dir, knob, Some(value))
                            });
                        }
                        // The value label follows the thumb.
                        SliderEvent::Change(_) => {
                            if let Some(ui) = &view.cursor {
                                let saved = ui.cursor.clone().unwrap_or_default();
                                let settings = preview::shown(ui, saved, cx);
                                ui.preview
                                    .update(cx, |preview, _| preview.show(knob.name, &settings));
                            }
                            cx.notify();
                        }
                    },
                ));
                (knob, slider)
            })
            .collect();
        let preview = cx.new(|cx| preview::Preview::new(reduce_motion, window, cx));
        subscriptions.push(cx.observe(&preview, |_, _, cx| cx.notify()));
        Self {
            cursor: Ok(CursorSettings::default()),
            presets: Library::default(),
            preset_notice: None,
            undo: None,
            preset_name,
            preview,
            advanced: false,
            sliders,
            tint,
            read: [None; 2],
            _subscriptions: subscriptions,
        }
    }

    /// Opens Advanced when only it shows the setting `name`.
    pub(super) fn reveal(&mut self, name: &str) {
        self.advanced |= !is_primary(name);
    }
}

impl SettingsView {
    fn cursor_stamps(&self) -> [Option<SystemTime>; 2] {
        [
            modified(&model::cursor_path(&self.state_dir)),
            modified(&model::presets_path(&self.state_dir)),
        ]
    }

    /// Reads the cursor's files again and shows their values in every
    /// control without unsaved typing.
    pub(super) fn reload_cursor(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let read = self.cursor_stamps();
        let tint_typed = self.is_typed(TINT);
        let Some(ui) = &mut self.cursor else {
            return;
        };
        ui.read = read;
        ui.cursor = model::cursor_settings(&self.state_dir);
        let (presets, notice) = model::cursor_presets(&self.state_dir);
        ui.presets = presets;
        ui.preset_notice = notice.or(ui.preset_notice.take());
        let cursor = ui.cursor.clone().unwrap_or_default();
        if !tint_typed {
            show(&ui.tint, &cursor.colour.tint.to_string(), window, cx);
        }
        let mut changed = None;
        for (knob, slider) in &ui.sliders {
            let value = cursor.get(knob);
            if knob.group == "motion" && slider.read(cx).value().start() != value {
                changed.get_or_insert(knob.name);
            }
            slider.update(cx, |slider, cx| slider.set_value(value, window, cx));
        }
        // A reset, a preset or an edited file shows on the pages as a moved
        // slider does. `set_value` emits no `Change`.
        if let Some(name) = changed {
            ui.preview.update(cx, |preview, _| {
                if preview.drawn(0).is_some() {
                    preview.show(name, &cursor);
                }
            });
        }
        cx.notify();
    }

    /// Follows hand edits to the cursor's files and the system's Reduce
    /// Motion, and moves pages on that stopped while the window was covered.
    pub(super) fn poll_cursor(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(ui) = &self.cursor else {
            return;
        };
        let read = ui.read;
        if self.shows(Section::AgentCursor, cx)
            && ui.preview.update(cx, |preview, _| {
                preview.refresh_motion() || (window.is_visible() && preview.stalled())
            })
        {
            cx.notify();
        }
        if self.cursor_stamps() != read {
            // Unsaved typing, and any refusal of it, stay: the reload shows
            // the file only in untouched fields.
            self.reload_cursor(window, cx);
        }
    }

    /// Like [`Self::edit`] for a write to the cursor's files.
    fn edit_cursor(
        &mut self,
        id: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
        write: impl FnOnce(&Path) -> Result<(), String>,
    ) -> bool {
        let saved = self.edit(id, window, cx, write);
        if saved {
            if id == PRESETS
                && let Some(ui) = &mut self.cursor
            {
                ui.preset_notice = None;
            }
            self.reload_cursor(window, cx);
        }
        saved
    }

    /// The tint's part of [`Self::save_typed`].
    pub(super) fn save_typed_tint(&mut self, window: &mut Window, cx: &mut Context<Self>) -> bool {
        let Some(ui) = self.cursor.as_ref().filter(|_| self.is_typed(TINT)) else {
            return true;
        };
        // No field is drawn while the file cannot be read.
        let (tint, drawn) = (ui.tint.clone(), ui.cursor.is_ok());
        let text = tint.read(cx).value();
        if self.edit_cursor(TINT, window, cx, |dir| model::set_tint(dir, &text)) {
            return true;
        }
        let error = self.error(TINT).cloned().unwrap_or_default();
        if !self.told.insert((TINT, error)) {
            return true;
        }
        self.go_to(Section::AgentCursor, Target::Tint, window, cx);
        if drawn {
            tint.update(cx, |input, cx| input.focus(window, cx));
        }
        false
    }

    /// Moves the slider for `group.name` by `delta`, as an arrow key on the
    /// focused slider does. Returns whether the view has that slider. For
    /// the native shell checks.
    pub fn step_cursor_slider(
        &self,
        knob: &str,
        delta: f32,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        let sliders = self.cursor.iter().flat_map(|ui| &ui.sliders);
        let Some((_, slider)) = sliders.into_iter().find(|(k, _)| knob_id(k) == knob) else {
            return false;
        };
        slider.update(cx, |slider, cx| slider.step_thumb(false, delta, window, cx));
        true
    }

    /// What sample page `index` of the cursor preview last drew: the
    /// settings, the cursor's place and, while it plays, its round's time.
    /// For the native shell checks.
    pub fn cursor_preview_frame(
        &self,
        index: usize,
        cx: &App,
    ) -> Option<(CursorSettings, Option<[f32; 2]>, Option<f64>)> {
        self.cursor.as_ref()?.preview.read(cx).drawn(index)
    }

    /// The preview and the controls, and what stays in view over them in place
    /// of the heading.
    pub(super) fn cursor_section(
        &self,
        ui: &CursorUi,
        height: gpui::Pixels,
        cx: &mut Context<Self>,
    ) -> (AnyElement, Option<AnyElement>) {
        let controls = self.cursor_controls(ui, cx);
        let Ok(cursor) = ui.cursor else {
            return (controls, None);
        };
        // The cursor preview stays in view above its settings when that
        // leaves them enough room.
        if height >= theme::ui(PINNED_PREVIEW) {
            let pinned = div()
                .flex_shrink_0()
                .max_w(page_width())
                .flex()
                .flex_col()
                .gap(theme::ui(10.))
                .px(theme::ui(28.))
                .pt(theme::ui(16.))
                .pb(theme::ui(4.))
                .child(self.cursor_heading(ui, cx))
                .child(preview::panel(ui, cursor, cx));
            return (controls, Some(pinned.into_any_element()));
        }
        let preview = div()
            .flex()
            .flex_col()
            .gap(theme::ui(10.))
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap_2()
                    .child(preview::play_button(ui, cx))
                    .child(preview::hint(ui, cx)),
            )
            .child(preview::panel(ui, cursor, cx));
        let section = div().flex().flex_col().gap_4();
        (
            section.child(preview).child(controls).into_any_element(),
            None,
        )
    }

    /// The section's title with the preview's button, in one row.
    fn cursor_heading(&self, ui: &CursorUi, cx: &mut Context<Self>) -> AnyElement {
        let heading = div()
            .flex()
            .items_center()
            .gap_2()
            .h(theme::ui(28.))
            .child(
                div()
                    .flex_1()
                    .text_lg()
                    .text_color(theme::FG)
                    .child(Section::AgentCursor.label()),
            )
            .child(preview::hint(ui, cx))
            .child(preview::play_button(ui, cx));
        self.mark_row(Target::Section, heading)
    }

    fn cursor_controls(&self, ui: &CursorUi, cx: &mut Context<Self>) -> AnyElement {
        let cursor = match &ui.cursor {
            Ok(cursor) => cursor,
            Err(error) => return problem(error.clone()),
        };
        let mut primary = |name| {
            let (knob, slider) = ui.sliders.iter().find(|(k, _)| k.name == name).unwrap();
            self.knob_row(cursor, knob, slider, cx)
        };
        let size = primary("size_px");
        let motion = primary("glide_speed");
        let tint = self.mark_row(
            Target::Tint,
            setting_row(
                model::TINT_LABEL,
                Some(model::TINT_HINT.into()),
                None,
                self.error(TINT).cloned(),
                div()
                    .flex()
                    .items_center()
                    .gap_2()
                    .w(theme::ui(CONTROL_WIDTH))
                    .child(text_field(&ui.tint))
                    .child(
                        Button::new("reset-tint")
                            .ghost()
                            .xsmall()
                            .icon(IconName::RotateCcw)
                            .tooltip("Reset tint")
                            .accessibility_label("Reset tint")
                            .on_click(cx.listener(|view, _, window, cx| {
                                view.edit_cursor(TINT, window, cx, |dir| model::set_tint(dir, ""));
                            })),
                    )
                    .into_any_element(),
            ),
        );
        div()
            .flex()
            .flex_col()
            .gap_4()
            .child(self.preset_card(ui, cursor, cx))
            .child(card().child(size).child(tint).child(motion))
            .child(
                Button::new("advanced-cursor")
                    .ghost()
                    .small()
                    .icon(if ui.advanced {
                        IconName::ChevronDown
                    } else {
                        IconName::ChevronRight
                    })
                    .label("Advanced")
                    .on_click(cx.listener(|view, _, _, cx| {
                        if let Some(ui) = &mut view.cursor {
                            ui.advanced = !ui.advanced;
                            cx.notify();
                        }
                    })),
            )
            .children(
                CURSOR_GROUPS
                    .into_iter()
                    .filter(|_| ui.advanced)
                    .map(|(group, heading)| {
                        div()
                            .flex()
                            .flex_col()
                            .gap_2()
                            .child(
                                div()
                                    .text_size(theme::ui(theme::TEXT_XS))
                                    .text_color(theme::FG_3)
                                    .child(heading.to_uppercase()),
                            )
                            .child(
                                card().children(
                                    ui.sliders
                                        .iter()
                                        .filter(|(knob, _)| {
                                            knob.group == group && !is_primary(knob.name)
                                        })
                                        .map(|(knob, slider)| {
                                            self.knob_row(cursor, knob, slider, cx)
                                        }),
                                ),
                            )
                    }),
            )
            .child(
                div()
                    .text_size(theme::ui(theme::TEXT_XS))
                    .text_color(theme::FG_3)
                    .child(format!(
                        "Saved in {}.",
                        model::cursor_path(&self.state_dir).display()
                    )),
            )
            .into_any_element()
    }

    /// Runs a presets-file change, and shows the notice when it set a
    /// corrupt file aside.
    fn edit_presets(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
        write: impl FnOnce(&Path) -> Result<Option<String>, String>,
    ) -> bool {
        let mut notice = None;
        let saved = self.edit_cursor(PRESETS, window, cx, |dir| write(dir).map(|n| notice = n));
        if saved && let Some(ui) = &mut self.cursor {
            // Only the change that replaces the values keeps an undo point.
            ui.undo = None;
            if notice.is_some() {
                ui.preset_notice = notice;
            }
            cx.notify();
        }
        saved
    }

    /// Like [`Self::edit_presets`] for a change that replaces the cursor's
    /// values: on success the values from before can be put back.
    fn replace_cursor(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
        write: impl FnOnce(&Path) -> Result<Option<String>, String>,
    ) {
        let point = self
            .cursor
            .as_ref()
            .and_then(|ui| model::undo_point(&self.state_dir, &ui.presets));
        if self.edit_presets(window, cx, write)
            && let Some(ui) = &mut self.cursor
        {
            ui.undo = point;
        }
    }

    fn save_preset(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(ui) = &self.cursor else {
            return;
        };
        let name = ui.preset_name.read(cx).value().to_string();
        if self.edit_presets(window, cx, |dir| model::save_preset(dir, &name))
            && let Some(ui) = &self.cursor
        {
            show(&ui.preset_name, "", window, cx);
        }
    }

    fn preset_card(
        &self,
        ui: &CursorUi,
        cursor: &CursorSettings,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let active = ui.presets.active();
        let edited = active
            .as_ref()
            .is_some_and(|e| e.settings.to_value() != cursor.to_value());
        let rows = ui
            .presets
            .entries()
            .into_iter()
            .enumerate()
            .map(|(i, entry)| {
                let is_active = active.as_ref().is_some_and(|a| a.name == entry.name);
                let name = entry.name.clone();
                let button = |id: &'static str, label: &'static str| {
                    Button::new(SharedString::from(format!("preset-{id}-{i}")))
                        .ghost()
                        .xsmall()
                        .label(label)
                        .accessibility_label(format!("{label} {}", entry.name))
                };
                let mut buttons = div().flex().items_center().gap_1().child(
                    button("duplicate", "Duplicate").on_click(cx.listener({
                        let name = name.clone();
                        move |view, _, window, cx| {
                            view.edit_presets(window, cx, |dir| {
                                model::duplicate_preset(dir, &name)
                            });
                        }
                    })),
                );
                if !entry.builtin {
                    buttons = buttons.child(button("delete", "Delete").on_click(cx.listener({
                        let name = name.clone();
                        move |view, _, window, cx| {
                            view.edit_presets(window, cx, |dir| model::delete_preset(dir, &name));
                        }
                    })));
                }
                let mut label = div().flex().items_center().gap_2().child(
                    div()
                        .when(is_active, |d| d.font_weight(gpui::FontWeight::SEMIBOLD))
                        .child(entry.name.clone()),
                );
                for tag in [
                    entry.builtin.then_some("Built in"),
                    (is_active && !edited).then_some("In use"),
                    (is_active && edited).then_some("In use, edited"),
                ]
                .into_iter()
                .flatten()
                {
                    label = label.child(
                        div()
                            .text_size(theme::ui(theme::TEXT_XS))
                            .text_color(theme::FG_3)
                            .child(tag),
                    );
                }
                div()
                    .flex()
                    .items_center()
                    .justify_between()
                    .gap_4()
                    .px(theme::ui(14.))
                    .py(theme::ui(6.))
                    .border_b_1()
                    .border_color(theme::LINE)
                    .child(
                        div()
                            .id(SharedString::from(format!("preset-use-{i}")))
                            .role(gpui::Role::Button)
                            .aria_label(format!("Use {}", entry.name))
                            .tab_stop(true)
                            .flex_1()
                            .py(theme::ui(4.))
                            .rounded(theme::RADIUS_SM)
                            .cursor_pointer()
                            .hover(|row| row.bg(theme::SURFACE_2))
                            .focus_visible(|row| row.bg(theme::SURFACE_3))
                            .child(label)
                            .on_click(cx.listener(move |view, _, window, cx| {
                                view.replace_cursor(window, cx, |dir| {
                                    model::use_preset(dir, &name)
                                });
                            })),
                    )
                    .child(buttons)
            });
        let custom = active.clone().filter(|e| !e.builtin);
        let can_rename = custom.is_some();
        let rename_label = custom.as_ref().map_or_else(
            || "Rename".to_owned(),
            |e| format!("Rename \u{201c}{}\u{201d}", e.name),
        );
        let controls = div()
            .flex()
            .flex_wrap()
            .items_center()
            .gap_2()
            .px(theme::ui(14.))
            .py(theme::ui(10.))
            .child(
                div()
                    .flex_1()
                    .min_w(theme::ui(160.))
                    .child(text_field(&ui.preset_name)),
            )
            .child(
                Button::new("preset-save")
                    .small()
                    .label("Save current as new")
                    .on_click(cx.listener(|view, _, window, cx| view.save_preset(window, cx))),
            )
            .child(
                Button::new("preset-rename")
                    .small()
                    .label(rename_label)
                    .disabled(!can_rename)
                    .on_click(cx.listener(|view, _, window, cx| {
                        let Some(ui) = &view.cursor else {
                            return;
                        };
                        let to = ui.preset_name.read(cx).value().to_string();
                        let Some(from) = ui.presets.active().map(|e| e.name) else {
                            return;
                        };
                        let rename = |dir: &Path| model::rename_preset(dir, &from, &to);
                        if view.edit_presets(window, cx, rename)
                            && let Some(ui) = &view.cursor
                        {
                            show(&ui.preset_name, "", window, cx);
                        }
                    })),
            )
            .children(custom.filter(|_| edited).map(|entry| {
                let name = entry.name.clone();
                Button::new("preset-update")
                    .small()
                    .label(format!("Update \u{201c}{}\u{201d}", entry.name))
                    .on_click(cx.listener(move |view, _, window, cx| {
                        view.edit_presets(window, cx, |dir| model::update_preset(dir, &name));
                    }))
            }))
            .child(
                Button::new("preset-restore")
                    .small()
                    .label("Restore defaults")
                    .on_click(cx.listener(|view, _, window, cx| {
                        view.replace_cursor(window, cx, model::restore_cursor_defaults);
                    })),
            )
            .children(ui.undo.clone().map(|undo| {
                Button::new("preset-undo")
                    .small()
                    .label("Undo")
                    .accessibility_label("Undo the last preset or restore")
                    .on_click(cx.listener(move |view, _, window, cx| {
                        view.edit_presets(window, cx, |dir| model::undo_cursor(dir, &undo));
                    }))
            }));
        let note = |text: String, color: theme::Oklch| {
            div()
                .px(theme::ui(14.))
                .pb(theme::ui(8.))
                .text_size(theme::ui(theme::TEXT_XS))
                .text_color(color)
                .child(text)
        };
        card()
            .child(
                div()
                    .px(theme::ui(14.))
                    .pt(theme::ui(10.))
                    .pb(theme::ui(4.))
                    .text_size(theme::ui(theme::TEXT_XS))
                    .text_color(theme::FG_3)
                    .child("PRESETS"),
            )
            .children(rows)
            .child(controls)
            .children(
                self.error(PRESETS)
                    .cloned()
                    .map(|error| note(error, theme::NEGATIVE)),
            )
            .children(ui.preset_notice.clone().map(|text| note(text, theme::FG_3)))
            .into_any_element()
    }

    fn knob_row(
        &self,
        cursor: &CursorSettings,
        knob: &'static Knob,
        slider: &Entity<SliderState>,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let shown = slider.read(cx).value().start();
        let changed = cursor.get(knob) != knob.default;
        let doc = knob.doc.trim();
        let unit = match knob.name {
            "size_px" => " pt",
            "glide_speed" => " pt/s",
            "light_angle" => "°",
            "refraction" | "bevel" | "frost" | "spec_width" | "shadow_blur" | "shadow_offset"
            | "drift" | "ripple_size" | "ripple_width" => " u",
            "ripple_time" | "glide_min" | "glide_max" | "drag_step" | "dip_in" | "dip_out"
            | "fade_in" | "fade_out" | "outline_hold" | "outline_fade" | "idle_rest"
            | "idle_ease" => " s",
            _ => "",
        };
        let control = div()
            .flex()
            .items_center()
            .gap_2()
            .child(
                div()
                    .w(theme::ui(CONTROL_WIDTH))
                    .child(Slider::new(slider).accessibility_label(model::knob_label(knob))),
            )
            .child(
                div()
                    .w(theme::ui(80.))
                    .text_right()
                    .text_color(theme::FG_2)
                    .child(format!("{shown:.2}{unit}")),
            )
            .child(div().w(theme::ui(22.)).when(changed, |slot| {
                slot.child(
                    Button::new(SharedString::from(format!("reset-{}", knob_id(knob))))
                        .ghost()
                        .xsmall()
                        .icon(IconName::RotateCcw)
                        .tooltip(format!("Reset to {}", knob.default))
                        .accessibility_label(format!("Reset {}", model::knob_label(knob)))
                        .on_click(cx.listener(move |view, _, window, cx| {
                            view.edit_cursor(&knob_id(knob), window, cx, |dir| {
                                model::set_knob(dir, knob, None)
                            });
                        })),
                )
            }));
        self.mark_row(
            Target::Knob(knob.group, knob.name),
            setting_row(
                model::knob_label(knob),
                (!doc.is_empty()).then(|| doc.to_owned()),
                None,
                self.error(&knob_id(knob)).cloned(),
                control.into_any_element(),
            ),
        )
    }
}

#[cfg(test)]
mod tests {
    use gpui::{TestAppContext, VisualTestContext};

    use super::super::tests::{OFFER, open};
    use super::*;

    fn show_cursor(view: &Entity<SettingsView>, cx: &mut VisualTestContext) {
        view.update(cx, |view, cx| view.open(Section::AgentCursor, cx));
        cx.run_until_parked();
    }

    fn size(dir: &Path) -> f32 {
        model::cursor_settings(dir).unwrap().visibility.size_px
    }

    /// What the slider for the cursor's size stands at.
    fn shown_size(view: &Entity<SettingsView>, cx: &VisualTestContext) -> f32 {
        view.read_with(cx, |view, cx| {
            let sliders = &view.cursor.as_ref().unwrap().sliders;
            let (_, slider) = sliders.iter().find(|(k, _)| k.name == "size_px").unwrap();
            slider.read(cx).value().start()
        })
    }

    /// A slider writes the file, a preset takes its values over, Undo puts
    /// them back, and a hand edit reaches the open view.
    #[gpui::test]
    fn the_controls_and_the_file_follow_each_other(cx: &mut TestAppContext) {
        let dir = tempfile::tempdir().unwrap();
        let (view, cx) = open(OFFER, dir.path(), cx);
        show_cursor(&view, cx);
        let default = shown_size(&view, cx);
        assert!(view.update_in(cx, |view, window, cx| {
            view.step_cursor_slider("visibility.size_px", 5., window, cx)
        }));
        cx.run_until_parked();
        let moved = shown_size(&view, cx);
        assert!(moved > default);
        assert_eq!(size(dir.path()), moved);

        view.update_in(cx, |view, window, cx| {
            view.replace_cursor(window, cx, model::restore_cursor_defaults);
        });
        assert_eq!(
            (size(dir.path()), shown_size(&view, cx)),
            (default, default)
        );
        view.update_in(cx, |view, window, cx| {
            let undo = view.cursor.as_ref().unwrap().undo.clone().unwrap();
            view.edit_presets(window, cx, |dir| model::undo_cursor(dir, &undo));
        });
        assert_eq!((size(dir.path()), shown_size(&view, cx)), (moved, moved));

        let knob = CursorSettings::knobs().find(|k| k.name == "size_px");
        model::set_knob(dir.path(), knob.unwrap(), Some(default)).unwrap();
        cx.executor().advance_clock(POLL * 2);
        cx.run_until_parked();
        assert_eq!(shown_size(&view, cx), default);
    }

    /// Neither the service's answer nor an edit of `settings.toml` moves a
    /// slider that the person holds.
    #[gpui::test]
    fn only_the_cursors_files_move_a_held_slider(cx: &mut TestAppContext) {
        let dir = tempfile::tempdir().unwrap();
        let (view, cx) = open(OFFER, dir.path(), cx);
        show_cursor(&view, cx);
        let knob = CursorSettings::knobs().find(|k| k.name == "size_px");
        let largest = knob.unwrap().max;
        view.update_in(cx, |view, window, cx| {
            let sliders = &view.cursor.as_ref().unwrap().sliders;
            let (_, slider) = sliders.iter().find(|(k, _)| k.name == "size_px").unwrap();
            slider.update(cx, |slider, cx| slider.set_value(largest, window, cx));
            view.show_running(None, window, cx);
        });
        assert_eq!(shown_size(&view, cx), largest, "an answer");
        service::set(dir.path(), Key::MaxLoaded.name(), "6").unwrap();
        cx.executor().advance_clock(POLL * 2);
        cx.run_until_parked();
        let read = view.read_with(cx, |view, _| view.value(Key::MaxLoaded) == Some("6"));
        assert!(read, "the edit was read");
        assert_eq!(shown_size(&view, cx), largest, "an edit");
    }

    #[gpui::test]
    fn a_refused_tint_stays_with_its_reason(cx: &mut TestAppContext) {
        let dir = tempfile::tempdir().unwrap();
        let (view, cx) = open(OFFER, dir.path(), cx);
        show_cursor(&view, cx);
        let tint = view.read_with(cx, |view, _| view.cursor.as_ref().unwrap().tint.clone());
        tint.update_in(cx, |input, window, cx| {
            input.focus(window, cx);
            input.set_value("", window, cx);
            input.insert("blue-ish".to_owned(), window, cx);
        });
        cx.run_until_parked();
        cx.simulate_keystrokes("enter");
        assert!(view.read_with(cx, |view, _| view.error(TINT).is_some()));
        assert!(!model::cursor_path(dir.path()).exists());

        // An edit of the file by hand shows, but not over the refused text.
        let knob = CursorSettings::knobs().find(|k| k.name == "size_px");
        let largest = knob.unwrap().max;
        model::set_knob(dir.path(), knob.unwrap(), Some(largest)).unwrap();
        cx.executor().advance_clock(POLL * 2);
        cx.run_until_parked();
        assert_eq!(shown_size(&view, cx), largest);
        assert!(view.read_with(cx, |view, _| view.error(TINT).is_some()));
        assert_eq!(tint.read_with(cx, |input, _| input.value()), "blue-ish");
    }

    #[gpui::test]
    fn a_typed_tint_is_saved_when_the_window_goes_on(cx: &mut TestAppContext) {
        let dir = tempfile::tempdir().unwrap();
        let (view, cx) = open(OFFER, dir.path(), cx);
        let tint = view.read_with(cx, |view, _| view.cursor.as_ref().unwrap().tint.clone());
        let mut leave = |text: &'static str| {
            tint.update_in(cx, |input, window, cx| {
                input.set_value("", window, cx);
                input.insert(text.to_owned(), window, cx);
            });
            cx.run_until_parked();
            [(); 2].map(|()| {
                let left = view.update_in(cx, |view, window, cx| view.save_typed(window, cx));
                let focused = cx.update(|window, cx| tint.focus_handle(cx).is_focused(window));
                let saved = model::cursor_settings(dir.path()).unwrap().colour.tint;
                (left, focused, saved.to_string())
            })
        };
        let red = "#ff0000".to_owned();
        assert_eq!(leave("#ff0000")[0], (true, false, red.clone()));
        // It holds the window back once, at the field.
        let refused = leave("blue-ish");
        assert_eq!(refused, [(false, true, red.clone()), (true, true, red)]);
        assert!(view.read_with(cx, |view, _| {
            view.error(TINT).is_some() && view.section() == Section::AgentCursor
        }));
    }

    /// A search that leads to a setting under Advanced opens it.
    #[gpui::test]
    fn a_hit_under_advanced_opens_it(cx: &mut TestAppContext) {
        let dir = tempfile::tempdir().unwrap();
        let (view, cx) = open(OFFER, dir.path(), cx);
        for (text, name, opens) in [
            ("glide speed", "glide_speed", false),
            ("frost", "frost", true),
        ] {
            let entry = OFFER.find(text)[0];
            assert!(matches!(entry.target, Target::Knob(_, found) if found == name));
            view.update_in(cx, |view, window, cx| view.jump(entry, window, cx));
            let marked = view.read_with(cx, |view, _| view.marked());
            assert_eq!(marked, Some((Section::AgentCursor, entry.target)));
            let advanced = view.read_with(cx, |view, _| view.cursor.as_ref().unwrap().advanced);
            assert_eq!(advanced, opens, "{text}");
        }
    }

    #[gpui::test]
    fn a_window_without_the_section_keeps_no_cursor(cx: &mut TestAppContext) {
        let dir = tempfile::tempdir().unwrap();
        let sections = &[Section::Tabs];
        let (view, cx) = open(Offer { sections, ..OFFER }, dir.path(), cx);
        cx.executor().advance_clock(POLL * 2);
        cx.run_until_parked();
        assert!(view.read_with(cx, |view, _| view.cursor.is_none()));
    }
}
