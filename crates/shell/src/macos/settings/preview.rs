use std::sync::Arc;
use std::time::{Duration, Instant};

use clast_browser_cursor::{Backdrop, Renderer, Scene, Settings};
use gpui::{Bounds, MouseButton, Pixels, RenderImage, canvas};
use objc2::{class, msg_send, rc::Retained, runtime::AnyObject};

use super::*;
use crate::cursor_preview::sample;

#[derive(Clone, Copy, PartialEq)]
struct Frame {
    settings: Settings,
    size: [u32; 2],
    scale: f32,
    target: [f32; 2],
    elapsed: Option<f64>,
}

// Each band is rendered into the very pixels the glass samples. No page,
// screenshot permission or connection to a browser workspace is involved.
fn surface(x: u32, y: u32, width: u32, scale: f32) -> [u8; 4] {
    let band = x * 5 / width;
    let x = (x as f32 / scale) as u32;
    let y = (y as f32 / scale) as u32;
    match band {
        0 => [242, 243, 246, 255],
        1 => [29, 33, 44, 255],
        2 => [85, 49, 237, 255],
        3 => {
            // A repeating "Aa" type specimen.
            const TYPE: [u16; 7] = [
                0b01110000000,
                0b10001000000,
                0b10001001110,
                0b11111000001,
                0b10001001111,
                0b10001010001,
                0b10001001111,
            ];
            let ink = TYPE
                .get((y / 2 % 10) as usize)
                .is_some_and(|row| row & (1 << (13 - x / 2 % 14)) != 0);
            if ink {
                [44, 45, 54, 255]
            } else {
                [247, 241, 220, 255]
            }
        }
        _ => [
            [23, 45, 77, 255],
            [39, 183, 162, 255],
            [247, 137, 95, 255],
            [252, 216, 115, 255],
        ][((x / 10 + y / 12 + (x + y) / 18) % 4) as usize],
    }
}

struct Painter {
    renderer: Renderer,
    background: Vec<u8>,
    dimensions: Option<([u32; 2], f32)>,
    start: Instant,
}

impl Painter {
    fn new() -> Result<Self, String> {
        Ok(Self {
            renderer: Renderer::new()?,
            background: vec![],
            dimensions: None,
            start: Instant::now(),
        })
    }

    fn draw(&mut self, frame: Frame) -> RenderImage {
        let Frame {
            settings,
            size: [w, h],
            scale,
            target,
            elapsed,
        } = frame;
        let clip = [0., 0., w as f32, h as f32];
        if self.dimensions != Some((frame.size, scale)) {
            self.dimensions = Some((frame.size, scale));
            self.background = (0..h)
                .flat_map(|y| (0..w).flat_map(move |x| surface(x, y, w, scale)))
                .collect();
            self.renderer.set_backdrop(Some(Backdrop {
                rect: clip,
                width: w,
                height: h,
                rgba: self.background.clone(),
            }));
        }
        let mut pose = sample(&settings, target, elapsed, false);
        pose.at = pose.at.map(|v| v * scale);
        pose.outline = pose
            .outline
            .map(|(rect, opacity)| (rect.map(|v| v * scale), opacity));
        let scene = Scene {
            time: self.start.elapsed().as_secs_f64(),
            pose,
            scale,
            clip,
        };
        let mut pixels = if elapsed.is_none() {
            self.renderer.still_image(w, h, &scene, &settings)
        } else {
            self.renderer.image(w, h, &scene, &settings)
        };
        for (pixel, bg) in pixels
            .as_chunks_mut::<4>()
            .0
            .iter_mut()
            .zip(self.background.as_chunks::<4>().0)
        {
            let remaining = 255 - u16::from(pixel[3]);
            for c in 0..3 {
                pixel[c] = pixel[c].saturating_add((u16::from(bg[c]) * remaining / 255) as u8);
            }
            pixel.swap(0, 2);
            pixel[3] = 255;
        }
        RenderImage::new([image::Frame::new(
            image::RgbaImage::from_raw(w, h, pixels).unwrap(),
        )])
    }
}

pub(in crate::macos) fn reduced() -> bool {
    // SAFETY: Read the same AppKit preference as the live overlay on the UI thread.
    unsafe {
        let workspace: Retained<AnyObject> = msg_send![class!(NSWorkspace), sharedWorkspace];
        msg_send![&*workspace, accessibilityDisplayShouldReduceMotion]
    }
}

#[derive(Default)]
pub(super) struct Preview {
    painter: Option<Painter>,
    image: Option<Arc<RenderImage>>,
    last: Option<Frame>,
    busy: bool,
    error: Option<String>,
    bounds: Option<Bounds<Pixels>>,
    target: Option<[f32; 2]>,
    started: Option<Instant>,
    paused: Option<f64>,
    dragging: bool,
    reduce_motion: bool,
}

impl Preview {
    pub(super) fn drawn(&self) -> Option<(Settings, [f32; 2], Option<f64>)> {
        self.last
            .map(|frame| (frame.settings, frame.target, frame.elapsed))
    }

    pub(super) fn new(window: &Window, cx: &mut Context<Self>) -> Self {
        cx.on_release_in(window, |preview, window, cx| {
            if let Some(texture) = preview.image.take() {
                cx.drop_image(texture, Some(window));
            }
        })
        .detach();
        Self {
            reduce_motion: reduced(),
            ..Self::default()
        }
    }

    pub(super) fn refresh_motion(&mut self) -> bool {
        let current = reduced();
        let changed = self.reduce_motion != current;
        self.reduce_motion = current;
        changed
    }

    pub(super) fn stop(&mut self) {
        self.started = None;
        self.paused = None;
    }

    fn place(&mut self, point: gpui::Point<Pixels>) {
        if let Some(bounds) = self.bounds {
            let delta = point - bounds.origin;
            self.target = Some([
                (delta.x / bounds.size.width).clamp(0., 1.),
                (delta.y / bounds.size.height).clamp(0., 1.),
            ]);
            self.stop();
        }
    }

    fn request(&mut self, frame: Frame, window: &Window, cx: &mut Context<Self>) {
        if self.busy || self.error.is_some() || self.last == Some(frame) {
            return;
        }
        self.busy = true;
        let painter = self.painter.take();
        let job = cx.background_spawn(async move {
            let mut painter = painter.map_or_else(Painter::new, Ok)?;
            let image = painter.draw(frame);
            Ok::<_, String>((painter, image))
        });
        cx.spawn_in(window, async move |preview, cx| {
            let result = job.await;
            let _ = preview.update_in(cx, |preview, window, cx| {
                preview.busy = false;
                match result {
                    Ok((painter, image)) => {
                        preview.painter = Some(painter);
                        preview.last = Some(frame);
                        if let Some(old) = preview.image.replace(Arc::new(image)) {
                            cx.drop_image(old, Some(window));
                        }
                    }
                    Err(error) => preview.error = Some(error),
                }
                cx.notify();
            });
        })
        .detach();
    }
}

pub(super) fn panel(
    ui: &SettingsUi,
    mut settings: Settings,
    cx: &mut Context<Shell>,
) -> AnyElement {
    for (knob, slider) in &ui.sliders {
        settings.set(knob, slider.read(cx).value().start());
    }
    let text = ui.tint.read(cx).value();
    if text.trim().is_empty() {
        settings.colour.tint = Settings::default().colour.tint;
    } else if let Ok(tint) = text.trim().parse() {
        settings.colour.tint = tint;
    }
    let preview = ui.preview.clone();
    let state = preview.read(cx);
    if let Some(error) = &state.error {
        return problem(format!("Preview unavailable: {error}"));
    }
    let still = state.reduce_motion;
    let playing = state.started.is_some() && !still;
    let image = state.image.clone();
    let loading = image.is_none();
    let paused = state.paused.is_some();
    let handle = preview.clone();
    let area = canvas(
        move |bounds, window, cx| {
            let visible = window.is_visible() && window.content_mask().bounds.intersects(&bounds);
            let scale = window.scale_factor();
            let handle = handle.clone();
            window.defer(cx, move |window, cx| {
                handle.update(cx, |preview, cx| {
                    preview.bounds = Some(bounds);
                    if !visible || still {
                        if preview.started.is_some() || preview.paused.is_some() {
                            cx.notify();
                        }
                        preview.stop();
                        if !visible {
                            return;
                        }
                    }
                    let [w, h] = [f32::from(bounds.size.width), f32::from(bounds.size.height)];
                    if w <= 0. || h <= 0. {
                        return;
                    }
                    let [x, y] = preview.target.unwrap_or([0.46, 0.38]);
                    let elapsed = preview
                        .started
                        .map(|start| start.elapsed().as_secs_f64())
                        .or(preview.paused);
                    if elapsed.is_some_and(|time| time >= 4.) {
                        preview.stop();
                    }
                    preview.request(
                        Frame {
                            settings,
                            size: [
                                (w * scale).round().max(1.) as u32,
                                (h * scale).round().max(1.) as u32,
                            ],
                            target: [x * w, y * h],
                            scale,
                            elapsed: elapsed.filter(|time| *time < 4.),
                        },
                        window,
                        cx,
                    );
                });
            });
        },
        move |bounds, _, window, _| {
            if let Some(image) = image {
                let _ = window.paint_image(
                    bounds,
                    bounds,
                    gpui::Corners::all(theme::RADIUS_SM),
                    image,
                    0,
                    false,
                );
            }
        },
    )
    .size_full();
    let move_to = preview.clone();
    let drag = preview.clone();
    let release = preview.clone();
    let outside = preview.clone();
    let replay = preview.clone();
    div()
        .flex()
        .flex_col()
        .gap_2()
        .child(
            div()
                .h(px(128.))
                .w_full()
                .relative()
                .when(loading, |panel| {
                    panel.child(
                        div()
                            .absolute()
                            .top_2()
                            .left_2()
                            .text_color(theme::FG_2)
                            .child("Preparing preview…"),
                    )
                })
                .child(area)
                .on_mouse_down(MouseButton::Left, move |event, _, cx| {
                    move_to.update(cx, |p, cx| {
                        p.dragging = true;
                        p.place(event.position);
                        cx.notify();
                    });
                })
                .on_mouse_up(MouseButton::Left, move |_, _, cx| {
                    release.update(cx, |p, _| p.dragging = false);
                })
                .on_mouse_up_out(MouseButton::Left, move |_, _, cx| {
                    outside.update(cx, |p, _| p.dragging = false);
                })
                .on_mouse_move(move |event, _, cx| {
                    if event.pressed_button == Some(MouseButton::Left) && drag.read(cx).dragging {
                        drag.update(cx, |p, cx| {
                            p.place(event.position);
                            cx.notify();
                        });
                    }
                }),
        )
        .child(
            div()
                .flex()
                .items_center()
                .gap_2()
                .child(
                    Button::new("cursor-replay")
                        .small()
                        .label("Replay")
                        .disabled(still)
                        .on_click(move |_, _, cx| {
                            replay.update(cx, |p, cx| {
                                p.paused = None;
                                p.started = Some(Instant::now());
                                cx.notify();
                            })
                        }),
                )
                .child(
                    Button::new("cursor-pause")
                        .small()
                        .label(if paused { "Resume" } else { "Pause" })
                        .disabled(still || (!playing && !paused))
                        .on_click(move |_, _, cx| {
                            preview.update(cx, |p, cx| {
                                if let Some(start) = p.started.take() {
                                    p.paused = Some(start.elapsed().as_secs_f64());
                                } else if let Some(time) = p.paused.take() {
                                    p.started =
                                        Some(Instant::now() - Duration::from_secs_f64(time));
                                }
                                cx.notify();
                            })
                        }),
                )
                .child(div().text_color(theme::FG_2).child(if still {
                    "Reduce Motion is on. Click to place the cursor."
                } else {
                    "Drag to place the cursor. Replay moves and clicks here."
                })),
        )
        .into_any_element()
}
