//! Note captures live above the native page. Only the displayed PNG is
//! decoded by the viewer, independently of GPUI's thumbnail asset cache.
use std::sync::Arc;

use gpui::{
    Context, FocusHandle, Image, MouseButton, Pixels, Point, RenderImage, Task, Window, div, img,
    point, prelude::*, px,
};
use gpui_component::{
    Disableable as _, FocusTrapElement as _, Sizable as _, StyledExt as _,
    button::{Button, ButtonVariants as _},
};

use super::{Shell, focus_chrome, theme};

const BAR: f32 = 52.;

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
    fn fit(self) -> f32 {
        let extent = self.half - point(px(24.), px(24.));
        (extent.x / self.image.x)
            .min(extent.y / self.image.y)
            .max(0.001)
            * self.scale
    }

    fn clamp(self, pan: Point<Pixels>, zoom: f32) -> Point<Pixels> {
        let margin = self.image * (zoom / self.scale) - self.half;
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

pub(super) struct Viewer {
    title: String,
    images: [Option<Arc<Image>>; 2],
    current: usize,
    focus: FocusHandle,
    origin: FocusHandle,
    transform: Transform,
    stage: Option<Stage>,
    texture: Option<Arc<RenderImage>>,
    loading: Option<Task<()>>,
}

impl Viewer {
    fn release(&mut self, window: &mut Window, cx: &mut Context<Shell>) {
        self.loading = None;
        if let Some(texture) = self.texture.take() {
            cx.drop_image(texture, Some(window));
        }
    }

    fn display(&mut self, index: usize, window: &mut Window, cx: &mut Context<Shell>) {
        let Some(image) = self.images[index].clone() else {
            return;
        };
        self.release(window, cx);
        self.current = index;
        self.stage = None;
        self.transform = Transform::default();
        if dimensions(&image.bytes).is_err() {
            cx.notify();
            return;
        }
        let renderer = cx.svg_renderer();
        self.loading = Some(cx.spawn(async move |shell, cx| {
            let decoded = cx
                .background_executor()
                .spawn(async move { image.to_image_data(renderer).ok() })
                .await;
            let _ = shell.update(cx, |shell, cx| {
                if let Some(viewer) = &mut shell.viewer {
                    viewer.texture = decoded;
                    viewer.loading = None;
                    cx.notify();
                }
            });
        }));
        cx.notify();
    }
}

impl Shell {
    pub fn note_viewer_label(&self) -> Option<&'static str> {
        self.viewer
            .as_ref()
            .map(|viewer| ["Before", "After"][viewer.current])
    }

    pub fn note_viewer_zoom(&self) -> Option<f32> {
        let viewer = self.viewer.as_ref()?;
        Some(viewer.transform.zoom.unwrap_or(viewer.stage?.fit()))
    }

    pub(super) fn open_viewer(
        &mut self,
        title: String,
        images: [Option<Arc<Image>>; 2],
        after: bool,
        origin: FocusHandle,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let current = usize::from(after);
        if images[current].is_none() || self.viewer.is_some() {
            return;
        }
        self.dismiss_address_suggestions(cx);
        self.page_should_have_focus = false;
        self.focus_page_on_mount = false;
        focus_chrome(window);
        let focus = cx.focus_handle();
        focus.focus(window, cx);
        let mut viewer = Viewer {
            title,
            images,
            current,
            focus,
            origin,
            transform: Transform::default(),
            stage: None,
            texture: None,
            loading: None,
        };
        viewer.display(current, window, cx);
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
            "left" | "right" => {
                let index = usize::from(key == "right");
                if index != viewer.current {
                    viewer.display(index, window, cx);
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
        let half = point(viewport.width / 2., (viewport.height - px(BAR)) / 2.);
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
        if let Some(texture) = &viewer.texture {
            let size = texture.size(0);
            let geometry = Stage {
                half,
                image: point(px(size.width.0 as f32 / 2.), px(size.height.0 as f32 / 2.)),
                scale: window.scale_factor(),
            };
            viewer.stage = Some(geometry);
            let transform = &mut viewer.transform;
            let zoom = transform.zoom.unwrap_or_else(|| geometry.fit());
            transform.pan = geometry.clamp(transform.pan, zoom);
            let radius = geometry.image * (zoom / geometry.scale);
            let pos = half + transform.pan - radius;
            percent = format!("{:.0}%", zoom * 100.);
            stage = stage
                .child(
                    img(texture.clone())
                        .absolute()
                        .left(pos.x)
                        .top(pos.y)
                        .w(radius.x * 2.)
                        .h(radius.y * 2.),
                )
                .on_scroll(cx.listener(move |shell, event: &gpui::ScrollEvent, _, cx| {
                    let delta = f32::from(event.delta.pixel_delta(px(32.)).y);
                    if let Some(viewer) = &mut shell.viewer {
                        viewer.transform.zoom_at(
                            geometry,
                            (delta * 0.007).exp(),
                            event.position - center,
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
                            event.position - center,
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
                        if event.click_count == 2 {
                            if t.zoom.is_some() {
                                *t = Transform::default();
                            } else {
                                t.zoom_at(
                                    geometry,
                                    (1. / geometry.fit()).max(2.),
                                    event.position - center,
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
                        let t = &mut viewer.transform;
                        if event.pressed_button == Some(MouseButton::Left) {
                            if let Some(start) = t.drag {
                                t.pan = geometry.clamp(event.position - start, zoom);
                                cx.notify();
                            }
                        } else {
                            t.drag = None;
                        }
                    }),
                )
                .on_mouse_up(
                    MouseButton::Left,
                    cx.listener(|shell, _, _, _| {
                        if let Some(viewer) = &mut shell.viewer {
                            viewer.transform.drag = None;
                        }
                    }),
                )
                .on_mouse_up_out(
                    MouseButton::Left,
                    cx.listener(|shell, _, _, _| {
                        if let Some(viewer) = &mut shell.viewer {
                            viewer.transform.drag = None;
                        }
                    }),
                );
        } else {
            stage = stage.child(if viewer.loading.is_some() {
                "Loading…"
            } else {
                "Capture unavailable"
            });
        }
        let button = |id: &'static str, text: &'static str, key: &'static str| {
            Button::new(id).small().ghost().label(text).on_click(
                cx.listener(move |shell, _, window, cx| shell.viewer_command(key, window, cx)),
            )
        };
        let paired = viewer.images.iter().all(Option::is_some);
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
                        .when(paired, |bar| {
                            bar.child(
                                button("previous", "‹", "left")
                                    .accessibility_label("Previous capture")
                                    .disabled(viewer.current == 0),
                            )
                        })
                        .child(div().font_semibold().child(label))
                        .when(paired, |bar| {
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
                .focus_trap("capture-viewer-focus", &viewer.focus),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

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
                        [Some(image), None],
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
                Arc::downgrade(shell.viewer.as_ref().unwrap().texture.as_ref().unwrap())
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
                    [None, None],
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
