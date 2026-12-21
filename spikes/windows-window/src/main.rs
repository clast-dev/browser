//! Probe: one GPUI window showing a CDP screencast and sending input back.
//! Usage: probe WS_URL. Prints one JSON line per observation.

use std::{cell::Cell, ops::Range, rc::Rc, sync::Arc, time::Instant};

use base64::Engine as _;
use futures_util::{SinkExt as _, StreamExt as _};
use gpui::{
    Bounds, Context, ElementInputHandler, EntityInputHandler, FocusHandle, Image, ImageFormat,
    KeyDownEvent, MouseButton, MouseDownEvent, MouseUpEvent, ObjectFit, Pixels, Point, RenderImage,
    ScrollEvent, Task, UTF16Selection, Window, WindowBounds, WindowOptions, canvas, div, img,
    prelude::*, px, rgb, size,
};
use serde_json::{Value, json};
use tokio::sync::mpsc;
use tokio_tungstenite::tungstenite::Message;

const BAR: f32 = 42.0;

struct Probe {
    frame: Option<Arc<RenderImage>>,
    /// Boxes of the last frame: key, mouse, wheel.
    lit: [bool; 3],
    waiting: [Option<Instant>; 3],
    resize: Option<(Instant, u32, u32)>,
    viewport: Rc<Cell<Bounds<Pixels>>>,
    sent_size: (u32, u32),
    send: mpsc::UnboundedSender<(&'static str, Value)>,
    focus: FocusHandle,
    _frames: Task<()>,
}

/// The box at `x`, 50 px down, is white.
fn lit(image: &RenderImage, x: usize) -> bool {
    let width = image.size(0).width.0 as usize;
    let at = (50 * width + x) * 4;
    image
        .as_bytes(0)
        .and_then(|b| b.get(at))
        .is_some_and(|v| *v > 128)
}

fn log(value: Value) {
    println!("{value}");
}

impl Probe {
    fn show(&mut self, image: Arc<RenderImage>, window: &mut Window, cx: &mut Context<Self>) {
        let names = ["key", "mouse", "wheel"];
        for (at, name) in names.iter().enumerate() {
            let now = lit(&image, at * 100 + 50);
            if now != self.lit[at] {
                self.lit[at] = now;
                if let Some(start) = self.waiting[at].take() {
                    let name = *name;
                    // Runs once the window has drawn this frame.
                    window.on_next_frame(move |_, _| {
                        log(json!({"event": name, "ms": start.elapsed().as_secs_f64() * 1e3}));
                    });
                }
            }
        }
        let shown = image.size(0);
        if let Some((start, w, h)) = self.resize
            && shown.width.0 as u32 == w
            && shown.height.0 as u32 == h
        {
            self.resize = None;
            log(
                json!({"event": "resize", "ms": start.elapsed().as_secs_f64() * 1e3, "to": [w, h]}),
            );
        }
        if let Some(old) = self.frame.replace(image) {
            cx.drop_image(old, Some(window));
        }
        cx.notify();
    }

    fn page(&self, at: Point<Pixels>) -> (f32, f32) {
        let at = at - self.viewport.get().origin;
        (f32::from(at.x), f32::from(at.y))
    }

    fn mouse(&mut self, kind: &str, at: Point<Pixels>, extra: Value) {
        let (x, y) = self.page(at);
        let mut event = json!({"type": kind, "x": x, "y": y});
        event
            .as_object_mut()
            .unwrap()
            .extend(extra.as_object().unwrap().clone());
        let _ = self.send.send(("Input.dispatchMouseEvent", event));
    }

    fn fit(&mut self) {
        let bounds = self.viewport.get();
        let to = (
            f32::from(bounds.size.width) as u32,
            f32::from(bounds.size.height) as u32,
        );
        if to != self.sent_size && to.0 > 0 && to.1 > 0 {
            self.sent_size = to;
            self.resize = Some((Instant::now(), to.0, to.1));
            let _ = self.send.send((
                "Emulation.setDeviceMetricsOverride",
                json!({"width": to.0, "height": to.1, "deviceScaleFactor": 1, "mobile": false}),
            ));
        }
    }
}

impl Render for Probe {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let viewport = self.viewport.clone();
        let view = cx.entity();
        let focus = self.focus.clone();
        cx.on_next_frame(window, |this, _, _| this.fit());
        div()
            .size_full()
            .flex()
            .flex_col()
            .bg(rgb(0x202124))
            .text_color(rgb(0xffffff))
            .track_focus(&self.focus)
            // Printable keys come as text through the input handler below.
            .on_key_down(cx.listener(|this, event: &KeyDownEvent, _, _| {
                if this.waiting[0].is_none() {
                    this.waiting[0] = Some(Instant::now());
                }
                log(json!({"event": "keydown", "key": event.keystroke.key, "char": event.keystroke.key_char}));
            }))
            .child(div().h(px(BAR)).p_2().child("Windows probe: streamed Chromium tab"))
            .child(
                div()
                    .flex_1()
                    .min_h_0()
                    .relative()
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener(|this, event: &MouseDownEvent, _, _| {
                            this.waiting[1] = Some(Instant::now());
                            let extra = json!({"button": "left", "clickCount": 1});
                            this.mouse("mousePressed", event.position, extra);
                        }),
                    )
                    .on_mouse_up(
                        MouseButton::Left,
                        cx.listener(|this, event: &MouseUpEvent, _, _| {
                            let extra = json!({"button": "left", "clickCount": 1});
                            this.mouse("mouseReleased", event.position, extra);
                        }),
                    )
                    .on_scroll(cx.listener(|this, event: &ScrollEvent, _, _| {
                        this.waiting[2] = Some(Instant::now());
                        let delta = event.delta.pixel_delta(px(20.0));
                        let extra = json!({"deltaX": 0, "deltaY": -f32::from(delta.y)});
                        this.mouse("mouseWheel", event.position, extra);
                    }))
                    .children(self.frame.clone().map(|frame| {
                        img(frame).size_full().object_fit(ObjectFit::Contain)
                    }))
                    .child(
                        canvas(
                            |_, _, _| {},
                            move |bounds, (), window, cx| {
                                viewport.set(bounds);
                                let handler = ElementInputHandler::new(bounds, view.clone());
                                window.handle_input(&focus, handler, cx);
                            },
                        )
                            .absolute()
.top_0()
.left_0()
                            .size_full(),
                    ),
            )
    }
}

impl EntityInputHandler for Probe {
    fn text_for_range(
        &mut self,
        _: Range<usize>,
        _: &mut Option<Range<usize>>,
        _: &mut Window,
        _: &mut Context<Self>,
    ) -> Option<String> {
        Some(String::new())
    }

    fn selected_text_range(
        &mut self,
        _: bool,
        _: &mut Window,
        _: &mut Context<Self>,
    ) -> Option<UTF16Selection> {
        Some(UTF16Selection {
            range: 0..0,
            reversed: false,
        })
    }

    fn marked_text_range(&self, _: &mut Window, _: &mut Context<Self>) -> Option<Range<usize>> {
        None
    }

    fn unmark_text(&mut self, _: &mut Window, _: &mut Context<Self>) {}

    fn replace_text_in_range(
        &mut self,
        _: Option<Range<usize>>,
        text: &str,
        _: &mut Window,
        _: &mut Context<Self>,
    ) {
        log(json!({"event": "text", "text": text}));
        let _ = self.send.send(("Input.insertText", json!({"text": text})));
    }

    fn replace_and_mark_text_in_range(
        &mut self,
        _: Option<Range<usize>>,
        text: &str,
        _: Option<Range<usize>>,
        _: &mut Window,
        _: &mut Context<Self>,
    ) {
        log(json!({"event": "composing", "text": text}));
    }

    fn bounds_for_range(
        &mut self,
        _: Range<usize>,
        bounds: Bounds<Pixels>,
        _: &mut Window,
        _: &mut Context<Self>,
    ) -> Option<Bounds<Pixels>> {
        Some(bounds)
    }

    fn character_index_for_point(
        &mut self,
        _: Point<Pixels>,
        _: &mut Window,
        _: &mut Context<Self>,
    ) -> Option<usize> {
        None
    }
}

/// Owns the DevTools socket: commands out, screencast frames in.
async fn cdp(
    url: String,
    mut commands: mpsc::UnboundedReceiver<(&'static str, Value)>,
    frames: mpsc::UnboundedSender<Vec<u8>>,
) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    let (socket, _) = tokio_tungstenite::connect_async(url).await?;
    let (mut out, mut input) = socket.split();
    let mut id = 0u64;
    let mut call = |method: &str, params: Value| {
        id += 1;
        Message::text(json!({"id": id, "method": method, "params": params}).to_string())
    };
    out.send(call("Page.enable", json!({}))).await?;
    let focus = json!({"enabled": true});
    out.send(call("Emulation.setFocusEmulationEnabled", focus))
        .await?;
    let cast = json!({"format": "jpeg", "quality": 80, "everyNthFrame": 1});
    out.send(call("Page.startScreencast", cast)).await?;
    loop {
        tokio::select! {
            command = commands.recv() => {
                let Some((method, params)) = command else { return Ok(()) };
                out.send(call(method, params)).await?;
            }
            message = input.next() => {
                let Some(message) = message else { return Ok(()) };
                let Message::Text(text) = message? else { continue };
                let value: Value = serde_json::from_str(text.as_str())?;
                if let Some(error) = value.get("error") {
                    log(json!({"event": "cdp-error", "error": error}));
                }
                if value["method"] == "Page.screencastFrame" {
                    let session = value["params"]["sessionId"].clone();
                    out.send(call("Page.screencastFrameAck", json!({"sessionId": session}))).await?;
                    let data = value["params"]["data"].as_str().unwrap_or_default();
                    frames.send(base64::engine::general_purpose::STANDARD.decode(data)?)?;
                }
            }
        }
    }
}

fn main() {
    let url = std::env::args().nth(1).expect("usage: probe WS_URL");
    let runtime = tokio::runtime::Runtime::new().expect("start tokio");
    let (send, commands) = mpsc::unbounded_channel();
    let (frame_tx, mut frame_rx) = mpsc::unbounded_channel();
    runtime.spawn(async move {
        if let Err(error) = cdp(url, commands, frame_tx).await {
            log(json!({"event": "cdp-ended", "error": error.to_string()}));
        }
    });
    let started = Instant::now();
    gpui_platform::application().run(move |cx| {
        let svg = cx.svg_renderer();
        let options = WindowOptions {
            window_bounds: Some(WindowBounds::Windowed(Bounds::centered(
                None,
                size(px(900.0), px(600.0)),
                cx,
            ))),
            ..Default::default()
        };
        cx.open_window(options, |window, cx| {
            cx.new(|cx| {
                let focus = cx.focus_handle();
                focus.focus(window, cx);
                let frames = cx.spawn_in(window, async move |this, cx| {
                    while let Some(bytes) = frame_rx.recv().await {
                        let decoded =
                            Image::from_bytes(ImageFormat::Jpeg, bytes).to_image_data(svg.clone());
                        let Ok(image) = decoded else { continue };
                        if this
                            .update_in(cx, |this: &mut Probe, window, cx| {
                                this.show(image, window, cx)
                            })
                            .is_err()
                        {
                            return;
                        }
                    }
                });
                log(json!({"event": "window", "ms": started.elapsed().as_secs_f64() * 1e3}));
                Probe {
                    frame: None,
                    lit: [false; 3],
                    waiting: [None; 3],
                    resize: None,
                    viewport: Rc::default(),
                    sent_size: (0, 0),
                    send,
                    focus,
                    _frames: frames,
                }
            })
        })
        .expect("open window");
        cx.activate(true);
    });
}
