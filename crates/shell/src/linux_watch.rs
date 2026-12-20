//! One watched Chromium tab in a native Wayland window.

use std::{cell::RefCell, rc::Rc, sync::Arc};

use clast_browser_sdk::{DRIVE_KEYS, DriveInput, Endpoint, Error, ErrorCode, FrameFormat, Tab};
use gpui::{
    Bounds, Context, CursorStyle, DispatchPhase, FocusHandle, Image, ImageFormat, Keystroke,
    MouseButton, MouseMoveEvent, MouseUpEvent, ObjectFit, Pixels, Point, RenderImage, ScrollDelta,
    SvgRenderer, Window, WindowBounds, WindowDecorations, WindowOptions, WindowingModes, canvas,
    div, img, prelude::*, px, rgb, size,
};
use tokio::sync::{mpsc, watch};

use crate::watched_input::{PageCursor, ended_message, merge, page_point, page_point_clamped};

const BAR: Pixels = px(42.0);

/// This many frames in a row that do not decode end the watch.
const MAX_BAD_FRAMES: usize = 10;

pub fn run() -> Result<(), Box<dyn std::error::Error>> {
    let mut args = std::env::args().skip(1);
    let (Some(session), Some(tab), None) = (args.next(), args.next(), args.next()) else {
        return Err("Usage: linux-watch SESSION TAB".into());
    };
    if std::env::var_os("WAYLAND_DISPLAY").is_none() {
        return Err("linux-watch requires a native Wayland session.".into());
    }

    let endpoint = Endpoint::from_env()?;
    let tab = Tab(tab);
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()?;
    let result = Rc::new(RefCell::new(Ok(())));
    let startup = result.clone();
    let tasks = runtime.handle().clone();
    gpui_platform::linux(WindowingModes::WAYLAND).run(move |cx| {
        let (frames, mut frame_updates) = watch::channel(Feed::Waiting);
        let (control, mut control_updates) = watch::channel(Control::default());
        let (send, receive) = mpsc::unbounded_channel();
        let svg = cx.svg_renderer();
        tasks.spawn(read_frames(
            endpoint.clone(),
            session.clone(),
            tab.clone(),
            svg,
            frames,
        ));
        tasks.spawn(drive(endpoint, session, tab.clone(), receive, control));
        let options = WindowOptions {
            app_id: Some("clast-linux-watch".into()),
            window_bounds: Some(WindowBounds::Windowed(Bounds::centered(
                None,
                size(px(960.0), px(650.0)),
                cx,
            ))),
            window_min_size: Some(size(px(420.0), px(260.0))),
            window_decorations: Some(WindowDecorations::Server),
            ..Default::default()
        };
        let opened = cx.open_window(options, move |window, cx| {
            window.set_window_title("Clast Browser — Watched tab");
            cx.new(|cx: &mut Context<WatchWindow>| {
                let focus = cx.focus_handle();
                focus.focus(window, cx);
                cx.spawn_in(window, async move |this, window| {
                    loop {
                        tokio::select! {
                            Ok(()) = frame_updates.changed() => {
                                let frame = frame_updates.borrow_and_update().clone();
                                if this.update_in(window, |view, window, cx| {
                                    match frame {
                                        Feed::Waiting => {}
                                        Feed::Frame(frame) => {
                                            if let Some(previous) = view.frame.replace(frame) {
                                                cx.drop_image(previous.image, Some(window));
                                            }
                                        }
                                        Feed::Ended(message) => {
                                            view.send.send(Command::HandBack).ok();
                                            view.ended = Some(message);
                                        }
                                    }
                                    cx.notify();
                                }).is_err() {
                                    break;
                                }
                            }
                            Ok(()) = control_updates.changed() => {
                                let control = control_updates.borrow_and_update().clone();
                                if this.update_in(window, |view, _, cx| {
                                    if view.control.transition != control.transition {
                                        view.pending = false;
                                    }
                                    view.control = control;
                                    if !view.control.driving {
                                        view.press = None;
                                    }
                                    cx.notify();
                                }).is_err() {
                                    break;
                                }
                            }
                            else => break,
                        }
                    }
                })
                .detach();
                WatchWindow {
                    focus,
                    tab,
                    frame: None,
                    ended: None,
                    control: Control::default(),
                    pending: false,
                    press: None,
                    send,
                }
            })
        });
        if let Err(error) = opened {
            *startup.borrow_mut() = Err(error.into());
            cx.quit();
        }
    });
    result.replace(Ok(()))
}

#[derive(Clone)]
struct Frame {
    image: Arc<RenderImage>,
    css: [f64; 2],
}

#[derive(Clone)]
enum Feed {
    Waiting,
    Frame(Frame),
    Ended(String),
}

async fn read_frames(
    endpoint: Endpoint,
    session: String,
    tab: Tab,
    svg: SvgRenderer,
    updates: watch::Sender<Feed>,
) {
    let result = async {
        let mut watch = endpoint
            .watch(&session, &tab)
            .await
            .map_err(|error| ended_message(&error))?;
        let mut bad = 0;
        while let Some(frame) = watch.next().await.map_err(|error| ended_message(&error))? {
            let format = match frame.format {
                FrameFormat::Jpeg => ImageFormat::Jpeg,
                FrameFormat::Png => ImageFormat::Png,
            };
            match Image::from_bytes(format, frame.image).to_image_data(svg.clone()) {
                Ok(image) => {
                    bad = 0;
                    let size = image.size(0);
                    let css = frame
                        .css_size
                        .unwrap_or([f64::from(size.width.0), f64::from(size.height.0)]);
                    if updates.send(Feed::Frame(Frame { image, css })).is_err() {
                        return Ok(());
                    }
                }
                Err(error) => {
                    bad += 1;
                    if bad == MAX_BAD_FRAMES {
                        return Err(format!("Watching stopped: {error}"));
                    }
                }
            }
        }
        Ok::<(), String>(())
    }
    .await;
    let message = result
        .err()
        .unwrap_or_else(|| "The browser service stopped.".into());
    updates.send(Feed::Ended(message)).ok();
}

#[derive(Debug)]
enum Command {
    TakeControl,
    HandBack,
    Input(DriveInput),
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
struct Control {
    driving: bool,
    cursor: PageCursor,
    error: Option<String>,
    transition: u64,
}

async fn drive(
    endpoint: Endpoint,
    session: String,
    tab: Tab,
    mut commands: mpsc::UnboundedReceiver<Command>,
    updates: watch::Sender<Control>,
) {
    let mut driver = None;
    let mut state = Control::default();
    while let Some(first) = commands.recv().await {
        let mut batch = vec![first];
        while let Ok(next) = commands.try_recv() {
            match (batch.last_mut(), next) {
                (Some(Command::Input(last)), Command::Input(next)) => {
                    if let Some(next) = merge(last, next) {
                        batch.push(Command::Input(next));
                    }
                }
                (_, next) => batch.push(next),
            }
        }
        for command in batch {
            let previous = state.clone();
            let transition = matches!(command, Command::TakeControl | Command::HandBack);
            let result = async {
                match command {
                    Command::TakeControl if driver.is_none() => {
                        let mut client = endpoint.driver().await?;
                        // Chromium treats cancellation with no composition as a no-op.
                        // The first drive acquires the lease without a page click or key.
                        client
                            .drive(
                                &session,
                                &tab,
                                DriveInput::Compose {
                                    text: String::new(),
                                    selection: None,
                                },
                            )
                            .await?;
                        driver = Some(client);
                    }
                    Command::HandBack => {
                        if let Some(mut client) = driver.take() {
                            client.drive_end(&session, &tab).await?;
                        }
                        state.cursor = PageCursor::Arrow;
                    }
                    Command::Input(input) => {
                        if let Some(client) = driver.as_mut() {
                            match input {
                                DriveInput::Move {
                                    x,
                                    y,
                                    pressed: false,
                                } => {
                                    let cursor = client.drive_hover(&session, &tab, [x, y]).await?;
                                    state.cursor = PageCursor::from_css(&cursor);
                                }
                                _ => client.drive(&session, &tab, input).await?,
                            }
                        }
                    }
                    Command::TakeControl => {}
                }
                Ok::<(), Error>(())
            }
            .await;
            if let Err(error) = &result
                && error.code() != Some(ErrorCode::DialogOpen)
            {
                driver = None;
                state.cursor = PageCursor::Arrow;
            }
            state.driving = driver.is_some();
            state.error = result.err().map(|error| error.to_string());
            if transition {
                state.transition += 1;
            }
            if state != previous && updates.send(state.clone()).is_err() {
                return;
            }
        }
    }
}

struct WatchWindow {
    focus: FocusHandle,
    tab: Tab,
    /// The newest frame. It stays, dimmed, after the watch ended.
    frame: Option<Frame>,
    ended: Option<String>,
    control: Control,
    pending: bool,
    press: Option<u8>,
    send: mpsc::UnboundedSender<Command>,
}

impl WatchWindow {
    fn at(&self, point: Point<Pixels>, window: &Window, clamp: bool) -> Option<[f64; 2]> {
        let frame = self.frame.as_ref()?;
        let viewport = window.viewport_size();
        let size = [f64::from(viewport.width), f64::from(viewport.height - BAR)];
        let point = [f64::from(point.x), f64::from(point.y - BAR)];
        if clamp {
            page_point_clamped(point, size, frame.css)
        } else {
            page_point(point, size, frame.css)
        }
    }

    fn input(&self, input: DriveInput) {
        if self.control.driving && !self.pending {
            self.send.send(Command::Input(input)).ok();
        }
    }

    fn release(&mut self, event: &MouseUpEvent, window: &mut Window, _: &mut Context<Self>) {
        if let Some(count) = self.press.take()
            && let Some([x, y]) = self.at(event.position, window, true)
        {
            self.input(DriveInput::Up { x, y, count });
        }
    }
}

impl Render for WatchWindow {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let driving = self.control.driving;
        let label = if driving { "Hand back" } else { "Take control" };
        let ended = self.ended.is_some();
        let live = self.frame.is_some() && !ended;
        let status = match &self.ended {
            Some(message) => message.clone(),
            None if self.frame.is_none() => "Connecting…".into(),
            None if self.pending && driving => "Handing back…".into(),
            None if self.pending => "Taking control after the agent's current action…".into(),
            None if driving => "Human control".into(),
            None => "Agent control".into(),
        };
        let view = cx.entity();
        let enabled = live && !self.pending;
        let toolbar = div()
            .h(BAR)
            .flex_none()
            .px_3()
            .gap_3()
            .flex()
            .items_center()
            .bg(rgb(0x263346))
            .text_color(rgb(0xf1f5f9))
            .children((!ended).then(|| {
                div()
                    .id("control")
                    .px_3()
                    .py_1()
                    .rounded_sm()
                    .bg(rgb(if enabled { 0x375d8c } else { 0x465269 }))
                    .when(enabled, |button| {
                        button
                            .cursor_pointer()
                            .on_click(cx.listener(move |view, _, window, cx| {
                                let command = if driving {
                                    Command::HandBack
                                } else {
                                    Command::TakeControl
                                };
                                if !view.pending && view.send.send(command).is_ok() {
                                    view.pending = true;
                                    view.focus.focus(window, cx);
                                    cx.notify();
                                }
                            }))
                    })
                    .child(label)
            }))
            .child(status)
            .child(format!("Tab {}", self.tab.0))
            .children(self.control.error.clone().filter(|_| !ended));
        div()
            .size_full()
            .flex()
            .flex_col()
            .bg(rgb(0x10151d))
            .track_focus(&self.focus)
            .on_key_down(cx.listener(|view, event: &gpui::KeyDownEvent, _, cx| {
                if let Some(input) = key_input(&event.keystroke) {
                    view.input(input);
                    cx.stop_propagation();
                }
            }))
            .child(toolbar)
            .child(
                div()
                    .id("page")
                    .flex_1()
                    .min_h_0()
                    .overflow_hidden()
                    .cursor(cursor_style(self.control.cursor))
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener(|view, event: &gpui::MouseDownEvent, window, cx| {
                            if view.control.driving
                                && !view.pending
                                && let Some([x, y]) = view.at(event.position, window, false)
                            {
                                let count = event.click_count.clamp(1, 2) as u8;
                                view.press = Some(count);
                                view.focus.focus(window, cx);
                                view.input(DriveInput::Down { x, y, count });
                            }
                        }),
                    )
                    .on_mouse_up(MouseButton::Left, cx.listener(Self::release))
                    .on_mouse_up_out(MouseButton::Left, cx.listener(Self::release))
                    .on_mouse_move(cx.listener(|view, event: &MouseMoveEvent, window, _| {
                        if view.press.is_none()
                            && let Some([x, y]) = view.at(event.position, window, false)
                        {
                            view.input(DriveInput::Move {
                                x,
                                y,
                                pressed: false,
                            });
                        }
                    }))
                    .on_scroll(cx.listener(|view, event: &gpui::ScrollEvent, window, _| {
                        if let Some([x, y]) = view.at(event.position, window, false) {
                            let [delta_x, delta_y] = match event.delta {
                                ScrollDelta::Pixels(delta) => {
                                    [-f64::from(delta.x), -f64::from(delta.y)]
                                }
                                ScrollDelta::Lines(delta) => {
                                    [-f64::from(delta.x) * 40.0, -f64::from(delta.y) * 40.0]
                                }
                            };
                            if delta_x != 0.0 || delta_y != 0.0 {
                                view.input(DriveInput::Wheel {
                                    x,
                                    y,
                                    delta_x,
                                    delta_y,
                                });
                            }
                        }
                    }))
                    .children(self.frame.as_ref().map(|frame| {
                        img(frame.image.clone())
                            .size_full()
                            .object_fit(ObjectFit::Contain)
                            .when(ended, |image| image.opacity(0.4))
                    }))
                    // An element hears moves only while hovered; a drag goes on
                    // outside the page.
                    .child(
                        canvas(
                            |_, _, _| {},
                            move |_, (), window, _| {
                                window.on_mouse_event(
                                    move |event: &MouseMoveEvent, phase, window, cx| {
                                        if phase != DispatchPhase::Capture {
                                            return;
                                        }
                                        let view = view.read(cx);
                                        if view.press.is_some()
                                            && let Some([x, y]) =
                                                view.at(event.position, window, true)
                                        {
                                            view.input(DriveInput::Move {
                                                x,
                                                y,
                                                pressed: true,
                                            });
                                        }
                                    },
                                );
                            },
                        )
                        .absolute()
                        .size_0(),
                    ),
            )
    }
}

fn key_input(stroke: &Keystroke) -> Option<DriveInput> {
    let modifiers = stroke.modifiers;
    if modifiers.platform {
        return None;
    }
    let key = DRIVE_KEYS.iter().copied().find(|key| {
        let name = match *key {
            "ArrowLeft" => "left",
            "ArrowRight" => "right",
            "ArrowUp" => "up",
            "ArrowDown" => "down",
            name => name,
        };
        name.eq_ignore_ascii_case(&stroke.key)
    });
    let letter = modifiers.control
        && stroke.key.len() == 1
        && stroke.key.as_bytes()[0].is_ascii_alphabetic();
    if key.is_some() || letter {
        let name = key.map_or_else(|| stroke.key.to_ascii_uppercase(), str::to_owned);
        if matches!(name.as_str(), "C" | "X" | "V") {
            return None;
        }
        let control = if modifiers.control { "Mod+" } else { "" };
        let alt = if modifiers.alt { "Alt+" } else { "" };
        let shift = if modifiers.shift { "Shift+" } else { "" };
        return Some(DriveInput::Key {
            key: format!("{control}{alt}{shift}{name}"),
        });
    }
    stroke
        .key_char
        .clone()
        .filter(|_| !modifiers.control && !modifiers.alt)
        .map(|text| DriveInput::Text { text })
}

fn cursor_style(cursor: PageCursor) -> CursorStyle {
    match cursor {
        PageCursor::Arrow => CursorStyle::Arrow,
        PageCursor::Hand => CursorStyle::PointingHand,
        PageCursor::Text => CursorStyle::IBeam,
        PageCursor::Crosshair => CursorStyle::Crosshair,
        PageCursor::OpenHand => CursorStyle::OpenHand,
        PageCursor::ClosedHand => CursorStyle::ClosedHand,
        PageCursor::NotAllowed => CursorStyle::OperationNotAllowed,
        PageCursor::ResizeHorizontal => CursorStyle::ResizeLeftRight,
        PageCursor::ResizeVertical => CursorStyle::ResizeUpDown,
        PageCursor::ResizeDiagonalDown => CursorStyle::ResizeUpLeftDownRight,
        PageCursor::ResizeDiagonalUp => CursorStyle::ResizeUpRightDownLeft,
        PageCursor::Copy => CursorStyle::DragCopy,
        PageCursor::Link => CursorStyle::DragLink,
        PageCursor::ContextMenu => CursorStyle::ContextualMenu,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wayland_keys_use_page_chords_and_printable_unicode() {
        let shifted_left = Keystroke {
            key: "left".into(),
            key_char: None,
            modifiers: gpui::Modifiers::shift(),
        };
        assert_eq!(
            key_input(&shifted_left),
            Some(DriveInput::Key {
                key: "Shift+ArrowLeft".into()
            })
        );
        let clipboard = Keystroke {
            key: "c".into(),
            key_char: None,
            modifiers: gpui::Modifiers {
                control: true,
                ..Default::default()
            },
        };
        assert_eq!(key_input(&clipboard), None);
        let menu = Keystroke {
            key: "f".into(),
            key_char: Some("f".into()),
            modifiers: gpui::Modifiers {
                alt: true,
                ..Default::default()
            },
        };
        assert_eq!(key_input(&menu), None);
        let unicode = Keystroke {
            key: "e".into(),
            key_char: Some("é".into()),
            modifiers: Default::default(),
        };
        assert_eq!(
            key_input(&unicode),
            Some(DriveInput::Text { text: "é".into() })
        );
    }
}
