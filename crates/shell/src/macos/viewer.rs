//! Note captures live above the native page. Decode each requested PNG
//! once per viewer, independently of GPUI's thumbnail asset cache.
use std::sync::Arc;
use std::time::Instant;

use gpui::{
    Context, FocusHandle, Image, MouseButton, Pixels, Point, RenderImage, Task, Window, div, img,
    point, prelude::*, px,
};
use gpui_component::{
    Disableable as _, FocusTrapElement as _, Selectable as _, Sizable as _, StyledExt as _,
    button::{Button, ButtonVariants as _},
};

use super::{Shell, focus_chrome, theme};

const BAR: f32 = 52.;
const OPTIONS: f32 = 44.;
/// The dark edge that keeps the divider visible over light captures.
const EDGE: theme::Oklch = theme::translucent(theme::BG, 0.6);
/// The divider's grip at rest, before it grows toward the pointer.
const GRIP: [f32; 2] = [12., 56.];
/// The grip's scale under the pointer, and while pressed or dragged.
const GRIP_HOVER: f32 = 1.15;
const GRIP_PRESSED: f32 = 1.25;
/// The pressed grip's ring: the focus color reads over light and dark captures.
const GRIP_RING: theme::Oklch = theme::translucent(theme::INFO, 0.35);
/// How far either side of the line a press grabs the divider.
const GRIP_REACH: f32 = 16.;
/// Within this distance of the line the grip starts to grow.
const GRIP_NEAR: f32 = 120.;

/// The divider's grip, easing toward the pointer's height and growing as
/// the pointer approaches, hovers and presses.
#[derive(Default)]
struct Grip {
    /// The pointer over the stage, in window coordinates.
    pointer: Option<Point<Pixels>>,
    /// The drawn center height within the stage, once drawn.
    y: Option<f32>,
    scale: f32,
    last: Option<Instant>,
}

impl Grip {
    /// Moves the drawn grip toward `target`. Returns whether it still moves.
    fn step(&mut self, [y, scale]: [f32; 2], now: Instant, instant: bool) -> bool {
        let Some(drawn) = self.y.filter(|_| !instant) else {
            // The first frame, or Reduce Motion: no easing.
            (self.y, self.scale, self.last) = (Some(y), scale, None);
            return false;
        };
        // A grip at rest starts moving one display frame from now.
        let dt = self
            .last
            .map_or(1. / 60., |last| now.duration_since(last).as_secs_f32())
            .min(0.05);
        let ease = |rate: f32| 1. - (-rate * dt).exp();
        self.y = Some(drawn + (y - drawn) * ease(18.));
        self.scale += (scale - self.scale) * ease(22.);
        if (y - self.y.unwrap()).abs() < 0.25 && (scale - self.scale).abs() < 0.002 {
            self.y = Some(y);
            self.scale = scale;
            self.last = None;
            return false;
        }
        self.last = Some(now);
        true
    }
}

#[derive(Clone, Copy, PartialEq)]
enum Mode {
    Single,
    SideBySide,
    Divider,
}

/// GPUI uploads the entire decoded BGRA frame even at Fit. Check the
/// PNG header before either the thumbnail or the viewer requests it.
pub(super) fn dimensions(bytes: &[u8]) -> Result<(u32, u32), &'static str> {
    let Some(header) = bytes.get(..24) else {
        return Err("Capture unavailable");
    };
    if !header.starts_with(b"\x89PNG\r\n\x1a\n\0\0\0\rIHDR") {
        return Err("Capture unavailable");
    }
    let w = u32::from_be_bytes(header[16..20].try_into().unwrap());
    let h = u32::from_be_bytes(header[20..24].try_into().unwrap());
    if w == 0 || h == 0 {
        return Err("Capture unavailable");
    }
    // At most 128 MiB per frame and within Metal's 2D texture limit.
    if w.max(h) > 16384 || u64::from(w) * u64::from(h) > 32 * 1024 * 1024 {
        return Err("Capture too large to display");
    }
    Ok((w, h))
}

#[derive(Default)]
struct Transform {
    // None follows the available area on resize. One means one device
    // pixel per source pixel, including on Retina screens.
    zoom: Option<f32>,
    pan: Point<Pixels>,
    drag: Option<Point<Pixels>>,
}

#[derive(Clone, Copy)]
struct Stage {
    half: Point<Pixels>,
    image: Point<Pixels>,
    scale: f32,
}

impl Stage {
    fn origin(self, pan: Point<Pixels>, radius: Point<Pixels>) -> Point<Pixels> {
        self.half + self.clamp_to_image(pan, radius) - radius
    }

    fn fit(self) -> f32 {
        let extent = self.half - point(px(24.), px(24.));
        (extent.x / self.image.x)
            .min(extent.y / self.image.y)
            .max(0.001)
            * self.scale
    }

    fn clamp(self, pan: Point<Pixels>, zoom: f32) -> Point<Pixels> {
        self.clamp_to_image(pan, self.image * (zoom / self.scale))
    }

    fn clamp_to_image(self, pan: Point<Pixels>, radius: Point<Pixels>) -> Point<Pixels> {
        let margin = radius - self.half;
        let bound = |v: Pixels, limit: Pixels| {
            let limit = limit.max(px(0.));
            v.clamp(-limit, limit)
        };
        point(bound(pan.x, margin.x), bound(pan.y, margin.y))
    }
}

impl Transform {
    fn zoom_at(&mut self, stage: Stage, factor: f32, anchor: Point<Pixels>) {
        let old = self.zoom.unwrap_or_else(|| stage.fit());
        let next = (old * factor).clamp(stage.fit().min(0.1), (stage.fit() * 4.).max(16.));
        self.pan = stage.clamp(anchor + (self.pan - anchor) * (next / old), next);
        self.zoom = Some(next);
    }
}

pub(super) struct Captures {
    images: [Option<Arc<Image>>; 2],
    alignment: Result<(), &'static str>,
}

impl Captures {
    pub(super) fn new(
        images: [Option<Arc<Image>>; 2],
        alignment: Result<(), &'static str>,
    ) -> Self {
        let size = |i: usize| dimensions(&images[i].as_ref().ok_or("Missing capture")?.bytes);
        let alignment = (|| {
            let before = size(0)?;
            let after = size(1)?;
            alignment?;
            if before != after {
                return Err("Different image dimensions");
            }
            Ok(())
        })();
        Self { images, alignment }
    }
}

pub(super) struct Viewer {
    title: String,
    images: [Option<Arc<Image>>; 2],
    current: usize,
    focus: FocusHandle,
    origin: FocusHandle,
    transform: Transform,
    stage: Option<Stage>,
    textures: [Option<Arc<RenderImage>>; 2],
    loading: [Option<Task<()>>; 2],
    mode: Mode,
    alignment: Result<(), &'static str>,
    split: f32,
    divider_offset: Option<Pixels>,
    grip: Grip,
    reduce_motion: bool,
}

impl Viewer {
    fn release(&mut self, window: &mut Window, cx: &mut Context<Shell>) {
        self.loading = [None, None];
        for texture in self.textures.iter_mut().filter_map(Option::take) {
            cx.drop_image(texture, Some(window));
        }
    }

    fn display(&mut self, mode: Mode, index: usize, cx: &mut Context<Shell>) {
        if self.images[index].is_none() {
            return;
        }
        self.mode = mode;
        self.current = index;
        self.divider_offset = None;
        self.stage = None;
        self.transform = Transform::default();
        self.load(index, cx);
        if mode != Mode::Single {
            self.load(1 - index, cx);
        }
        cx.notify();
    }

    fn load(&mut self, index: usize, cx: &mut Context<Shell>) {
        let Some(image) = self.images[index].clone() else {
            return;
        };
        if self.textures[index].is_some()
            || self.loading[index].is_some()
            || dimensions(&image.bytes).is_err()
        {
            return;
        }
        let renderer = cx.svg_renderer();
        self.loading[index] = Some(cx.spawn(async move |shell, cx| {
            let decoded = cx
                .background_executor()
                .spawn(async move { image.to_image_data(renderer).ok() })
                .await;
            let _ = shell.update(cx, |shell, cx| {
                if let Some(viewer) = &mut shell.viewer {
                    viewer.textures[index] = decoded;
                    viewer.loading[index] = None;
                    if viewer.textures[index].is_none() {
                        viewer.alignment = Err("Capture unavailable");
                        if viewer.mode == Mode::Divider {
                            viewer.mode = Mode::SideBySide;
                        }
                    }
                    cx.notify();
                }
            });
        }));
    }
}

impl Shell {
    pub fn note_viewer_label(&self) -> Option<&'static str> {
        self.viewer.as_ref().map(|viewer| match viewer.mode {
            Mode::Single => ["Before", "After"][viewer.current],
            Mode::SideBySide => "Side by side",
            Mode::Divider => "Divider",
        })
    }

    pub fn note_viewer_split(&self) -> Option<f32> {
        let viewer = self.viewer.as_ref()?;
        (viewer.mode == Mode::Divider).then_some(viewer.split)
    }

    /// The divider grip as drawn: its center height in the stage and its
    /// scale, which grows from 1 as the pointer approaches and presses.
    pub fn note_viewer_grip(&self) -> Option<(f32, f32)> {
        let viewer = self.viewer.as_ref()?;
        (viewer.mode == Mode::Divider).then_some((viewer.grip.y?, viewer.grip.scale))
    }

    pub fn note_viewer_zoom(&self) -> Option<f32> {
        let viewer = self.viewer.as_ref()?;
        if viewer.mode != Mode::Single && viewer.textures.iter().any(Option::is_none) {
            return None;
        }
        Some(viewer.transform.zoom.unwrap_or(viewer.stage?.fit()))
    }

    pub(super) fn open_viewer(
        &mut self,
        title: String,
        captures: Captures,
        after: bool,
        origin: FocusHandle,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let current = usize::from(after);
        let Captures { images, alignment } = captures;
        if images[current].is_none() || self.viewer.is_some() {
            return;
        }
        self.dismiss_address_suggestions(cx);
        self.page_should_have_focus = false;
        self.focus_page_on_mount = false;
        focus_chrome(window);
        let focus = cx.focus_handle();
        focus.focus(window, cx);
        let mode = if alignment.is_err() && images.iter().all(Option::is_some) {
            Mode::SideBySide
        } else {
            Mode::Single
        };
        let mut viewer = Viewer {
            title,
            images,
            current,
            focus,
            origin,
            transform: Transform::default(),
            stage: None,
            textures: [None, None],
            loading: [None, None],
            mode,
            alignment,
            split: 0.5,
            divider_offset: None,
            grip: Grip::default(),
            reduce_motion: super::settings::reduce_motion(),
        };
        viewer.display(mode, current, cx);
        self.viewer = Some(viewer);
    }

    pub(super) fn close_viewer(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(mut viewer) = self.viewer.take() {
            viewer.release(window, cx);
            viewer.origin.focus(window, cx);
            cx.notify();
        }
    }

    fn viewer_command(&mut self, key: &str, window: &mut Window, cx: &mut Context<Self>) {
        let Some(viewer) = &mut self.viewer else {
            return;
        };
        match key {
            "escape" => self.close_viewer(window, cx),
            "s" => viewer.display(Mode::SideBySide, viewer.current, cx),
            "d" if viewer.alignment.is_ok() => viewer.display(Mode::Divider, viewer.current, cx),
            "b" | "a" => viewer.display(Mode::Single, usize::from(key == "a"), cx),
            "home" | "end" | "left" | "right" if viewer.mode == Mode::Divider => {
                viewer.split = match key {
                    "home" => 0.,
                    "end" => 1.,
                    "left" => (viewer.split - 0.05).max(0.),
                    _ => (viewer.split + 0.05).min(1.),
                };
            }
            "left" | "right" => {
                let index = usize::from(key == "right");
                if index != viewer.current || viewer.mode != Mode::Single {
                    viewer.display(Mode::Single, index, cx);
                }
            }
            "0" | "1" => {
                viewer.transform = Transform {
                    zoom: (key == "1").then_some(1.),
                    ..Default::default()
                }
            }
            "+" | "=" | "-" => {
                if let Some(stage) = viewer.stage {
                    viewer.transform.zoom_at(
                        stage,
                        if key == "-" { 0.8 } else { 1.25 },
                        Point::default(),
                    );
                }
            }
            _ => return,
        }
        cx.notify();
    }

    pub(super) fn render_viewer(
        &mut self,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> Option<impl IntoElement + use<>> {
        let label = self.note_viewer_label()?;
        let viewer = self.viewer.as_mut()?;
        let viewport = window.viewport_size();
        let side = viewer.mode == Mode::SideBySide;
        let divider = viewer.mode == Mode::Divider;
        let half = point(
            viewport.width / 2.,
            (viewport.height - px(BAR + OPTIONS)).max(px(2.)) / 2.,
        );
        let center = half + point(px(0.), px(BAR));
        let mut stage = div()
            .id("capture-stage")
            .relative()
            .flex_1()
            .min_h_0()
            .overflow_hidden()
            .flex()
            .items_center()
            .justify_center();
        let mut percent = String::new();
        let pane = point(if side { half.x / 2. } else { half.x }, half.y);
        let visible = |i: usize| viewer.mode != Mode::Single || i == viewer.current;
        let mut extent = Point::<Pixels>::default();
        for (i, texture) in viewer.textures.iter().enumerate() {
            if visible(i)
                && let Some(texture) = texture
            {
                let size = texture.size(0);
                extent.x = extent.x.max(px(size.width.0 as f32 / 2.));
                extent.y = extent.y.max(px(size.height.0 as f32 / 2.));
            }
        }
        let geometry = Stage {
            half: pane,
            image: extent,
            scale: window.scale_factor(),
        };
        let split = (viewport.width * viewer.split).round();
        let pressed = viewer.divider_offset.is_some();
        let grip = divider.then(|| {
            let pointer = viewer.grip.pointer;
            let distance = pointer.map_or(f32::INFINITY, |p| f32::from((p.x - split).abs()));
            let near = ((GRIP_NEAR - distance) / (GRIP_NEAR - GRIP_REACH)).clamp(0., 1.);
            let scale = if pressed {
                GRIP_PRESSED
            } else if distance <= GRIP_REACH {
                GRIP_HOVER
            } else {
                1. + 0.06 * near * near
            };
            // Follow the pointer's height; stay put once it leaves the stage.
            let height = f32::from(viewport.height) - BAR - OPTIONS;
            let reach = GRIP[1] * GRIP_PRESSED / 2. + 8.;
            let y = pointer
                .map(|p| f32::from(p.y) - BAR)
                .or(viewer.grip.y)
                .unwrap_or(height / 2.);
            let y = if height > 2. * reach {
                y.clamp(reach, height - reach)
            } else {
                height / 2.
            };
            if viewer
                .grip
                .step([y, scale], Instant::now(), viewer.reduce_motion)
            {
                window.request_animation_frame();
            }
            (viewer.grip.y.unwrap_or(y), viewer.grip.scale)
        });
        let anchor = move |position: Point<Pixels>| {
            let mut relative = position - center;
            if side {
                relative.x += if relative.x < px(0.) { pane.x } else { -pane.x };
            }
            relative
        };
        if extent.x > px(0.) {
            viewer.stage = Some(geometry);
            let transform = &mut viewer.transform;
            let zoom = transform.zoom.unwrap_or_else(|| geometry.fit());
            transform.pan = geometry.clamp(transform.pan, zoom);
            percent = format!("{:.0}%", zoom * 100.);
            stage = stage
                .on_scroll(cx.listener(move |shell, event: &gpui::ScrollEvent, _, cx| {
                    let delta = f32::from(event.delta.pixel_delta(px(32.)).y);
                    if let Some(viewer) = &mut shell.viewer {
                        viewer.transform.zoom_at(
                            geometry,
                            (delta * 0.007).exp(),
                            anchor(event.position),
                        );
                        cx.stop_propagation();
                        cx.notify();
                    }
                }))
                .on_pinch(cx.listener(move |shell, event: &gpui::PinchEvent, _, cx| {
                    if let Some(viewer) = &mut shell.viewer {
                        viewer.transform.zoom_at(
                            geometry,
                            1. + event.delta,
                            anchor(event.position),
                        );
                        cx.stop_propagation();
                        cx.notify();
                    }
                }))
                .on_mouse_down(
                    MouseButton::Left,
                    cx.listener(move |shell, event: &gpui::MouseDownEvent, _, cx| {
                        let Some(viewer) = &mut shell.viewer else {
                            return;
                        };
                        let t = &mut viewer.transform;
                        if divider && (event.position.x - split).abs() <= px(GRIP_REACH) {
                            viewer.divider_offset =
                                Some(event.position.x - viewport.width * viewer.split);
                            t.drag = None;
                        } else if event.click_count == 2 {
                            if t.zoom.is_some() {
                                *t = Transform::default();
                            } else {
                                t.zoom_at(
                                    geometry,
                                    (1. / geometry.fit()).max(2.),
                                    anchor(event.position),
                                );
                            }
                        } else {
                            t.drag = Some(event.position - t.pan);
                        }
                        cx.notify();
                    }),
                )
                .on_mouse_move(
                    cx.listener(move |shell, event: &gpui::MouseMoveEvent, _, cx| {
                        let Some(viewer) = &mut shell.viewer else {
                            return;
                        };
                        if divider {
                            viewer.grip.pointer = Some(event.position);
                            cx.notify();
                        }
                        let t = &mut viewer.transform;
                        if event.pressed_button == Some(MouseButton::Left) {
                            if let Some(offset) = viewer.divider_offset {
                                viewer.split =
                                    ((event.position.x - offset) / viewport.width).clamp(0., 1.);
                                cx.notify();
                            } else if let Some(start) = t.drag {
                                t.pan = geometry.clamp(event.position - start, zoom);
                                cx.notify();
                            }
                        } else {
                            t.drag = None;
                            viewer.divider_offset = None;
                        }
                    }),
                )
                .on_mouse_up(
                    MouseButton::Left,
                    cx.listener(|shell, _, _, _| {
                        if let Some(viewer) = &mut shell.viewer {
                            viewer.transform.drag = None;
                            viewer.divider_offset = None;
                        }
                    }),
                )
                .on_mouse_up_out(
                    MouseButton::Left,
                    cx.listener(|shell, _, _, _| {
                        if let Some(viewer) = &mut shell.viewer {
                            viewer.transform.drag = None;
                            viewer.divider_offset = None;
                        }
                    }),
                );
        }
        // Clip each image in its own pane. The divider changes neither
        // the size nor the origin of the images underneath it.
        for i in 0..2 {
            if !visible(i) {
                continue;
            }
            let boundary = if side { half.x } else { split };
            let (left, width) = match (viewer.mode, i) {
                (Mode::Single, _) => (px(0.), viewport.width),
                (_, 0) => (px(0.), boundary),
                _ => (boundary, viewport.width - boundary),
            };
            let mut layer = div()
                .absolute()
                .left(left)
                .top_0()
                .w(width)
                .h_full()
                .overflow_hidden()
                .flex()
                .items_center()
                .justify_center();
            if let Some(texture) = &viewer.textures[i] {
                let size = texture.size(0);
                let scale =
                    viewer.transform.zoom.unwrap_or_else(|| geometry.fit()) / geometry.scale;
                let radius =
                    point(px(size.width.0 as f32), px(size.height.0 as f32)) * (scale / 2.);
                let mut pos = geometry.origin(viewer.transform.pan, radius);
                if divider {
                    pos.x -= left;
                }
                layer = layer.child(
                    img(texture.clone())
                        .absolute()
                        .left(pos.x)
                        .top(pos.y)
                        .w(radius.x * 2.)
                        .h(radius.y * 2.),
                );
            } else {
                layer = layer.child(if viewer.loading[i].is_some() {
                    "Loading…"
                } else {
                    "Capture unavailable"
                });
            }
            stage = stage.child(layer);
        }
        if side || divider {
            for (i, text) in ["Before", "After"].into_iter().enumerate() {
                if divider
                    && (if i == 0 {
                        split
                    } else {
                        viewport.width - split
                    }) < px(84.)
                {
                    continue;
                }
                stage = stage.child(
                    div()
                        .absolute()
                        .top_2()
                        .when(i == 0, |d| d.left_3())
                        .when(i == 1, |d| d.right_3())
                        .rounded_md()
                        .bg(theme::SURFACE)
                        .px_2()
                        .py_1()
                        .text_sm()
                        .child(text),
                );
            }
            // Center the line on the split, with a dark edge either side so
            // it reads over light and dark captures alike.
            let width = if divider { 4. } else { 1. };
            stage = stage.child(
                div()
                    .absolute()
                    .top_0()
                    .h_full()
                    .w(px(width))
                    .left((if side { half.x } else { split }) - px(width / 2.))
                    .when(divider, |line| {
                        line.border_x_1().border_color(EDGE).bg(theme::FG)
                    })
                    .when(side, |line| line.bg(theme::LINE_STRONG)),
            );
        }
        if let Some((y, scale)) = grip {
            let [w, h] = GRIP.map(|side| side * scale);
            // The grip stays whole at either edge of the stage.
            let x = f32::from(split).clamp(w / 2. + 6., f32::from(viewport.width) - w / 2. - 6.);
            let halo = if pressed { 5. } else { 0. };
            stage = stage
                .child(
                    div()
                        .absolute()
                        .left(split - px(GRIP_REACH))
                        .top_0()
                        .h_full()
                        .w(px(2. * GRIP_REACH))
                        .cursor_col_resize(),
                )
                .when(pressed, |stage| {
                    stage.child(
                        div()
                            .absolute()
                            .left(px(x - w / 2. - halo))
                            .top(px(y - h / 2. - halo))
                            .w(px(w + 2. * halo))
                            .h(px(h + 2. * halo))
                            .rounded_full()
                            .bg(GRIP_RING),
                    )
                })
                .child(
                    div()
                        .absolute()
                        .left(px(x - w / 2.))
                        .top(px(y - h / 2.))
                        .w(px(w))
                        .h(px(h))
                        .rounded_full()
                        .border_1()
                        .border_color(if pressed { theme::INFO } else { EDGE })
                        .bg(theme::FG)
                        .shadow_md()
                        .cursor_col_resize(),
                );
        }
        let button = |id: &'static str, text: &'static str, key: &'static str| {
            Button::new(id).small().ghost().label(text).on_click(
                cx.listener(move |shell, _, window, cx| shell.viewer_command(key, window, cx)),
            )
        };
        let paired = viewer.images.iter().all(Option::is_some);
        let options = div()
            .h(px(OPTIONS))
            .flex_shrink_0()
            .flex()
            .gap_2()
            .items_center()
            .justify_center()
            .bg(theme::SURFACE)
            .border_t_1()
            .border_color(theme::LINE)
            .when(viewer.images[0].is_some(), |row| {
                row.child(
                    button("capture-before", "Before", "b")
                        .selected(viewer.mode == Mode::Single && viewer.current == 0),
                )
            })
            .when(viewer.images[1].is_some(), |row| {
                row.child(
                    button("capture-after", "After", "a")
                        .selected(viewer.mode == Mode::Single && viewer.current == 1),
                )
            })
            .child(button("compare-side", "Side by side", "s").selected(side))
            .child(
                button("compare-divider", "Divider", "d")
                    .selected(divider)
                    .disabled(viewer.alignment.is_err()),
            )
            .when_some(viewer.alignment.err(), |row, reason| {
                row.child(
                    div()
                        .min_w_0()
                        .truncate()
                        .text_sm()
                        .text_color(theme::FG_2)
                        .child(format!("Divider unavailable · {reason}")),
                )
            })
            .when(divider, |row| {
                row.child(
                    div()
                        .text_sm()
                        .text_color(theme::FG_2)
                        .child("Drag or use ← → · Home / End"),
                )
            });
        Some(
            div()
                .id("note-viewer")
                .absolute()
                .inset_0()
                .occlude()
                .track_focus(&viewer.focus)
                .flex()
                .flex_col()
                .bg(theme::BG)
                .text_color(theme::FG)
                .on_key_down(cx.listener(|shell, key: &gpui::KeyDownEvent, window, cx| {
                    shell.viewer_command(key.keystroke.key.as_str(), window, cx);
                    cx.stop_propagation();
                }))
                .child(
                    div()
                        .h(px(BAR))
                        .flex_shrink_0()
                        .pl(px(super::sidebar::TRAFFIC_LIGHTS_END + 8.))
                        .pr_3()
                        .flex()
                        .gap_2()
                        .items_center()
                        .border_b_1()
                        .border_color(theme::LINE)
                        .bg(theme::SURFACE)
                        .when(paired && viewer.mode == Mode::Single, |bar| {
                            bar.child(
                                button("previous", "‹", "left")
                                    .accessibility_label("Previous capture")
                                    .disabled(viewer.current == 0),
                            )
                        })
                        .child(div().font_semibold().child(label))
                        .when(paired && viewer.mode == Mode::Single, |bar| {
                            bar.child(
                                button("next", "›", "right")
                                    .accessibility_label("Next capture")
                                    .disabled(viewer.current == 1),
                            )
                        })
                        .child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .truncate()
                                .text_color(theme::FG_2)
                                .child(viewer.title.clone()),
                        )
                        .child(button("fit", "Fit", "0"))
                        .child(button("actual", "Actual size", "1"))
                        .child(button("zoom-out", "−", "-").accessibility_label("Zoom out"))
                        .child(div().w(px(52.)).text_center().child(percent))
                        .child(button("zoom-in", "+", "+").accessibility_label("Zoom in"))
                        .child(button("close-capture", "Close", "escape").outline()),
                )
                .child(stage)
                .child(options)
                .focus_trap("capture-viewer-focus", &viewer.focus),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn grip_eases_toward_the_pointer_and_settles() {
        let start = Instant::now();
        let frame = |n: u32| start + std::time::Duration::from_millis(16 * u64::from(n));
        let mut grip = Grip::default();
        assert!(!grip.step([100., 1.], frame(0), false), "first frame snaps");
        assert_eq!((grip.y, grip.scale), (Some(100.), 1.));

        assert!(grip.step([300., 1.35], frame(1), false));
        let y = grip.y.unwrap();
        assert!(100. < y && y < 300., "one frame moves part way: {y}");
        assert!(1. < grip.scale && grip.scale < 1.35);

        let settled = (2..120).find(|&n| !grip.step([300., 1.35], frame(n), false));
        assert!(
            settled.is_some_and(|n| n < 40),
            "settles within about half a second"
        );
        assert_eq!((grip.y, grip.scale), (Some(300.), 1.35));

        assert!(
            !grip.step([50., 1.], frame(200), true),
            "Reduce Motion jumps"
        );
        assert_eq!((grip.y, grip.scale), (Some(50.), 1.));
    }

    #[gpui::test]
    fn legacy_pair_stays_side_by_side_even_with_identical_pixels(cx: &mut gpui::TestAppContext) {
        cx.update(gpui_component::init);
        let (shell, cx) = cx.add_window_view(|window, cx| {
            let (actions, _) = tokio::sync::mpsc::channel(1);
            let (_, updates) = tokio::sync::mpsc::channel(1);
            Shell::new(window, cx, actions, updates, None)
        });
        let mut png = Vec::new();
        png::Encoder::new(&mut png, 2, 1)
            .write_header()
            .unwrap()
            .write_image_data(&[0, 255])
            .unwrap();
        let image = Arc::new(Image::from_bytes(gpui::ImageFormat::Png, png));
        cx.update(|window, cx| {
            shell.update(cx, |shell, cx| {
                shell.open_viewer(
                    "Pair".into(),
                    Captures::new([Some(image.clone()), Some(image)], Err("Missing geometry")),
                    false,
                    shell.focus.clone(),
                    window,
                    cx,
                );
            })
        });
        cx.run_until_parked();
        cx.read(|cx| assert_eq!(shell.read(cx).note_viewer_label(), Some("Side by side")));
        cx.simulate_keystrokes("d");
        cx.run_until_parked();
        cx.read(|cx| assert_eq!(shell.read(cx).note_viewer_label(), Some("Side by side")));
    }

    #[gpui::test]
    fn viewer_divider_reuses_textures_at_both_extremes(cx: &mut gpui::TestAppContext) {
        cx.update(gpui_component::init);
        let (shell, cx) = cx.add_window_view(|window, cx| {
            let (actions, _) = tokio::sync::mpsc::channel(1);
            let (_, updates) = tokio::sync::mpsc::channel(1);
            Shell::new(window, cx, actions, updates, None)
        });
        let images = [0, 255].map(|pixel| {
            let mut png = Vec::new();
            png::Encoder::new(&mut png, 2, 1)
                .write_header()
                .unwrap()
                .write_image_data(&[pixel, pixel])
                .unwrap();
            Some(Arc::new(Image::from_bytes(gpui::ImageFormat::Png, png)))
        });
        cx.update(|window, cx| {
            shell.update(cx, |shell, cx| {
                shell.open_viewer(
                    "Pair".into(),
                    Captures::new(images, Ok(())),
                    false,
                    shell.focus.clone(),
                    window,
                    cx,
                );
            })
        });
        cx.run_until_parked();
        cx.simulate_keystrokes("d");
        cx.run_until_parked();
        let (textures, center) = cx.read(|cx| {
            let viewer = shell.read(cx).viewer.as_ref().unwrap();
            let textures = viewer
                .textures
                .each_ref()
                .map(|t| Arc::downgrade(t.as_ref().unwrap()));
            (
                textures,
                viewer.stage.unwrap().half + point(px(0.), px(BAR)),
            )
        });
        cx.simulate_mouse_down(center, MouseButton::Left, Default::default());
        let end = point(center.x / 2., center.y);
        cx.simulate_mouse_move(end, MouseButton::Left, Default::default());
        cx.simulate_mouse_up(end, MouseButton::Left, Default::default());
        cx.read(|cx| assert_eq!(shell.read(cx).note_viewer_split(), Some(0.25)));
        let grab = end - point(px(12.), px(0.));
        let moved = grab + point(px(1.), px(0.));
        cx.simulate_mouse_down(grab, MouseButton::Left, Default::default());
        cx.simulate_mouse_move(moved, MouseButton::Left, Default::default());
        cx.simulate_mouse_up(moved, MouseButton::Left, Default::default());
        let expected = (end.x + px(1.)) / (center.x * 2.);
        cx.read(|cx| assert_eq!(shell.read(cx).note_viewer_split(), Some(expected)));
        cx.simulate_resize(gpui::size(px(740.), px(520.)));
        cx.run_until_parked();
        cx.read(|cx| {
            assert_eq!(shell.read(cx).note_viewer_split(), Some(expected));
            assert_eq!(
                shell
                    .read(cx)
                    .viewer
                    .as_ref()
                    .unwrap()
                    .stage
                    .unwrap()
                    .half
                    .x,
                px(370.)
            );
        });
        for (key, split) in [("home", 0.), ("right", 0.05), ("end", 1.), ("left", 0.95)] {
            cx.simulate_keystrokes(key);
            cx.read(|cx| assert_eq!(shell.read(cx).note_viewer_split(), Some(split)));
        }
        cx.simulate_keystrokes("s d");
        cx.run_until_parked();
        cx.read(|cx| {
            let viewer = shell.read(cx).viewer.as_ref().unwrap();
            assert_eq!(viewer.transform.pan, Point::default());
            for (original, current) in textures.iter().zip(&viewer.textures) {
                assert!(Arc::ptr_eq(
                    &original.upgrade().unwrap(),
                    current.as_ref().unwrap()
                ));
            }
        });
        cx.simulate_keystrokes("escape");
        cx.run_until_parked();
        assert!(textures.iter().all(|t| t.upgrade().is_none()));
    }

    #[gpui::test]
    fn viewer_opens_single_engine_png_and_releases_the_texture(cx: &mut gpui::TestAppContext) {
        cx.update(gpui_component::init);
        let (shell, cx) = cx.add_window_view(|window, cx| {
            let (actions, _) = tokio::sync::mpsc::channel(1);
            let (_, updates) = tokio::sync::mpsc::channel(1);
            Shell::new(window, cx, actions, updates, None)
        });
        cx.run_until_parked();
        let mut png = Vec::new();
        png::Encoder::new(&mut png, 2, 1)
            .write_header()
            .unwrap()
            .write_image_data(&[0, 255])
            .unwrap();
        let mut fixtures = vec![png];
        if let Some(dir) = std::env::var_os("CLAST_VIEWER_FIXTURES") {
            for name in ["chromium.png", "firefox.png"] {
                fixtures.push(std::fs::read(std::path::Path::new(&dir).join(name)).unwrap());
            }
        }
        for bytes in fixtures {
            cx.update(|window, cx| {
                shell.update(cx, |shell, cx| {
                    let image = Arc::new(Image::from_bytes(gpui::ImageFormat::Png, bytes));
                    shell.open_viewer(
                        "Long note ".repeat(100),
                        Captures::new([Some(image), None], Err("Missing geometry")),
                        false,
                        shell.focus.clone(),
                        window,
                        cx,
                    );
                })
            });
            cx.run_until_parked();
            cx.simulate_keystrokes("right 1");
            cx.run_until_parked();
            let weak = cx.read(|cx| {
                let shell = shell.read(cx);
                assert_eq!(shell.note_viewer_label(), Some("Before"));
                assert_eq!(shell.note_viewer_zoom(), Some(1.));
                Arc::downgrade(shell.viewer.as_ref().unwrap().textures[0].as_ref().unwrap())
            });
            cx.simulate_keystrokes("0");
            let (position, fit) = cx.read(|cx| {
                let stage = shell.read(cx).viewer.as_ref().unwrap().stage.unwrap();
                (stage.half + point(px(0.), px(BAR)), stage.fit())
            });
            cx.simulate_event(gpui::MouseDownEvent {
                button: MouseButton::Left,
                position,
                click_count: 2,
                ..Default::default()
            });
            cx.simulate_mouse_up(position, MouseButton::Left, Default::default());
            cx.read(|cx| assert!(shell.read(cx).note_viewer_zoom().unwrap() > fit));
            cx.simulate_mouse_down(position, MouseButton::Left, Default::default());
            let end = position + point(px(20.), px(10.));
            cx.simulate_mouse_move(end, MouseButton::Left, Default::default());
            cx.simulate_mouse_up(end, MouseButton::Left, Default::default());
            cx.read(|cx| {
                assert_ne!(
                    shell.read(cx).viewer.as_ref().unwrap().transform.pan,
                    Point::default()
                )
            });
            cx.simulate_event(gpui::PinchEvent {
                position,
                delta: -0.5,
                ..Default::default()
            });
            cx.read(|cx| assert_eq!(shell.read(cx).note_viewer_zoom(), Some(fit)));
            cx.simulate_keystrokes("escape");
            cx.run_until_parked();
            cx.read(|cx| assert!(shell.read(cx).viewer.is_none()));
            assert!(weak.upgrade().is_none());
        }
        cx.update(|window, cx| {
            shell.update(cx, |shell, cx| {
                shell.open_viewer(
                    String::new(),
                    Captures::new([None, None], Err("Missing geometry")),
                    false,
                    shell.focus.clone(),
                    window,
                    cx,
                );
                assert!(shell.viewer.is_none());
            })
        });
    }

    #[test]
    fn viewer_rejects_missing_or_oversized_png_before_decoding() {
        assert!(dimensions(&[]).is_err());
        let mut bytes = b"\x89PNG\r\n\x1a\n\0\0\0\rIHDR".to_vec();
        bytes.extend(16384u32.to_be_bytes());
        bytes.extend(16384u32.to_be_bytes());
        assert_eq!(dimensions(&bytes), Err("Capture too large to display"));
    }

    #[test]
    fn panning_a_viewport_keeps_the_smaller_pin_in_its_pane() {
        let stage = Stage {
            half: point(px(250.), px(200.)),
            image: point(px(700.), px(500.)),
            scale: 1.,
        };
        let pin = point(px(60.), px(20.));
        for direction in [-1., 1.] {
            let pan = stage.clamp(point(px(900.), px(900.)) * direction, 1.);
            assert_eq!(stage.origin(pan, pin), stage.half - pin);
            assert_eq!(
                stage.origin(pan, stage.image),
                stage.half + pan - stage.image
            );
        }
    }

    #[test]
    fn viewer_fits_retina_images_and_reaches_all_four_corners() {
        let stage = Stage {
            half: point(px(400.), px(300.)),
            image: point(px(752.), px(400.)),
            scale: 2.,
        };
        assert_eq!(stage.fit(), 1.);
        for x in [-1., 1.] {
            for y in [-1., 1.] {
                assert_eq!(
                    stage.clamp(point(px(5000. * x), px(5000. * y)), 4.),
                    point(px(1104. * x), px(500. * y))
                );
            }
        }
        let mut t = Transform::default();
        t.zoom_at(stage, 4., point(px(10.), px(15.)));
        assert_eq!(t.pan, point(px(-30.), px(-45.)));
    }
}
