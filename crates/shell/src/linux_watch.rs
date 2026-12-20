//! One watched Chromium tab in a native Wayland window.

use std::{
    cell::RefCell, collections::HashSet, io::ErrorKind, ops::Range, rc::Rc, sync::Arc,
    time::Duration,
};

use clast_browser_sdk::{
    Client, DRIVE_KEYS, DialogKind, DriveInput, Endpoint, Error, ErrorCode, FrameFormat, Tab,
    WatchedDialog, WatchedDialogState,
};
use gpui::{
    Bounds, ClipboardItem, Context, CursorStyle, DispatchPhase, ElementInputHandler,
    EntityInputHandler, FocusHandle, Image, ImageFormat, Keystroke, MouseButton, MouseMoveEvent,
    MouseUpEvent, ObjectFit, Pixels, Point, RenderImage, ScrollDelta, SvgRenderer, UTF16Selection,
    Window, WindowBounds, WindowDecorations, WindowOptions, WindowingModes, canvas, div, img,
    prelude::*, px, rgb, size,
};
use tokio::sync::{mpsc, watch};
use tokio::time::timeout;

use crate::watched_input::dialogs::{
    DialogKey, Prompt, dialog_key, dialog_labels, dialog_message, prompt_for, visible_char,
};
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
                                        view.pending = None;
                                    }
                                    view.update_control(control);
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
                                            view.send.send(Command::Stop).ok();
                                            view.composer.cancel();
                                            view.press = None;
                                            view.prompt = None;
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
                    pending: None,
                    press: None,
                    composer: Composer::default(),
                    prompt: None,
                    dialog_keys: HashSet::new(),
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
        let mut watch = loop {
            match endpoint.watch(&session, &tab).await {
                Ok(watch) => break watch,
                // Chromium cannot take a first frame while a dialog blocks
                // the page. The control connection can show and answer it.
                Err(error) if is_dialog_open(&error) => tokio::time::sleep(DIALOG_POLL).await,
                Err(error) => return Err(watch_ended(&error)),
            }
        };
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
    Stop,
    RefreshDialog,
    TakeControl,
    HandBack,
    Answer {
        id: u64,
        accept: bool,
        text: Option<String>,
    },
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

const DIALOG_POLL: Duration = Duration::from_millis(150);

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

#[derive(Clone, Debug, Default, PartialEq)]
struct Control {
    driving: bool,
    cursor: PageCursor,
    dialog: Option<WatchedDialog>,
    error: Option<String>,
    /// The error answers the person or says why control ended: a later
    /// dialog poll that succeeds does not clear it.
    keep_error: bool,
    transition: u64,
}

impl Control {
    fn update_dialog(&mut self, next: WatchedDialogState) {
        self.driving = next.driving;
        self.dialog = next.dialog;
        if !self.driving || self.dialog.is_some() {
            self.cursor = PageCursor::Arrow;
        }
    }

    fn update_error(&mut self, error: Option<String>, refresh: bool, was_driving: bool) {
        if !refresh || !self.keep_error || self.driving {
            let lost = was_driving && !self.driving;
            self.keep_error = error.is_some() && (!refresh || lost);
            self.error = error;
        }
    }
}

async fn drive(
    endpoint: Endpoint,
    session: String,
    tab: Tab,
    mut commands: mpsc::UnboundedReceiver<Command>,
    updates: watch::Sender<Control>,
    copied: mpsc::UnboundedSender<Option<String>>,
) {
    let mut client = None;
    let mut state = Control::default();
    let mut last_copy = None;
    let mut legacy = false;
    let mut poll = tokio::time::interval(DIALOG_POLL);
    poll.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    loop {
        let first = tokio::select! {
            biased;
            _ = poll.tick(), if !legacy => Command::RefreshDialog,
            command = commands.recv() => match command {
                Some(command) => command,
                None => return,
            },
        };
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
            if matches!(command, Command::Stop) {
                return;
            }
            let previous = state.clone();
            let limit = match command {
                Command::TakeControl => Some((30, "Taking control of the tab timed out.")),
                Command::HandBack => Some((10, "Handing the tab back timed out.")),
                Command::Answer { .. } => Some((10, "Answering the page dialog timed out.")),
                Command::RefreshDialog => Some((3, "Could not read the page dialog in time.")),
                _ => None,
            };
            let refresh = matches!(command, Command::RefreshDialog);
            let answer = matches!(command, Command::Answer { .. });
            let changes_control = matches!(command, Command::TakeControl | Command::HandBack);
            let run = async {
                match command {
                    Command::RefreshDialog => {
                        let client = connect_driver(&mut client, &endpoint).await?;
                        state.update_dialog(client.watched_dialog(&session, &tab).await?);
                    }
                    Command::TakeControl if !state.driving => {
                        let client = connect_driver(&mut client, &endpoint).await?;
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
                        state.driving = true;
                    }
                    Command::HandBack => {
                        if let Some(client) = client.as_mut().filter(|_| state.driving) {
                            client.drive_end(&session, &tab).await?;
                        }
                        state.driving = false;
                        state.cursor = PageCursor::Arrow;
                    }
                    Command::Answer { id, accept, text } => {
                        if let Some(client) = client.as_mut().filter(|_| state.driving)
                            && state.dialog.as_ref().is_some_and(|open| open.id == id)
                        {
                            state.update_dialog(
                                client
                                    .answer_watched_dialog(&session, &tab, id, accept, text)
                                    .await?,
                            );
                        }
                    }
                    Command::Input(input) => {
                        if let Some(client) = page_driver(&mut client, &state) {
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
                        let result = match page_driver(&mut client, &state) {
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
                        if let Some(client) = page_driver(&mut client, &state)
                            && let Some(text) =
                                paste_text(fallback, after_copy, last_copy.as_deref())
                        {
                            client
                                .drive(&session, &tab, DriveInput::Paste { text })
                                .await?;
                        }
                    }
                    Command::TakeControl | Command::Stop => {}
                }
                Ok::<(), Error>(())
            };
            let result = match limit {
                Some((seconds, message)) => timeout(Duration::from_secs(seconds), run)
                    .await
                    .map_err(|_| message),
                None => Ok(run.await),
            };
            let mut reread = false;
            let (mut error, disconnect) = match result {
                Ok(Ok(())) => {
                    reread = changes_control && !legacy;
                    (None, false)
                }
                Ok(Err(error))
                    if is_dialog_open(&error)
                        || (answer && error.code() == Some(ErrorCode::NoDialog)) =>
                {
                    reread = !legacy;
                    (legacy.then(|| "A page dialog is open. Update the browser service to answer it here.".into()), false)
                }
                Ok(Err(error)) if refresh && error.code() == Some(ErrorCode::Unsupported) => {
                    legacy = true;
                    (
                        Some(
                            "Update the browser service to show dialogs in the watched tab.".into(),
                        ),
                        true,
                    )
                }
                Ok(Err(_)) if answer => (Some("Could not answer the page dialog.".into()), true),
                Ok(Err(error)) => (
                    Some(
                        connection_message(&error).map_or_else(|| error.to_string(), str::to_owned),
                    ),
                    true,
                ),
                Err(message) => (Some(message.into()), true),
            };
            if disconnect {
                client = None;
                state.driving = false;
                state.dialog = None;
                state.cursor = PageCursor::Arrow;
            }
            if reread && let Some(connection) = client.as_mut() {
                match timeout(
                    Duration::from_secs(3),
                    connection.watched_dialog(&session, &tab),
                )
                .await
                {
                    Ok(Ok(dialog)) => state.update_dialog(dialog),
                    _ => {
                        client = None;
                        state.driving = false;
                        state.dialog = None;
                        state.cursor = PageCursor::Arrow;
                        error = Some("Could not read the page dialog.".into());
                    }
                }
            }
            if !state.driving {
                last_copy = None;
            }
            state.update_error(error, refresh, previous.driving);
            if limit.is_some() && !refresh {
                state.transition += 1;
            }
            if state != previous && updates.send(state.clone()).is_err() {
                return;
            }
        }
    }
}

fn is_dialog_open(error: &Error) -> bool {
    error.code() == Some(ErrorCode::DialogOpen)
}

async fn connect_driver<'a>(
    client: &'a mut Option<Client>,
    endpoint: &Endpoint,
) -> Result<&'a mut Client, Error> {
    if client.is_none() {
        *client = Some(endpoint.driver().await?);
    }
    Ok(client.as_mut().expect("connected above"))
}

fn page_driver<'a>(client: &'a mut Option<Client>, state: &Control) -> Option<&'a mut Client> {
    client
        .as_mut()
        .filter(|_| state.driving && state.dialog.is_none())
}

enum Pending {
    TakeControl,
    HandBack,
    Answer,
}

struct WatchWindow {
    focus: FocusHandle,
    tab: Tab,
    /// The newest frame. It stays, dimmed, after the watch ended.
    frame: Option<Frame>,
    ended: Option<String>,
    control: Control,
    pending: Option<Pending>,
    press: Option<u8>,
    composer: Composer,
    prompt: Option<Prompt>,
    dialog_keys: HashSet<String>,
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
        self.control.driving
            && self.control.dialog.is_none()
            && self.pending.is_none()
            && self.ended.is_none()
    }

    fn can_answer(&self) -> bool {
        self.control.driving
            && self.control.dialog.is_some()
            && self.pending.is_none()
            && self.ended.is_none()
    }

    fn answer_dialog(&mut self, id: u64, accept: bool, cx: &mut Context<Self>) {
        if !self.can_answer()
            || self
                .control
                .dialog
                .as_ref()
                .is_none_or(|open| open.id != id)
        {
            return;
        }
        if accept {
            self.compose(Composer::unmark, cx);
        }
        let text = if accept {
            self.prompt.as_ref().and_then(Prompt::answer)
        } else {
            None
        };
        if self.send.send(Command::Answer { id, accept, text }).is_ok() {
            self.pending = Some(Pending::Answer);
            cx.notify();
        }
    }

    fn dialog_key_down(&mut self, event: &gpui::KeyDownEvent, cx: &mut Context<Self>) {
        if !self.can_answer() {
            cx.stop_propagation();
            return;
        }
        let open = self.control.dialog.as_ref().expect("answerable dialog");
        let (id, kind) = (open.id, open.dialog.kind);
        let stroke = &event.keystroke;
        let modifiers = stroke.modifiers;
        let plain = !modifiers.alt && !modifiers.shift && !modifiers.platform;
        // Printable keys still go to the local input handler on Wayland.
        match dialog_key(kind, &stroke.key, modifiers.control, plain) {
            Some(DialogKey::Answer(accept)) if !event.is_held => self.answer_dialog(id, accept, cx),
            Some(DialogKey::Answer(_)) => {}
            Some(DialogKey::Paste) => {
                if let Some(text) = cx.read_from_clipboard().and_then(|item| item.text()) {
                    self.compose(|composer| composer.commit(&text), cx);
                }
            }
            Some(action @ (DialogKey::Edit | DialogKey::SelectAll))
                if self.composer.marked().is_empty() && !modifiers.alt && !modifiers.platform =>
            {
                if let Some(prompt) = &mut self.prompt {
                    if action == DialogKey::SelectAll {
                        prompt.select_all();
                    } else {
                        prompt.edit(&stroke.key);
                    }
                    cx.notify();
                }
            }
            None if self.prompt.is_some() && stroke.key_char.is_some() => return,
            _ => {}
        }
        cx.stop_propagation();
    }

    fn update_control(&mut self, control: Control) {
        let id = |state: &Control| state.dialog.as_ref().map(|open| open.id);
        if !control.driving
            || self.control.driving != control.driving
            || id(&self.control) != id(&control)
        {
            self.press = None;
            self.composer.cancel();
        }
        self.prompt = prompt_for(
            self.prompt.take(),
            control.dialog.as_ref(),
            control.driving && self.ended.is_none(),
        );
        self.control = control;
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

    fn compose(
        &mut self,
        edit: impl FnOnce(&mut Composer) -> Option<DriveInput>,
        cx: &mut Context<Self>,
    ) {
        if self.can_answer()
            && let Some(prompt) = &mut self.prompt
        {
            if let Some(DriveInput::Text { text }) = edit(&mut self.composer) {
                prompt.insert(&text);
            }
            cx.notify();
        } else if self.can_drive()
            && let Some(input) = edit(&mut self.composer)
        {
            self.input(input);
        }
    }

    fn marked_len(&self) -> usize {
        self.composer.marked().encode_utf16().count()
    }

    fn dialog_panel(&self, window: &Window, cx: &mut Context<Self>) -> Option<impl IntoElement> {
        let opened = self
            .control
            .dialog
            .as_ref()
            .filter(|_| self.ended.is_none())?;
        let id = opened.id;
        let kind = opened.dialog.kind;
        let (title, accept, dismiss) = dialog_labels(kind);
        let prompt = self.prompt.as_ref().map(|prompt| {
            let (before, selected, after) = prompt.parts();
            // Keep the text beside the caret visible in the small window.
            let before_start = before
                .char_indices()
                .rev()
                .nth(23)
                .map_or(0, |(index, _)| index);
            let before: String = before[before_start..].chars().map(visible_char).collect();
            let selection = if self.composer.marked().is_empty() {
                selected
            } else {
                self.composer.marked()
            };
            let selection: String = selection.chars().take(24).map(visible_char).collect();
            let after: String = after.chars().take(24).map(visible_char).collect();
            let view = cx.entity();
            div()
                .relative()
                .flex()
                .items_center()
                .overflow_hidden()
                .whitespace_nowrap()
                .px_2()
                .h(px(30.))
                .border_1()
                .border_color(rgb(0x7196c2))
                .rounded_sm()
                .cursor(CursorStyle::IBeam)
                .child(before)
                .child(div().bg(rgb(0x375d8c)).child(selection))
                .child(div().w(px(1.)).h(px(16.)).flex_none().bg(rgb(0xf1f5f9)))
                .child(after)
                .child(
                    canvas(
                        |_, _, _| {},
                        move |bounds, (), window, cx| {
                            let state = view.read(cx);
                            if state.can_answer() {
                                window.handle_input(
                                    &state.focus,
                                    ElementInputHandler::new(bounds, view.clone()),
                                    cx,
                                );
                            }
                        },
                    )
                    .absolute()
                    .top_0()
                    .left_0()
                    .size_full(),
                )
        });
        let button = |label: &'static str, accept, cx: &mut Context<Self>| {
            div()
                .id((label, id))
                .px_3()
                .py_1()
                .rounded_sm()
                .bg(rgb(if accept { 0x375d8c } else { 0x465269 }))
                .when(self.can_answer(), |button| {
                    button
                        .cursor_pointer()
                        .on_click(cx.listener(move |view, _, _, cx| {
                            view.answer_dialog(id, accept, cx);
                        }))
                })
                .child(label)
        };
        let buttons = self.control.driving.then(|| {
            div()
                .flex()
                .gap_2()
                .justify_end()
                .children(dismiss.map(|label| button(label, false, cx)))
                .child(button(accept, true, cx))
        });
        let (message, truncated) = dialog_message(&opened.dialog.message.text);
        // Leave room for the prompt, buttons and truncation notice at the minimum size.
        let message_height =
            (window.viewport_size().height - BAR - px(170.)).clamp(px(36.), px(280.));
        Some(
            div()
                .id(("dialog", id))
                .absolute()
                .inset_0()
                .bg(gpui::rgba(0x10151dbf))
                .flex()
                .items_center()
                .justify_center()
                .on_scroll(|_, _, cx| cx.stop_propagation())
                .child(
                    div()
                        .w_full()
                        .min_w_0()
                        .max_w(px(520.))
                        .mx_4()
                        .p_2()
                        .flex()
                        .flex_col()
                        .gap_1()
                        .bg(rgb(0x263346))
                        .text_color(rgb(0xf1f5f9))
                        .rounded_md()
                        .child(div().font_weight(gpui::FontWeight::SEMIBOLD).child(title))
                        .children(
                            (kind == DialogKind::BeforeUnload)
                                .then_some("Changes you made may not be saved."),
                        )
                        .children((!message.is_empty()).then(|| {
                            div()
                                .px_2()
                                .py_1()
                                .bg(rgb(0x10151d))
                                .child(
                                    div()
                                        .text_sm()
                                        .text_color(rgb(0xb9c9dd))
                                        .child("Message from the page"),
                                )
                                .child(
                                    div()
                                        .id("message")
                                        .w_full()
                                        .max_h(message_height)
                                        .overflow_y_scroll()
                                        .restrict_scroll_to_axis()
                                        .whitespace_normal()
                                        .child(message),
                                )
                        }))
                        .children(truncated.then_some("The page message was shortened."))
                        .children((!self.control.driving).then_some("Take control to answer."))
                        .children(prompt)
                        .children(buttons),
                ),
        )
    }
}

impl EntityInputHandler for WatchWindow {
    fn text_for_range(
        &mut self,
        range: Range<usize>,
        adjusted_range: &mut Option<Range<usize>>,
        _window: &mut Window,
        _cx: &mut Context<Self>,
    ) -> Option<String> {
        if let Some(prompt) = &self.prompt {
            let (before, selected, after) = prompt.parts();
            let mark = self.composer.marked();
            let middle = if mark.is_empty() { selected } else { mark };
            let display: Vec<u16> = [before, middle, after].concat().encode_utf16().collect();
            let end = range.end.min(display.len());
            let range = range.start.min(end)..end;
            let text = String::from_utf16_lossy(&display[range.clone()]);
            *adjusted_range = Some(range);
            return Some(text);
        }
        *adjusted_range = Some(0..self.marked_len());
        Some(self.composer.marked().to_owned())
    }

    fn selected_text_range(
        &mut self,
        _ignore_disabled_input: bool,
        _window: &mut Window,
        _cx: &mut Context<Self>,
    ) -> Option<UTF16Selection> {
        let range = match &self.prompt {
            Some(prompt) if self.composer.marked().is_empty() => prompt.selection_utf16(),
            Some(prompt) => {
                let start = prompt.selection_utf16().start;
                let active = self.composer.selected();
                start + active.start..start + active.end
            }
            None => self.composer.selected(),
        };
        Some(UTF16Selection {
            range,
            reversed: false,
        })
    }

    fn marked_text_range(
        &self,
        _window: &mut Window,
        _cx: &mut Context<Self>,
    ) -> Option<Range<usize>> {
        (!self.composer.marked().is_empty()).then(|| {
            let start = self
                .prompt
                .as_ref()
                .map_or(0, |prompt| prompt.selection_utf16().start);
            start..start + self.marked_len()
        })
    }

    fn unmark_text(&mut self, _window: &mut Window, cx: &mut Context<Self>) {
        self.compose(Composer::unmark, cx);
    }

    fn replace_text_in_range(
        &mut self,
        _range: Option<Range<usize>>,
        text: &str,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.compose(|composer| composer.commit(text), cx);
    }

    fn replace_and_mark_text_in_range(
        &mut self,
        _range: Option<Range<usize>>,
        text: &str,
        selection: Option<Range<usize>>,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.compose(|composer| composer.mark(text, selection), cx);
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
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let driving = self.control.driving;
        let label = if driving { "Hand back" } else { "Take control" };
        let ended = self.ended.is_some();
        let live = (self.frame.is_some() || self.control.dialog.is_some()) && !ended;
        let status = match (&self.ended, &self.pending) {
            (Some(message), _) => message.as_str(),
            (_, _) if !live => "Connecting…",
            (_, Some(Pending::Answer)) => "Answering the page dialog…",
            (_, Some(Pending::HandBack)) => "Handing back…",
            (_, Some(Pending::TakeControl)) => "Taking control after the agent's current action…",
            (_, None) if driving => "Human control",
            (_, None) => "Agent control",
        };
        let view = cx.entity();
        let enabled = live && self.pending.is_none();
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
                                let (command, pending) = if view.control.driving {
                                    (Command::HandBack, Pending::HandBack)
                                } else {
                                    (Command::TakeControl, Pending::TakeControl)
                                };
                                if view.ended.is_none()
                                    && view.pending.is_none()
                                    && view.send.send(command).is_ok()
                                {
                                    view.pending = Some(pending);
                                    view.focus.focus(window, cx);
                                    cx.notify();
                                }
                            }))
                    })
                    .child(label)
            }))
            .child(status.to_owned())
            .child(format!("Tab {}", self.tab.0))
            .children(self.control.error.clone().filter(|_| !ended));
        div()
            .size_full()
            .flex()
            .flex_col()
            .bg(rgb(0x10151d))
            .track_focus(&self.focus)
            .on_key_up(cx.listener(|view, event: &gpui::KeyUpEvent, _, _| {
                view.dialog_keys.remove(&event.keystroke.key);
            }))
            .on_key_down(cx.listener(|view, event: &gpui::KeyDownEvent, _, cx| {
                if view.control.dialog.is_some() {
                    view.dialog_keys.insert(event.keystroke.key.clone());
                    view.dialog_key_down(event, cx);
                    return;
                }
                if !event.is_held {
                    view.dialog_keys.remove(&event.keystroke.key);
                } else if view.dialog_keys.contains(&event.keystroke.key) {
                    cx.stop_propagation();
                    return;
                }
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
                    .relative()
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
                    )
                    .children(self.dialog_panel(window, cx)),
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
    fn successful_dialog_polls_clear_only_the_errors_of_polls() {
        let mut control = Control::default();
        control.update_error(Some("Transient failure".into()), true, false);
        control.update_error(None, true, false);
        assert_eq!(control.error, None);

        control.update_error(Some("Take control refused".into()), false, false);
        control.update_error(None, true, false);
        assert_eq!(control.error.as_deref(), Some("Take control refused"));
        control.update_error(None, false, false);

        control.update_error(Some("Control lost".into()), true, true);
        control.update_error(None, true, false);
        assert_eq!(control.error.as_deref(), Some("Control lost"));
        control.driving = true;
        control.update_error(None, false, false);
        assert_eq!(control.error, None);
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
