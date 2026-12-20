//! One watched Chromium tab in a native Wayland window.

use std::{cell::RefCell, io::ErrorKind, ops::Range, rc::Rc, sync::Arc, time::Duration};

use clast_browser_sdk::{DRIVE_KEYS, DriveInput, Endpoint, Error, ErrorCode, FrameFormat, Tab};
use gpui::{
    Bounds, ClipboardItem, Context, CursorStyle, DispatchPhase, ElementInputHandler,
    EntityInputHandler, FocusHandle, Image, ImageFormat, Keystroke, MouseButton, MouseMoveEvent,
    MouseUpEvent, ObjectFit, Pixels, Point, RenderImage, ScrollDelta, SvgRenderer, UTF16Selection,
    Window, WindowBounds, WindowDecorations, WindowOptions, WindowingModes, canvas, div, img,
    prelude::*, px, rgb, size,
};
use tokio::sync::{mpsc, watch};
use tokio::time::timeout;

use crate::watched_input::{
    Composer, PageCursor, ended_message, merge, page_point, page_point_clamped,
};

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
        let (copied, mut copy_results) = mpsc::unbounded_channel();
        let svg = cx.svg_renderer();
        tasks.spawn(read_frames(
            endpoint.clone(),
            session.clone(),
            tab.clone(),
            svg,
            frames,
        ));
        tasks.spawn(drive(
            endpoint,
            session,
            tab.clone(),
            receive,
            control,
            copied,
        ));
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
                            biased;
                            Some(text) = copy_results.recv() => {
                                if this.update_in(window, |view, _, cx| {
                                    view.copied(text, cx);
                                }).is_err() {
                                    break;
                                }
                            }
                            Ok(()) = control_updates.changed() => {
                                let control = control_updates.borrow_and_update().clone();
                                if this.update_in(window, |view, _, cx| {
                                    // A result can arrive after select polled the clipboard
                                    // receiver but before it saw the new control state.
                                    while let Ok(text) = copy_results.try_recv() {
                                        view.copied(text, cx);
                                    }
                                    if view.control.transition != control.transition {
                                        view.pending = false;
                                    }
                                    view.control = control;
                                    if !view.control.driving {
                                        view.press = None;
                                        view.composer.cancel();
                                    }
                                    cx.notify();
                                }).is_err() {
                                    break;
                                }
                            }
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
                                            view.composer.cancel();
                                            view.ended = Some(message);
                                        }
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
                    composer: Composer::default(),
                    copies_pending: 0,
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

const SERVICE_STOPPED: &str = "The browser service stopped.";

fn connection_message(error: &Error) -> Option<&'static str> {
    match error {
        Error::Rejected(_) => Some("The browser service refused the window's connection."),
        Error::Io(error)
            if matches!(
                error.kind(),
                ErrorKind::ConnectionRefused | ErrorKind::NotFound
            ) =>
        {
            Some("Could not connect to the browser service.")
        }
        _ => None,
    }
}

fn watch_ended(error: &Error) -> String {
    connection_message(error).map_or_else(|| ended_message(error), str::to_owned)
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
            .map_err(|error| watch_ended(&error))?;
        let mut bad = 0;
        while let Some(frame) = watch.next().await.map_err(|error| watch_ended(&error))? {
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
    let message = result.err().unwrap_or_else(|| SERVICE_STOPPED.into());
    updates.send(Feed::Ended(message)).ok();
}

#[derive(Debug)]
enum Command {
    TakeControl,
    HandBack,
    Input(DriveInput),
    /// `after_copy`, here and on a paste: an earlier copy was still running.
    Copy {
        cut: bool,
        after_copy: bool,
    },
    Paste {
        fallback: Option<String>,
        after_copy: bool,
    },
}

/// The text a paste queued behind this copy gets: an empty copy leaves the
/// clipboard to the copy still running ahead of it, never to an older one.
fn copied_text(earlier: Option<String>, after_copy: bool, text: &str) -> Option<String> {
    if text.is_empty() {
        earlier.filter(|_| after_copy)
    } else {
        Some(text.to_owned())
    }
}

fn paste_text(
    fallback: Option<String>,
    after_copy: bool,
    last_copy: Option<&str>,
) -> Option<String> {
    if after_copy && let Some(text) = last_copy {
        return Some(text.to_owned());
    }
    fallback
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
    copied: mpsc::UnboundedSender<Option<String>>,
) {
    let mut driver = None;
    let mut state = Control::default();
    let mut last_copy = None;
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
            let limit = match command {
                Command::TakeControl => Some((30, "Taking control of the tab timed out.")),
                Command::HandBack => Some((10, "Handing the tab back timed out.")),
                _ => None,
            };
            let run = async {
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
                    Command::Copy { cut, after_copy } => {
                        let result = match driver.as_mut() {
                            Some(client) => client.drive_copy(&session, &tab, cut).await,
                            None => Ok(String::new()),
                        };
                        let text = result.as_deref().unwrap_or_default();
                        last_copy = copied_text(last_copy.take(), after_copy, text);
                        copied
                            .send((!text.is_empty()).then(|| text.to_owned()))
                            .ok();
                        result?;
                    }
                    Command::Paste {
                        fallback,
                        after_copy,
                    } => {
                        if let Some(client) = driver.as_mut()
                            && let Some(text) =
                                paste_text(fallback, after_copy, last_copy.as_deref())
                        {
                            client
                                .drive(&session, &tab, DriveInput::Paste { text })
                                .await?;
                        }
                    }
                    Command::TakeControl => {}
                }
                Ok::<(), Error>(())
            };
            let result = match limit {
                Some((seconds, message)) => timeout(Duration::from_secs(seconds), run)
                    .await
                    .map_err(|_| message),
                None => Ok(run.await),
            };
            let (error, disconnect) = match result {
                Ok(Ok(())) => (None, false),
                Ok(Err(error)) => (
                    Some(
                        connection_message(&error).map_or_else(|| error.to_string(), str::to_owned),
                    ),
                    error.code() != Some(ErrorCode::DialogOpen),
                ),
                Err(message) => (Some(message.into()), true),
            };
            if disconnect {
                driver = None;
                state.cursor = PageCursor::Arrow;
            }
            state.driving = driver.is_some();
            if !state.driving {
                last_copy = None;
            }
            state.error = error;
            if limit.is_some() {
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
    composer: Composer,
    copies_pending: usize,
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

    fn can_drive(&self) -> bool {
        self.control.driving && !self.pending && self.ended.is_none()
    }

    fn input(&self, input: DriveInput) {
        if self.can_drive() {
            self.send.send(Command::Input(input)).ok();
        }
    }

    fn copied(&mut self, text: Option<String>, cx: &mut Context<Self>) {
        self.copies_pending -= 1;
        // A copy queued before Hand back still belongs to the person.
        if self.control.driving
            && self.ended.is_none()
            && let Some(text) = text
        {
            cx.write_to_clipboard(ClipboardItem::new_string(text));
        }
    }

    fn release(&mut self, position: Point<Pixels>, window: &Window) {
        if let Some(count) = self.press.take()
            && let Some([x, y]) = self.at(position, window, true)
        {
            self.input(DriveInput::Up { x, y, count });
        }
    }

    fn mouse_up(&mut self, event: &MouseUpEvent, window: &mut Window, _: &mut Context<Self>) {
        self.release(event.position, window);
    }

    fn compose(&mut self, edit: impl FnOnce(&mut Composer) -> Option<DriveInput>) {
        if self.can_drive()
            && let Some(input) = edit(&mut self.composer)
        {
            self.input(input);
        }
    }

    fn marked_len(&self) -> usize {
        self.composer.marked().encode_utf16().count()
    }
}

impl EntityInputHandler for WatchWindow {
    fn text_for_range(
        &mut self,
        _range: Range<usize>,
        adjusted_range: &mut Option<Range<usize>>,
        _window: &mut Window,
        _cx: &mut Context<Self>,
    ) -> Option<String> {
        *adjusted_range = Some(0..self.marked_len());
        Some(self.composer.marked().to_owned())
    }

    fn selected_text_range(
        &mut self,
        _ignore_disabled_input: bool,
        _window: &mut Window,
        _cx: &mut Context<Self>,
    ) -> Option<UTF16Selection> {
        Some(UTF16Selection {
            range: self.composer.selected(),
            reversed: false,
        })
    }

    fn marked_text_range(
        &self,
        _window: &mut Window,
        _cx: &mut Context<Self>,
    ) -> Option<Range<usize>> {
        (!self.composer.marked().is_empty()).then(|| 0..self.marked_len())
    }

    fn unmark_text(&mut self, _window: &mut Window, _cx: &mut Context<Self>) {
        self.compose(Composer::unmark);
    }

    fn replace_text_in_range(
        &mut self,
        _range: Option<Range<usize>>,
        text: &str,
        _window: &mut Window,
        _cx: &mut Context<Self>,
    ) {
        self.compose(|composer| composer.commit(text));
    }

    fn replace_and_mark_text_in_range(
        &mut self,
        _range: Option<Range<usize>>,
        text: &str,
        selection: Option<Range<usize>>,
        _window: &mut Window,
        _cx: &mut Context<Self>,
    ) {
        self.compose(|composer| composer.mark(text, selection));
    }

    fn bounds_for_range(
        &mut self,
        _range: Range<usize>,
        bounds: Bounds<Pixels>,
        _window: &mut Window,
        _cx: &mut Context<Self>,
    ) -> Option<Bounds<Pixels>> {
        Some(bounds)
    }

    fn character_index_for_point(
        &mut self,
        _point: Point<Pixels>,
        _window: &mut Window,
        _cx: &mut Context<Self>,
    ) -> Option<usize> {
        None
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
                            .on_click(cx.listener(|view, _, window, cx| {
                                let command = if view.control.driving {
                                    Command::HandBack
                                } else {
                                    Command::TakeControl
                                };
                                if view.ended.is_none()
                                    && !view.pending
                                    && view.send.send(command).is_ok()
                                {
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
                if !view.can_drive() {
                    return;
                }
                match key_input(&event.keystroke) {
                    Some(KeyInput::Drive(input)) => view.input(input),
                    Some(KeyInput::Copy { cut }) => {
                        let after_copy = view.copies_pending != 0;
                        if view.send.send(Command::Copy { cut, after_copy }).is_ok() {
                            view.copies_pending += 1;
                        }
                    }
                    Some(KeyInput::Paste) => {
                        let fallback = cx.read_from_clipboard().and_then(|item| item.text());
                        view.send
                            .send(Command::Paste {
                                fallback,
                                after_copy: view.copies_pending != 0,
                            })
                            .ok();
                    }
                    None => return,
                }
                cx.stop_propagation();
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
                            if view.can_drive()
                                && let Some([x, y]) = view.at(event.position, window, false)
                            {
                                let count = event.click_count.clamp(1, 2) as u8;
                                view.press = Some(count);
                                view.focus.focus(window, cx);
                                view.input(DriveInput::Down { x, y, count });
                            }
                        }),
                    )
                    .on_mouse_up(MouseButton::Left, cx.listener(Self::mouse_up))
                    .on_mouse_up_out(MouseButton::Left, cx.listener(Self::mouse_up))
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
                            move |bounds, (), window, cx| {
                                let state = view.read(cx);
                                if state.can_drive() {
                                    window.handle_input(
                                        &state.focus,
                                        ElementInputHandler::new(bounds, view.clone()),
                                        cx,
                                    );
                                }
                                window.on_mouse_event(
                                    move |event: &MouseMoveEvent, phase, window, cx| {
                                        if phase != DispatchPhase::Capture {
                                            return;
                                        }
                                        let state = view.read(cx);
                                        if state.press.is_none() {
                                            return;
                                        }
                                        // The release never reached the window. Another button
                                        // pressed meanwhile shows here in the left one's place.
                                        if event.pressed_button.is_none() {
                                            view.update(cx, |state, _| {
                                                state.release(event.position, window)
                                            });
                                        } else if let Some([x, y]) =
                                            state.at(event.position, window, true)
                                        {
                                            state.input(DriveInput::Move {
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
                        .top_0()
                        .left_0()
                        .size_full(),
                    ),
            )
    }
}

#[derive(Debug, PartialEq)]
enum KeyInput {
    Drive(DriveInput),
    Copy { cut: bool },
    Paste,
}

fn key_input(stroke: &Keystroke) -> Option<KeyInput> {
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
            if modifiers.alt || modifiers.shift {
                return None;
            }
            return Some(match name.as_str() {
                "V" => KeyInput::Paste,
                _ => KeyInput::Copy { cut: name == "X" },
            });
        }
        let control = if modifiers.control { "Mod+" } else { "" };
        let alt = if modifiers.alt { "Alt+" } else { "" };
        let shift = if modifiers.shift { "Shift+" } else { "" };
        return Some(KeyInput::Drive(DriveInput::Key {
            key: format!("{control}{alt}{shift}{name}"),
        }));
    }
    // Let Wayland hand printable keys to the input handler, including
    // a finished dead-key composition or an input method's ASCII commit.
    None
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
    use clast_browser_sdk::ErrorBody;

    #[test]
    fn wayland_keys_send_page_chords_and_leave_text_to_the_input_handler() {
        let shifted_left = Keystroke {
            key: "left".into(),
            key_char: None,
            modifiers: gpui::Modifiers::shift(),
        };
        assert_eq!(
            key_input(&shifted_left),
            Some(KeyInput::Drive(DriveInput::Key {
                key: "Shift+ArrowLeft".into()
            }))
        );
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
        assert_eq!(key_input(&unicode), None);
        assert_eq!(
            key_input(&Keystroke {
                key: "a".into(),
                key_char: Some("a".into()),
                modifiers: Default::default(),
            }),
            None
        );
    }

    #[test]
    fn only_plain_ctrl_clipboard_chords_are_handled() {
        for (key, action) in [
            ("c", KeyInput::Copy { cut: false }),
            ("x", KeyInput::Copy { cut: true }),
            ("v", KeyInput::Paste),
        ] {
            let mut stroke = Keystroke {
                key: key.into(),
                key_char: None,
                modifiers: gpui::Modifiers {
                    control: true,
                    ..Default::default()
                },
            };
            assert_eq!(key_input(&stroke), Some(action));
            stroke.modifiers.shift = true;
            assert_eq!(key_input(&stroke), None);
            stroke.modifiers.shift = false;
            stroke.modifiers.alt = true;
            assert_eq!(key_input(&stroke), None);
            stroke.modifiers.alt = false;
            stroke.modifiers.platform = true;
            assert_eq!(key_input(&stroke), None);
        }
    }

    #[test]
    fn a_paste_waits_for_the_copy_ahead_of_it_and_falls_back_to_the_keypress_read() {
        let fallback = || Some("äußere".into());
        let copied = Some("Grüße");
        assert_eq!(paste_text(fallback(), true, copied).as_deref(), copied);
        assert_eq!(paste_text(None, true, copied).as_deref(), copied);
        assert_eq!(paste_text(fallback(), true, None), fallback());
        assert_eq!(paste_text(fallback(), false, copied), fallback());
    }

    #[test]
    fn an_empty_copy_keeps_the_text_of_the_copy_still_running_ahead_of_it() {
        let cut = copied_text(None, false, "Grüße");
        assert_eq!(cut.as_deref(), Some("Grüße"));
        assert_eq!(copied_text(cut.clone(), true, ""), cut);
        assert_eq!(
            copied_text(cut.clone(), true, "neu").as_deref(),
            Some("neu")
        );
        assert_eq!(copied_text(cut, false, ""), None, "an older copy");
    }

    #[test]
    fn a_refused_owner_connection_has_a_plain_message() {
        let rejected = Error::Rejected(ErrorBody {
            code: ErrorCode::Unauthorized,
            message: "invalid token".into(),
        });
        for (error, message) in [
            (
                rejected,
                "The browser service refused the window's connection.",
            ),
            (
                Error::Io(ErrorKind::ConnectionRefused.into()),
                "Could not connect to the browser service.",
            ),
        ] {
            assert_eq!(connection_message(&error), Some(message));
            assert_eq!(watch_ended(&error), message);
        }
    }
}
