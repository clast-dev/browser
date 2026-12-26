//! A driven page's popups, shown by the window (#488): Chromium draws a
//! `<select>`'s menu and a color picker in no frame, so the press answers
//! them and the window shows its own over the page.

use clast_browser_sdk::{DriveInput, Popup};
use gpui::{
    Context, CursorStyle, DispatchPhase, Entity, Hsla, MouseButton, MouseDownEvent, MouseMoveEvent,
    MouseUpEvent, Pixels, Point, ScrollHandle, ScrollStrategy, UniformListScrollHandle, Window,
    canvas, div, hsla, linear_color_stop, linear_gradient, prelude::*, px, rgb, uniform_list,
};

use super::{Command, Control, WatchWindow, scrollbar};
use crate::drive::{MenuRow, color_components, view_rect};
use crate::popup_panel::{ColorPicker, Menu, place};

const ROW: Pixels = px(24.);
const TEXT: Pixels = px(14.);
const ROW_PADDING: Pixels = px(10.);
const INDENT: Pixels = px(12.);
const CHECK: Pixels = px(18.);
/// At least this many rows show beside the control.
const MIN_ROWS: f32 = 3.;
/// More labels than this do not widen the menu; a longer one is cut off.
const MEASURED_ROWS: usize = 1000;

const INSET: Pixels = px(8.);
const SHADE_WIDTH: Pixels = px(208.);
const SHADE_HEIGHT: Pixels = px(110.);
const HUE_HEIGHT: Pixels = px(14.);
const FIELD_HEIGHT: Pixels = px(28.);
const BORDER: Pixels = px(1.);

pub(super) struct OpenPanel {
    id: u64,
    /// The control, in the page's CSS pixels.
    bounds: [f64; 4],
    /// The document it belongs to: the next one closes it.
    revision: u64,
    /// Where the pointer was last: it takes the highlight from the keys
    /// only by moving, not by resting where the menu opened.
    pointer: Point<Pixels>,
    kind: Kind,
}

enum Kind {
    Menu {
        menu: Menu,
        width: Pixels,
        scroll: UniformListScrollHandle,
    },
    Color {
        picker: ColorPicker,
        drag: Option<Part>,
        /// The page area can be too low for the picker.
        scroll: ScrollHandle,
    },
}

#[derive(Clone, Copy, PartialEq)]
enum Part {
    Shade,
    Hue,
}

impl OpenPanel {
    fn new(popup: &Popup, revision: u64, window: &Window) -> Self {
        let (Popup::Select { bounds, .. } | Popup::Color { bounds, .. }) = popup;
        let kind = match popup {
            Popup::Select {
                options, selected, ..
            } => {
                let menu = Menu::new(options, *selected);
                let scroll = UniformListScrollHandle::new();
                if let Some(row) = menu.active {
                    scroll.scroll_to_item(row, ScrollStrategy::Center);
                }
                Kind::Menu {
                    width: menu_width(&menu, window),
                    menu,
                    scroll,
                }
            }
            Popup::Color { value, .. } => Kind::Color {
                picker: ColorPicker::new(value),
                drag: None,
                scroll: ScrollHandle::new(),
            },
        };
        Self {
            id: popup.id(),
            bounds: [bounds.x, bounds.y, bounds.width, bounds.height],
            revision,
            pointer: window.mouse_position(),
            kind,
        }
    }
}

fn menu_width(menu: &Menu, window: &Window) -> Pixels {
    let style = window.text_style();
    let widest = menu
        .rows
        .iter()
        .take(MEASURED_ROWS)
        .map(|row| {
            let (text, indent) = match row {
                MenuRow::Group(label) => (label, px(0.)),
                MenuRow::Option { title, grouped, .. } => {
                    (title, if *grouped { INDENT } else { px(0.) })
                }
            };
            let run = style.to_run(text.len());
            let line = window.text_system().layout_line(text, TEXT, &[run], None);
            line.width + indent
        })
        .fold(px(0.), Pixels::max);
    // Rounded up: a label laid out in a fraction less would lose its end.
    (widest + CHECK + ROW_PADDING * 2. + BORDER * 2.).ceil() + px(1.)
}

impl WatchWindow {
    /// Shows the popup `control` has open, once: one the person closed or
    /// picked from stays closed, and one its drive no longer has closes.
    pub(super) fn track_popup(&mut self, control: &Control, window: &Window) {
        let popup = control.popup.as_deref();
        let id = popup.map(Popup::id);
        if self.popup.as_ref().is_some_and(|open| Some(open.id) != id) {
            self.popup = None;
        }
        if let Some(popup) = popup.filter(|_| id != self.last_popup) {
            self.last_popup = id;
            let empty = matches!(popup, Popup::Select { options, .. } if options.is_empty());
            match &self.frame {
                Some(frame)
                    if !empty
                        && frame.revision == self.input_revision.get()
                        && self.pending.is_none()
                        && self.address_bar.edit().is_none()
                        && self.ended.is_none() =>
                {
                    self.composer.cancel();
                    self.popup = Some(OpenPanel::new(popup, frame.revision, window));
                }
                _ => self.release_popup(popup.id()),
            }
        }
    }

    /// The tab shows another document, or this one anew: the popup's control
    /// is gone.
    pub(super) fn close_popup_of_another_document(&mut self) {
        let revision = self.frame.as_ref().map(|frame| frame.revision);
        if let Some(open) = self.popup.take_if(|open| Some(open.revision) != revision) {
            self.release_popup(open.id);
        }
    }

    pub(super) fn close_popup(&mut self, cx: &mut Context<Self>) {
        if let Some(open) = self.popup.take() {
            self.release_popup(open.id);
            cx.notify();
        }
    }

    /// Until this arrives, input queued before the window showed the popup
    /// does not reach the page.
    fn release_popup(&self, id: u64) {
        self.send.send(Command::ClosePopup(id)).ok();
    }

    fn pick_row(&mut self, row: usize, cx: &mut Context<Self>) {
        if let Some(OpenPanel {
            id,
            kind: Kind::Menu { menu, .. },
            ..
        }) = &self.popup
            && let Some(index) = menu.option(row)
        {
            self.input(DriveInput::Choose { popup: *id, index });
            self.close_popup(cx);
        }
    }

    fn set_color(&mut self, cx: &mut Context<Self>) {
        if let Some(OpenPanel {
            id,
            kind: Kind::Color { picker, .. },
            ..
        }) = &self.popup
            && let Some(value) = picker.value()
        {
            self.input(DriveInput::Color { popup: *id, value });
            self.close_popup(cx);
        }
    }

    /// Every key belongs to the open popup, also one it has no use for. A
    /// key still held from the page, or after the popup closed, does nothing.
    pub(super) fn popup_key_down(&mut self, event: &gpui::KeyDownEvent, cx: &mut Context<Self>) {
        cx.stop_propagation();
        let stroke = &event.keystroke;
        if !self.dialog_input.key_down(&stroke.key, event.is_held, true) {
            return;
        }
        let Some(open) = &mut self.popup else { return };
        let modifiers = stroke.modifiers;
        let chord = modifiers.control || modifiers.alt || modifiers.platform;
        match (&mut open.kind, stroke.key.as_str()) {
            (_, "escape") => self.close_popup(cx),
            (Kind::Menu { menu, .. }, "enter" | "space") if !chord => {
                if let Some(row) = menu.active {
                    self.pick_row(row, cx);
                }
            }
            (Kind::Menu { menu, scroll, .. }, key) if !chord => {
                let height = scroll.0.borrow().base_handle.bounds().size.height;
                if menu.step(key, (height / ROW) as usize)
                    && let Some(row) = menu.active
                {
                    scroll.scroll_to_item(row, ScrollStrategy::Nearest);
                }
            }
            (Kind::Color { .. }, "enter") if !chord => self.set_color(cx),
            (Kind::Color { picker, .. }, "backspace") if !chord => picker.backspace(),
            (Kind::Color { picker, .. }, "v") if modifiers.control && !modifiers.alt => {
                if let Some(text) = cx.read_from_clipboard().and_then(|item| item.text()) {
                    picker.paste(&text);
                }
            }
            (Kind::Color { picker, .. }, _) if !chord => {
                picker.type_text(stroke.key_char.as_deref().unwrap_or_default());
            }
            _ => {}
        }
        cx.notify();
    }

    /// The open popup over the page. It takes every press and scroll in the
    /// page area; a press beside its panel closes it.
    pub(super) fn popup_panel(&self, cx: &mut Context<Self>) -> Option<impl IntoElement> {
        let open = self.popup.as_ref()?;
        let page = self.page_bounds.get().size;
        let area = [f64::from(page.width), f64::from(page.height)];
        let anchor = view_rect(open.bounds, area, self.frame.as_ref()?.css)?;
        let (content, min_height) = match &open.kind {
            Kind::Menu { menu, width, .. } => (
                [
                    f64::from(*width).max(anchor[2]),
                    f64::from(ROW * menu.rows.len() as f32 + BORDER * 2.),
                ],
                f64::from(ROW * MIN_ROWS),
            ),
            Kind::Color { .. } => {
                let chrome = (INSET + BORDER) * 2.;
                let height =
                    f64::from(SHADE_HEIGHT + HUE_HEIGHT + FIELD_HEIGHT + INSET * 2. + chrome);
                ([f64::from(SHADE_WIDTH + chrome), height], height)
            }
        };
        let [x, y, width, height] =
            place(anchor, content, min_height, area).map(|side| px(side as f32));
        let body = match &open.kind {
            Kind::Menu { menu, scroll, .. } => menu_body(menu, scroll, cx).into_any_element(),
            Kind::Color { picker, scroll, .. } => div()
                .relative()
                .size_full()
                .child(
                    div()
                        .id("picker")
                        .size_full()
                        .overflow_y_scroll()
                        .track_scroll(scroll)
                        .child(color_body(picker, cx)),
                )
                .child(scrollbar(scroll.clone()))
                .into_any_element(),
        };
        let close =
            |view: &mut Self, _: &MouseDownEvent, _: &mut Window, cx: &mut Context<Self>| {
                view.close_popup(cx);
            };
        Some(
            div()
                .id(("popup", open.id))
                .absolute()
                .inset_0()
                .occlude()
                .cursor(CursorStyle::Arrow)
                .on_mouse_down(MouseButton::Left, cx.listener(close))
                .on_mouse_down(MouseButton::Right, cx.listener(close))
                .child(
                    div()
                        .absolute()
                        .left(x)
                        .top(y)
                        .w(width)
                        .h(height)
                        .occlude()
                        .overflow_hidden()
                        .bg(rgb(0x263346))
                        .border_1()
                        .border_color(rgb(0x7196c2))
                        .rounded_sm()
                        .shadow_md()
                        .text_color(rgb(0xf1f5f9))
                        .text_size(TEXT)
                        .child(body),
                ),
        )
    }
}

fn menu_body(
    menu: &Menu,
    scroll: &UniformListScrollHandle,
    cx: &mut Context<WatchWindow>,
) -> impl IntoElement {
    let rows = cx.processor(
        |view: &mut WatchWindow, range: std::ops::Range<usize>, _, cx| {
            let Some(OpenPanel {
                kind: Kind::Menu { menu, .. },
                ..
            }) = &view.popup
            else {
                return Vec::new();
            };
            range
                .filter_map(|index| Some(menu_row(index, menu.rows.get(index)?, menu.active, cx)))
                .collect()
        },
    );
    let list = uniform_list("options", menu.rows.len(), rows)
        .track_scroll(scroll)
        .size_full();
    let bar = scroll.0.borrow().base_handle.clone();
    div()
        .relative()
        .size_full()
        .child(list)
        .child(scrollbar(bar))
}

fn menu_row(
    index: usize,
    row: &MenuRow,
    active: Option<usize>,
    cx: &mut Context<WatchWindow>,
) -> gpui::Stateful<gpui::Div> {
    let base = div()
        .id(index)
        .flex()
        .w_full()
        .h(ROW)
        .px(ROW_PADDING)
        .items_center();
    match row {
        MenuRow::Group(label) => base
            .text_color(rgb(0xb9c9dd))
            .child(div().min_w_0().truncate().child(label.clone())),
        MenuRow::Option {
            title,
            enabled,
            chosen,
            grouped,
            ..
        } => base
            .when(active == Some(index), |row| row.bg(rgb(0x375d8c)))
            .when(!enabled, |row| row.opacity(0.5))
            .child(div().w(CHECK).flex_none().children(chosen.then_some("✓")))
            .when(*grouped, |row| row.child(div().w(INDENT).flex_none()))
            .child(div().min_w_0().truncate().child(title.clone()))
            .when(*enabled, |row| {
                row.cursor_pointer()
                    .on_mouse_move(cx.listener(move |view, event: &MouseMoveEvent, _, cx| {
                        if let Some(open) = &mut view.popup
                            && std::mem::replace(&mut open.pointer, event.position)
                                != event.position
                            && let Kind::Menu { menu, .. } = &mut open.kind
                            && menu.active.replace(index) != Some(index)
                        {
                            cx.notify();
                        }
                    }))
                    .on_click(cx.listener(move |view, _, _, cx| view.pick_row(index, cx)))
            }),
    }
}

fn color_body(picker: &ColorPicker, cx: &mut Context<WatchWindow>) -> impl IntoElement {
    let [hue, saturation, value] = picker.hsv.map(|part| part as f32);
    let marker = |x: Pixels, y: Pixels| {
        div()
            .absolute()
            .left(x - px(5.))
            .top(y - px(5.))
            .size(px(10.))
            .rounded_full()
            .border_1()
            .border_color(rgb(0x10151d))
            .child(
                div()
                    .size_full()
                    .rounded_full()
                    .border_2()
                    .border_color(rgb(0xffffff)),
            )
    };
    let fade = |angle, from: Hsla, to: Hsla| {
        div().absolute().inset_0().bg(linear_gradient(
            angle,
            linear_color_stop(from, 0.),
            linear_color_stop(to, 1.),
        ))
    };
    let shade = div()
        .relative()
        .flex_none()
        .w_full()
        .h(SHADE_HEIGHT)
        .bg(hsla(hue, 1., 0.5, 1.))
        .child(fade(90., hsla(0., 0., 1., 1.), hsla(0., 0., 1., 0.)))
        .child(fade(180., hsla(0., 0., 0., 0.), hsla(0., 0., 0., 1.)))
        .child(marker(
            SHADE_WIDTH * saturation,
            SHADE_HEIGHT * (1. - value),
        ))
        .child(pointer_area(cx.entity(), Part::Shade));
    let hues = div()
        .relative()
        .flex()
        .flex_none()
        .w_full()
        .h(HUE_HEIGHT)
        .children((0..6).map(|sixth| {
            let stop = |at: i32| hsla(at as f32 / 6., 1., 0.5, 1.);
            div().flex_1().h_full().bg(linear_gradient(
                90.,
                linear_color_stop(stop(sixth), 0.),
                linear_color_stop(stop(sixth + 1), 1.),
            ))
        }))
        .child(marker(SHADE_WIDTH * hue, HUE_HEIGHT / 2.))
        .child(pointer_area(cx.entity(), Part::Hue));
    let color = picker.value();
    let swatch = color.as_deref().and_then(color_components).map(|color| {
        let [r, g, b] = color.map(|part| part as f32);
        gpui::Rgba { r, g, b, a: 1. }
    });
    let field = div()
        .flex()
        .flex_none()
        .items_center()
        .gap(INSET)
        .h(FIELD_HEIGHT)
        .child(
            div()
                .size(px(20.))
                .flex_none()
                .rounded_sm()
                .border_1()
                .border_color(rgb(0x7196c2))
                .children(swatch.map(|color| div().size_full().bg(color))),
        )
        .child(
            div()
                .flex()
                .flex_1()
                .min_w_0()
                .items_center()
                .h_full()
                .px(px(6.))
                .border_1()
                .border_color(rgb(0x7196c2))
                .rounded_sm()
                .child(format!("#{}", picker.digits))
                .child(div().w(px(1.)).h(px(16.)).bg(rgb(0xf1f5f9))),
        )
        .child(
            div()
                .id("set-color")
                .flex()
                .flex_none()
                .items_center()
                .h_full()
                .px(px(10.))
                .rounded_sm()
                .bg(rgb(0x375d8c))
                .child("Set color")
                .map(|button| match color {
                    Some(_) => button
                        .cursor_pointer()
                        .on_click(cx.listener(|view, _, _, cx| view.set_color(cx))),
                    None => button.opacity(0.5),
                }),
        );
    div()
        .flex()
        .flex_col()
        .gap(INSET)
        .p(INSET)
        .child(shade)
        .child(hues)
        .child(field)
}

/// A press in this part of the picker sets the color, and dragging goes on
/// outside it.
fn pointer_area(view: Entity<WatchWindow>, part: Part) -> impl IntoElement {
    canvas(
        |_, _, _| {},
        move |bounds, (), window, _| {
            let pick = move |view: &mut WatchWindow, at: Point<Pixels>| {
                let Some(OpenPanel {
                    kind: Kind::Color { picker, .. },
                    ..
                }) = &mut view.popup
                else {
                    return;
                };
                let share = |at: Pixels, size: Pixels| f64::from((at / size).clamp(0., 1.));
                let x = share(at.x - bounds.left(), bounds.size.width);
                match part {
                    Part::Hue => picker.set_hue(x),
                    Part::Shade => {
                        let y = share(at.y - bounds.top(), bounds.size.height);
                        picker.set_shade(x, 1. - y);
                    }
                }
            };
            // The picker can be scrolled, so a part of this can be out of view.
            let shown = bounds.intersect(&window.content_mask().bounds);
            let pressed = view.clone();
            window.on_mouse_event(move |event: &MouseDownEvent, phase, _, cx| {
                if phase == DispatchPhase::Capture
                    && event.button == MouseButton::Left
                    && shown.contains(&event.position)
                {
                    pressed.update(cx, |view, cx| {
                        view.drag_color(Some(part));
                        pick(view, event.position);
                        cx.notify();
                    });
                }
            });
            let moved = view.clone();
            window.on_mouse_event(move |event: &MouseMoveEvent, phase, _, cx| {
                if phase != DispatchPhase::Capture || !moved.read(cx).drags_color(part) {
                    return;
                }
                moved.update(cx, |view, cx| {
                    if event.pressed_button == Some(MouseButton::Left) {
                        pick(view, event.position);
                        cx.notify();
                    } else {
                        view.drag_color(None);
                    }
                });
            });
            window.on_mouse_event(move |event: &MouseUpEvent, phase, _, cx| {
                if phase == DispatchPhase::Capture && event.button == MouseButton::Left {
                    view.update(cx, |view, _| view.drag_color(None));
                }
            });
        },
    )
    .absolute()
    .top_0()
    .left_0()
    .size_full()
}

impl WatchWindow {
    fn drag_color(&mut self, part: Option<Part>) {
        if let Some(OpenPanel {
            kind: Kind::Color { drag, .. },
            ..
        }) = &mut self.popup
        {
            *drag = part;
        }
    }

    fn drags_color(&self, part: Part) -> bool {
        matches!(
            &self.popup,
            Some(OpenPanel {
                kind: Kind::Color { drag, .. },
                ..
            }) if *drag == Some(part)
        )
    }
}
