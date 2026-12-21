//! The window on Linux and Windows: the agents' sessions, and one watched
//! Chromium or Firefox tab. Only its start and the item in the desktop's
//! status area differ between the two.

use std::{
    cell::{Cell, RefCell},
    ops::Range,
    path::{Path, PathBuf},
    rc::Rc,
    sync::Arc,
    time::{Duration, Instant},
};

use clast_browser_sdk::{
    Client, DRIVE_KEYS, DialogKind, DriveInput, Endpoint, Error, ErrorCode, FrameFormat, Popup,
    Tab, WatchedDialog, WatchedDialogState,
};
use gpui::{
    App, Bounds, ClipboardItem, Context, CursorStyle, DispatchPhase, ElementInputHandler,
    EntityInputHandler, FocusHandle, Image, ImageFormat, Keystroke, MouseButton, MouseExitEvent,
    MouseMoveEvent, MouseUpEvent, ObjectFit, Pixels, Point, RenderImage, ScrollDelta, ScrollHandle,
    SharedString, SvgRenderer, Task, UTF16Selection, Window, WindowBounds, WindowDecorations,
    WindowOptions, canvas, div, fill, img, point, prelude::*, px, rgb, size,
};
use tokio::sync::{mpsc, watch};
use tokio::time::timeout;

mod address;
mod background;
mod home;
mod popup;
mod strip;

use address::{AddressBar, Shortcut};
use background::Background;
use home::HomeWindow;
use strip::StripTab;

use crate::drive::OpenPopup;
use crate::instance::{Claim, Request, claim};
use crate::popup_panel::passes_open_popup;
use crate::watched_input::dialogs::{
    DialogInput, DialogKey, LineEdit, Prompt, dialog_key, dialog_labels, dialog_message,
    dialog_origin, prompt_for, visible_char,
};
use crate::watched_input::{
    Composer, Composition, Field, PageCursor, SERVICE_STOPPED, connection_message, ended_message,
    merge, page_point, page_point_clamped,
};

const BAR: Pixels = px(42.0);
const DIALOG_LINE_HEIGHT: Pixels = px(20.);

/// This many frames in a row that do not decode end the watch.
const MAX_BAD_FRAMES: usize = 10;

pub fn run() -> Result<(), Box<dyn std::error::Error>> {
    let mut args = std::env::args().skip(1);
    let watched = match (args.next(), args.next(), args.next()) {
        (None, ..) => None,
        (Some(session), Some(tab), None) => Some((session, Tab(strip::canonical(&tab)))),
        _ => return Err("Usage: clast-browser-shell [SESSION TAB]".into()),
    };
    #[cfg(target_os = "linux")]
    if std::env::var_os("WAYLAND_DISPLAY").is_none() {
        return Err("Clast Browser's window requires a native Wayland session.".into());
    }

    let endpoint = Endpoint::from_env()?;
    // One app per service has the status item: a later launch hands over and
    // exits. A launch on one tab is a window of its own.
    let instance = match watched {
        Some(_) => None,
        None => match claim(&claimed(&endpoint.socket), Request::Open { activate: true }) {
            Ok(Claim::Handed) => return Ok(()),
            Ok(Claim::First(instance)) => Some(instance),
            Err(error) => {
                eprintln!("{error}; starting without a status item");
                None
            }
        },
    };
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()?;
    let launches = instance.and_then(|instance| {
        let _entered = runtime.enter();
        instance
            .serve()
            .inspect_err(|error| eprintln!("could not take later launches: {error}"))
            .ok()
    });
    let result = Rc::new(RefCell::new(Ok(())));
    let startup = result.clone();
    let tasks = runtime.handle().clone();
    #[cfg(target_os = "linux")]
    let app = gpui_platform::linux(gpui::WindowingModes::WAYLAND);
    #[cfg(windows)]
    let app = gpui_platform::application();
    app.run(move |cx| {
        cx.set_app_identity("clast-browser", "Clast Browser");
        let svg = cx.svg_renderer();
        let options = window_options(cx);
        let opened = match watched {
            Some((session, tab)) => {
                let link = Link {
                    endpoint,
                    session,
                    tasks,
                    svg,
                };
                cx.open_window(options, move |window, cx| {
                    cx.new(|cx| WatchWindow::new(link, tab, window, cx))
                })
                .map(drop)
            }
            None => {
                let home = (endpoint.clone(), tasks.clone(), svg.clone());
                cx.open_window(options, move |window, cx| {
                    let (endpoint, tasks, svg) = home;
                    cx.new(|cx| HomeWindow::new(endpoint, tasks, svg, None, window, cx))
                })
                .map(|window| {
                    if let Some(launches) = launches {
                        let background = Background {
                            endpoint,
                            tasks,
                            svg,
                            window: window.into(),
                            requests: Vec::new(),
                        };
                        background.start(launches, cx);
                    }
                })
            }
        };
        if let Err(error) = opened {
            *startup.borrow_mut() = Err(error.into());
            cx.quit();
        }
    });
    result.replace(Ok(()))
}

/// The path the app claims for the service on `socket`. [`claim`] replaces
/// the extension, and `a.sock` and `a.alt` are two services.
fn claimed(socket: &Path) -> PathBuf {
    let mut path = socket.as_os_str().to_owned();
    path.push(".window");
    path.into()
}

fn window_options(cx: &App) -> WindowOptions {
    WindowOptions {
        app_id: Some("clast-browser".into()),
        window_bounds: Some(WindowBounds::Windowed(Bounds::centered(
            None,
            size(px(960.0), px(650.0)),
            cx,
        ))),
        window_min_size: Some(size(px(420.0), px(260.0))),
        window_decorations: Some(WindowDecorations::Server),
        ..Default::default()
    }
}

/// What reaches the tabs of one session.
struct Link {
    endpoint: Endpoint,
    session: String,
    tasks: tokio::runtime::Handle,
    svg: SvgRenderer,
}

/// The tasks and channels that watch and drive one tab.
struct Connection {
    send: mpsc::UnboundedSender<Command>,
    frames: watch::Receiver<Feed>,
    control: watch::Receiver<Control>,
    copies: mpsc::UnboundedReceiver<Option<String>>,
    tasks: Vec<tokio::task::JoinHandle<()>>,
}

impl Link {
    fn open(&self, tab: &Tab) -> Connection {
        let (frames, frame_updates) = watch::channel(Feed::Waiting);
        let (control, control_updates) = watch::channel(Control::default());
        let (send, receive) = mpsc::unbounded_channel();
        let (copied, copies) = mpsc::unbounded_channel();
        let tasks = vec![
            self.tasks.spawn(read_frames(
                self.endpoint.clone(),
                self.session.clone(),
                tab.clone(),
                self.svg.clone(),
                frames,
            )),
            self.tasks.spawn(drive(
                self.endpoint.clone(),
                self.session.clone(),
                tab.clone(),
                receive,
                control,
                copied,
            )),
        ];
        Connection {
            send,
            frames: frame_updates,
            control: control_updates,
            copies,
            tasks,
        }
    }
}

/// Reads the session's tabs while the window is open. The listing never
/// wakes or starts the browser. `None` until the first answer.
async fn poll_tabs(
    endpoint: Endpoint,
    session: String,
    updates: watch::Sender<Option<Vec<StripTab>>>,
) {
    let mut client = None;
    let mut wait = Duration::ZERO;
    loop {
        tokio::select! {
            () = updates.closed() => return,
            () = tokio::time::sleep(wait) => {}
        }
        let listed = timeout(Duration::from_secs(3), async {
            connect_driver(&mut client, &endpoint)
                .await?
                .session_tabs(&session)
                .await
        })
        .await;
        wait = strip::next_poll(wait, matches!(listed, Ok(Ok(_))));
        match listed {
            Ok(Ok(tabs)) => {
                let tabs: Vec<_> = tabs
                    .iter()
                    .map(|tab| StripTab::new(&tab.tab.0, &tab.title.text, &tab.url))
                    .collect();
                updates.send_if_modified(|current| {
                    let changed = current.as_ref() != Some(&tabs);
                    if changed {
                        *current = Some(tabs);
                    }
                    changed
                });
            }
            Ok(Err(error)) if error.code() == Some(ErrorCode::UnknownSession) => {
                // The session is gone: no stale buttons, no more polling.
                updates.send_if_modified(|current| current.take().is_some());
                return;
            }
            _ => client = None,
        }
    }
}

#[derive(Clone)]
struct Frame {
    image: Arc<RenderImage>,
    css: [f64; 2],
    /// Counts the tab's documents.
    revision: u64,
    /// Empty while the service does not say.
    url: String,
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
                Err(error) => return Err(ended_message(&error)),
            }
        };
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
                    let frame = Frame {
                        image,
                        css,
                        revision: frame.revision,
                        url: frame.url.unwrap_or_default(),
                    };
                    if updates.send(Feed::Frame(frame)).is_err() {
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
    /// Sends the tab to another page, or stops that. `id` counts the loads.
    Load {
        id: u64,
        input: DriveInput,
    },
    /// The window closed this popup: input is the page's again.
    ClosePopup(u64),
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
    right_click: bool,
    right_click_notice: bool,
    cursor: PageCursor,
    dialog: Option<WatchedDialog>,
    popup: Option<Arc<Popup>>,
    /// The tab waits for another page. Chromium holds back input to this one
    /// until the server answers, and everything sent after that input waits
    /// too. So the page gets none, which leaves Hand back, Stop and another
    /// address free to go out.
    opening: bool,
    /// The tab loads: as `opening`, or the page it shows has not finished.
    /// Stop shows meanwhile.
    loading: bool,
    /// The load that failed last, and why.
    load_failure: Option<(u64, String)>,
    error: Option<String>,
    /// The error answers the person or says why control ended: a later
    /// dialog poll that succeeds does not clear it.
    keep_error: bool,
    transition: u64,
}

impl Control {
    fn update_dialog(&mut self, next: WatchedDialogState) {
        self.driving = next.driving;
        self.right_click = next.right_click;
        // A page asking whether to leave is not left yet.
        self.opening = next.driving && next.opening && next.dialog.is_none();
        self.loading = next.driving && next.loading && next.dialog.is_none();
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
    let mut open_popup = OpenPopup::default();
    // A popup a press answered shows once its button is up, so the rest of
    // the press goes to the page and not to the popup. Until then it holds
    // back no input: the release may never come.
    let mut pressed_popup = None;
    // A release that came while the tab waited for another page. Sent then,
    // it would wait behind the load, and so would Stop and Hand back.
    let mut owed_release = None;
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
        if !state.opening
            && let Some(release) = owed_release.take()
        {
            batch.insert(0, Command::Input(release));
        }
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
            let loads = matches!(command, Command::Load { .. });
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
                    Command::Input(input @ DriveInput::Up { .. }) if state.opening => {
                        owed_release = Some(input);
                    }
                    Command::Input(input) => {
                        if let Some(client) = page_driver(&mut client, &state)
                            && !state.opening
                            && open_popup.admits(&input)
                            && (state.popup.is_none() || passes_open_popup(&input))
                        {
                            open_popup.sending(&input);
                            match input {
                                DriveInput::RightClick { .. } if !state.right_click => {
                                    state.right_click_notice = true;
                                }
                                DriveInput::Move {
                                    x,
                                    y,
                                    pressed: false,
                                } => {
                                    let cursor = client.drive_hover(&session, &tab, [x, y]).await?;
                                    state.cursor = PageCursor::from_css(&cursor);
                                }
                                DriveInput::Choose { .. } | DriveInput::Color { .. } => {
                                    match client.drive(&session, &tab, input).await {
                                        // The page changed or removed the control meanwhile.
                                        Err(error)
                                            if error.code() == Some(ErrorCode::NotInteractable) => {
                                        }
                                        sent => sent?,
                                    }
                                }
                                _ => {
                                    let down = matches!(input, DriveInput::Down { .. });
                                    let up = matches!(input, DriveInput::Up { .. });
                                    let mut popup =
                                        client.drive_popups(&session, &tab, input).await?;
                                    if let Some(popup) = &popup {
                                        open_popup.answered(popup);
                                    }
                                    if down {
                                        pressed_popup = popup.take();
                                    } else if up {
                                        popup = popup.or(pressed_popup.take());
                                    }
                                    if let Some(popup) = popup {
                                        state.popup = Some(Arc::new(popup));
                                    }
                                }
                            }
                        }
                    }
                    Command::Load { id, input } => {
                        // A popup the window has not shown yet goes too.
                        open_popup.close();
                        pressed_popup = None;
                        if let Some(client) = page_driver(&mut client, &state) {
                            match client.drive(&session, &tab, input.clone()).await {
                                Err(error) if error.code() == Some(ErrorCode::NavigationFailed) => {
                                    state.load_failure =
                                        Some((id, address::failure(&input, &error)));
                                }
                                sent => sent?,
                            }
                        }
                    }
                    Command::ClosePopup(id) => {
                        if open_popup.id() == Some(id) {
                            open_popup.close();
                        }
                    }
                    Command::Copy { cut, after_copy } => {
                        let page = page_driver(&mut client, &state)
                            .filter(|_| state.popup.is_none() && !state.opening);
                        let result = match page {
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
                            && state.popup.is_none()
                            && !state.opening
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
                    reread = (changes_control || loads) && !legacy;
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
                // A service from before the address bar does not know its input.
                Ok(Err(Error::Rejected(body))) if loads && body.code == ErrorCode::BadRequest => (
                    Some("Update the browser service to use the address bar.".into()),
                    true,
                ),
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
                state.opening = false;
                state.loading = false;
                // The hand back releases a button still down.
                owed_release = None;
            }
            if !state.driving || state.dialog.is_some() {
                open_popup.close();
            }
            state.popup = state
                .popup
                .take()
                .filter(|popup| open_popup.id() == Some(popup.id()));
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

struct LeftPress {
    count: u8,
    other_button_released: bool,
}

impl LeftPress {
    fn lost(&self, reported: Option<MouseButton>) -> bool {
        reported.is_none() && !self.other_button_released
    }
}

struct WatchWindow {
    focus: FocusHandle,
    /// The tab the window watches.
    tab: Tab,
    /// The session's tabs in open order, once the service has listed them.
    tabs: Option<Vec<StripTab>>,
    link: Link,
    /// The newest frame. It stays, dimmed, after the watch ended.
    frame: Option<Frame>,
    ended: Option<String>,
    control: Control,
    pending: Option<Pending>,
    press: Option<LeftPress>,
    composer: Composer,
    composing_in: Composition,
    prompt: Option<Prompt>,
    dialog_input: DialogInput,
    message_scroll: ScrollHandle,
    popup: Option<popup::OpenPanel>,
    /// The popup shown last, which never opens again.
    last_popup: Option<u64>,
    address_bar: AddressBar,
    /// Where `search.engine` is set.
    state_dir: Option<PathBuf>,
    /// The document the last press or key was for, and a popup it opens.
    input_revision: Cell<u64>,
    page_bounds: Cell<Bounds<Pixels>>,
    copies_pending: usize,
    /// Why the last choice in the tab strip did nothing.
    strip_notice: Option<&'static str>,
    /// The tab that choice was for, when handing back would let it through.
    hand_back_offer: Option<StripTab>,
    /// The tab to watch once the hand back on its way succeeded.
    after_hand_back: Option<String>,
    strip_scroll: ScrollHandle,
    send: mpsc::UnboundedSender<Command>,
    /// The watch and drive tasks of `tab`.
    tasks: Vec<tokio::task::JoinHandle<()>>,
    /// Feeds `tab`'s updates in. Dropping it stops them.
    listener: Option<Task<()>>,
    tab_listener: Option<Task<()>>,
}

impl WatchWindow {
    fn new(link: Link, tab: Tab, window: &mut Window, cx: &mut Context<Self>) -> Self {
        window.set_window_title("Clast Browser — Watched tab");
        // The app can outlive the window, and gpui drops a closed window's
        // view only seconds later. The person's control ends right here.
        let view = cx.weak_entity();
        window.on_window_should_close(cx, move |window, cx| {
            view.update(cx, |view, cx| view.detach(window, cx)).ok();
            true
        });
        let focus = cx.focus_handle();
        focus.focus(window, cx);
        let (listed, tab_updates) = watch::channel(None);
        link.tasks.spawn(poll_tabs(
            link.endpoint.clone(),
            link.session.clone(),
            listed,
        ));
        let connection = link.open(&tab);
        let mut view = Self {
            focus,
            tab,
            tabs: None,
            state_dir: link.endpoint.state_dir.clone(),
            link,
            frame: None,
            ended: None,
            control: Control::default(),
            pending: None,
            press: None,
            composer: Composer::default(),
            composing_in: Composition::default(),
            prompt: None,
            dialog_input: DialogInput::default(),
            message_scroll: ScrollHandle::new(),
            popup: None,
            last_popup: None,
            address_bar: AddressBar::default(),
            input_revision: Cell::default(),
            page_bounds: Cell::default(),
            copies_pending: 0,
            strip_notice: None,
            hand_back_offer: None,
            after_hand_back: None,
            strip_scroll: ScrollHandle::new(),
            send: connection.send.clone(),
            tasks: Vec::new(),
            listener: None,
            tab_listener: None,
        };
        view.listen_for_tabs(tab_updates, window, cx);
        view.attach(connection, window, cx);
        view
    }

    fn attach(&mut self, connection: Connection, window: &mut Window, cx: &mut Context<Self>) {
        let Connection {
            send,
            mut frames,
            mut control,
            mut copies,
            tasks,
        } = connection;
        self.send = send;
        self.tasks = tasks;
        self.listener = Some(cx.spawn_in(window, async move |this, window| {
            loop {
                tokio::select! {
                    biased;
                    Some(text) = copies.recv() => {
                        if this.update_in(window, |view, _, cx| {
                            view.copied(text, cx);
                        }).is_err() {
                            break;
                        }
                    }
                    Ok(()) = control.changed() => {
                        let control = control.borrow_and_update().clone();
                        let switched = this.update_in(window, |view, window, cx| {
                            // A result can arrive after select polled the clipboard
                            // receiver but before it saw the new control state.
                            while let Ok(text) = copies.try_recv() {
                                view.copied(text, cx);
                            }
                            let settled = view.control.transition != control.transition;
                            if settled {
                                view.pending = None;
                                view.clear_strip_notice();
                            }
                            view.update_control(control, window);
                            cx.notify();
                            settled && view.finish_hand_back(window, cx)
                        });
                        // These channels are the old tab's after a switch.
                        if !matches!(switched, Ok(false)) {
                            break;
                        }
                    }
                    Ok(()) = frames.changed() => {
                        let frame = frames.borrow_and_update().clone();
                        if this.update_in(window, |view, window, cx| {
                            match frame {
                                Feed::Waiting => {}
                                Feed::Frame(frame) => {
                                    if let Some(previous) = view.frame.replace(frame) {
                                        cx.drop_image(previous.image, Some(window));
                                    }
                                    view.close_popup_of_another_document();
                                }
                                Feed::Ended(message) => view.end(message),
                            }
                            cx.notify();
                        }).is_err() {
                            break;
                        }
                    }
                    else => break,
                }
            }
        }));
    }

    fn listen_for_tabs(
        &mut self,
        mut updates: watch::Receiver<Option<Vec<StripTab>>>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.tab_listener = Some(cx.spawn_in(window, async move |this, window| {
            while updates.changed().await.is_ok() {
                let tabs = updates.borrow_and_update().clone();
                if this
                    .update_in(window, |view, _, cx| {
                        view.tabs = tabs;
                        let gone = view
                            .hand_back_offer
                            .as_ref()
                            .is_some_and(|tab| view.listed(&tab.id).is_none());
                        // Not under a press: the page moves when the row goes.
                        // The release clears it then.
                        if gone && view.press.is_none() {
                            view.clear_strip_notice();
                        }
                        cx.notify();
                    })
                    .is_err()
                {
                    break;
                }
            }
        }));
    }

    /// The watch is over: the last frame stays, dimmed.
    fn end(&mut self, message: String) {
        self.send.send(Command::Stop).ok();
        self.composer.cancel();
        self.press = None;
        self.prompt = None;
        self.popup = None;
        self.address_bar.reset();
        self.clear_strip_notice();
        self.after_hand_back = None;
        self.ended = Some(message);
    }

    fn clear_strip_notice(&mut self) {
        self.strip_notice = None;
        self.hand_back_offer = None;
    }

    /// Takes control of the watched tab, or hands it back.
    fn change_control(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let (command, pending) = if self.control.driving {
            (Command::HandBack, Pending::HandBack)
        } else {
            (Command::TakeControl, Pending::TakeControl)
        };
        if self.ended.is_none() && self.pending.is_none() && self.send.send(command).is_ok() {
            self.pending = Some(pending);
            self.popup = None;
            self.address_bar.reset();
            self.focus.focus(window, cx);
            cx.notify();
        }
    }

    /// Goes to the tab a hand back was for. A hand back that failed or a tab
    /// that closed meanwhile leaves the window where it is.
    fn finish_hand_back(&mut self, window: &mut Window, cx: &mut Context<Self>) -> bool {
        let Some(target) = self.after_hand_back.take() else {
            return false;
        };
        let target = self.listed(&target).cloned();
        match target {
            Some(tab) if !self.control.driving && self.control.error.is_none() => {
                self.switch_to(&tab, window, cx);
                true
            }
            _ => false,
        }
    }

    fn listed(&self, id: &str) -> Option<&StripTab> {
        self.tabs.as_deref()?.iter().find(|tab| tab.id == id)
    }

    /// Stops the tasks of the watched tab and drops its frame.
    fn detach(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.send.send(Command::Stop).ok();
        for task in self.tasks.drain(..) {
            task.abort();
        }
        self.listener = None;
        if let Some(frame) = self.frame.take() {
            cx.drop_image(frame.image, Some(window));
        }
    }

    /// Watches `target`, a session's tab, or goes back to the list of
    /// sessions. Like a switch to another tab, it never hands control back
    /// by itself.
    fn leave_for(
        &mut self,
        target: Option<(String, Tab)>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let watched = target.as_ref().is_some_and(|(session, tab)| {
            *session == self.link.session && *tab == self.tab && self.ended.is_none()
        });
        if watched {
            return;
        }
        self.hand_back_offer = None;
        self.strip_notice = match (self.ended.is_some(), &self.pending, self.control.driving) {
            (false, Some(_), _) => Some("Wait for the current action, then choose Sessions again."),
            (false, None, true) => Some("Hand back control before you leave this tab."),
            _ => {
                self.detach(window, cx);
                let endpoint = self.link.endpoint.clone();
                let (tasks, svg) = (self.link.tasks.clone(), self.link.svg.clone());
                if let Some((session, tab)) = target {
                    let link = Link {
                        endpoint,
                        session,
                        tasks,
                        svg,
                    };
                    window.replace_root(cx, |window, cx| WatchWindow::new(link, tab, window, cx));
                } else {
                    let left = Some(self.link.session.clone());
                    window.replace_root(cx, |window, cx| {
                        HomeWindow::new(endpoint, tasks, svg, left, window, cx)
                    });
                }
                return;
            }
        };
        cx.notify();
    }

    /// Watches `tab` instead. Nothing of the old tab stays: not its frame,
    /// its dialog, popup, address edit, press or composition, and its tasks
    /// stop, so nothing more goes to it.
    fn switch_to(&mut self, tab: &StripTab, window: &mut Window, cx: &mut Context<Self>) {
        match strip::switch(
            &self.tab.0,
            &tab.id,
            self.control.driving,
            self.pending.is_some(),
            self.ended.is_some(),
        ) {
            strip::Switch::Stay => {
                self.clear_strip_notice();
                cx.notify();
                return;
            }
            strip::Switch::HandBackFirst => {
                self.strip_notice = Some("Hand back control before watching another tab.");
                self.hand_back_offer = Some(tab.clone());
                cx.notify();
                return;
            }
            strip::Switch::Wait => {
                self.strip_notice = Some("Wait for the current action, then choose the tab again.");
                cx.notify();
                return;
            }
            strip::Switch::To => {}
        }
        self.detach(window, cx);
        self.tab = Tab(tab.id.clone());
        self.ended = None;
        self.control = Control::default();
        self.pending = None;
        self.press = None;
        self.composer.cancel();
        self.composing_in.switch_tab();
        self.prompt = None;
        self.dialog_input = DialogInput::default();
        self.message_scroll = ScrollHandle::new();
        self.popup = None;
        self.last_popup = None;
        self.address_bar.reset();
        self.input_revision.set(0);
        self.copies_pending = 0;
        self.clear_strip_notice();
        self.after_hand_back = None;
        let place = self
            .tabs
            .iter()
            .flatten()
            .position(|other| other.id == tab.id);
        if let Some(place) = place {
            self.strip_scroll.scroll_to_item(place);
        }
        let connection = self.link.open(&self.tab);
        self.attach(connection, window, cx);
        self.focus.focus(window, cx);
        cx.notify();
    }

    fn at(&self, point: Point<Pixels>, clamp: bool) -> Option<[f64; 2]> {
        point_on_frame(
            point,
            self.page_bounds.get(),
            self.frame.as_ref()?.css,
            clamp,
        )
    }

    fn can_drive(&self) -> bool {
        self.control.driving
            && self.control.dialog.is_none()
            && self.pending.is_none()
            && self.ended.is_none()
    }

    /// Whether the person's input goes to the page.
    fn can_reach_page(&self) -> bool {
        self.can_drive() && !self.control.opening
    }

    fn can_answer(&self) -> bool {
        self.control.driving
            && self.control.dialog.is_some()
            && self.pending.is_none()
            && self.ended.is_none()
            && self.dialog_input.ready(Instant::now())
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
        let open = self.control.dialog.as_ref().expect("open dialog");
        let (id, kind) = (open.id, open.dialog.kind);
        let stroke = &event.keystroke;
        let modifiers = stroke.modifiers;
        let plain = !modifiers.alt && !modifiers.shift && !modifiers.platform;
        let allowed = self.can_answer();
        let allowed = self
            .dialog_input
            .key_down(&stroke.key, event.is_held, allowed);
        // Printable keys still go to the local input handler.
        match dialog_key(kind, &stroke.key, modifiers.control, plain) {
            Some(DialogKey::ScrollLine(lines)) => {
                self.scroll_message(DIALOG_LINE_HEIGHT * f32::from(lines), cx)
            }
            Some(DialogKey::ScrollPage(pages)) => {
                self.scroll_message(
                    self.message_scroll.bounds().size.height * f32::from(pages),
                    cx,
                );
            }
            _ if !allowed => {}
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
                        prompt.line.select_all();
                    } else {
                        prompt.line.edit(&stroke.key);
                    }
                    cx.notify();
                }
            }
            None if self.prompt.is_some() && stroke.key_char.is_some() => return,
            _ => {}
        }
        cx.stop_propagation();
    }

    fn scroll_message(&self, distance: Pixels, cx: &mut Context<Self>) {
        let scroll = &self.message_scroll;
        let offset = (scroll.offset().y - distance).clamp(-scroll.max_offset().y, px(0.));
        if offset != scroll.offset().y {
            scroll.set_offset(point(px(0.), offset));
            cx.notify();
        }
    }

    fn update_control(&mut self, control: Control, window: &Window) {
        let id = |state: &Control| state.dialog.as_ref().map(|open| open.id);
        let new_dialog = id(&self.control) != id(&control);
        let changed = self.control.driving != control.driving || new_dialog;
        self.dialog_input
            .track(id(&control).filter(|_| control.driving));
        if new_dialog {
            self.message_scroll = ScrollHandle::new();
        }
        if !control.driving {
            self.clear_strip_notice();
        }
        if !control.driving || changed {
            self.press = None;
            self.composer.cancel();
        }
        self.prompt = prompt_for(
            self.prompt.take(),
            control.dialog.as_ref(),
            control.driving && self.ended.is_none(),
        );
        if !control.driving || control.dialog.is_some() {
            self.address_bar.reset();
        } else if let Some(failure) = &control.load_failure
            && control.load_failure != self.control.load_failure
        {
            self.address_bar.failed(failure);
        }
        self.track_popup(&control, window);
        self.control = control;
    }

    fn input(&self, input: DriveInput) {
        // A release ends a press from before the load; the loop holds it.
        let release = matches!(input, DriveInput::Up { .. }) && self.can_drive();
        if self.can_reach_page() || release {
            if matches!(input, DriveInput::Down { .. } | DriveInput::Key { .. })
                && let Some(frame) = &self.frame
            {
                self.input_revision.set(frame.revision);
            }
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

    fn release(&mut self, position: Point<Pixels>) {
        if let Some(press) = self.press.take()
            && let Some([x, y]) = self.at(position, true)
        {
            self.input(DriveInput::Up {
                x,
                y,
                count: press.count,
            });
            // Not on the press: the page moves when the notice goes, and the
            // release would land elsewhere.
            self.address_bar.clear_error();
            self.clear_strip_notice();
        }
    }

    fn mouse_up(&mut self, event: &MouseUpEvent) {
        if event.button == MouseButton::Left {
            self.release(event.position);
        } else if let Some(press) = &mut self.press {
            // GPUI now reports no button, even if left is still held.
            press.other_button_released = true;
        }
    }

    /// An edit of the input method; `ends`: it commits or cancels the
    /// composition. It may come after the person moved to another field,
    /// where it does not belong.
    fn input_method(
        &mut self,
        edit: impl FnOnce(&mut Composer) -> Option<DriveInput>,
        ends: bool,
        cx: &mut Context<Self>,
    ) {
        let field = self.field();
        if self.composing_in.admits(field, ends) {
            self.compose(edit, cx);
            self.composing_in
                .composed(field, !self.composer.marked().is_empty());
        }
    }

    fn compose(
        &mut self,
        edit: impl FnOnce(&mut Composer) -> Option<DriveInput>,
        cx: &mut Context<Self>,
    ) {
        let line = if self.can_answer() {
            self.prompt.as_mut().map(|prompt| &mut prompt.line)
        } else if self.can_drive() {
            self.address_bar.edit_mut()
        } else {
            None
        };
        if let Some(line) = line {
            if let Some(DriveInput::Text { text }) = edit(&mut self.composer) {
                line.insert(&text);
            }
            cx.notify();
        } else if self.can_reach_page()
            && self.popup.is_none()
            && let Some(input) = edit(&mut self.composer)
        {
            self.input(input);
        }
    }

    /// The field typing goes to now: a page prompt, the address or the page.
    fn field(&self) -> Option<Field> {
        if self.can_answer() {
            let dialog = self.control.dialog.as_ref()?;
            self.prompt.as_ref().map(|_| Field::Prompt(dialog.id))
        } else if self.can_drive() {
            Some(match self.address_bar.edit() {
                Some(_) => Field::Address(self.address_bar.edits),
                None => Field::Page,
            })
        } else {
            None
        }
    }

    /// The window's own line of text being edited, which typing goes to.
    fn line(&self) -> Option<&LineEdit> {
        match &self.prompt {
            Some(prompt) => Some(&prompt.line),
            None => self.address_bar.edit(),
        }
    }

    /// One button per open tab, the watched one marked. The row keeps its
    /// height without tabs, so a list that arrives does not move the page
    /// under a press.
    fn strip_row(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let tabs = self.tabs.as_deref().unwrap_or_default();
        let gone = self.ended.is_some() && strip::is_gone(tabs, &self.tab.0);
        div()
            .id("strip")
            .h(px(30.))
            .flex_none()
            .px_3()
            .pb_1()
            .gap_1()
            .flex()
            .items_center()
            .overflow_x_scroll()
            .track_scroll(&self.strip_scroll)
            .children(tabs.iter().map(|tab| {
                let watched = tab.id == self.tab.0;
                let target = tab.clone();
                div()
                    .id(SharedString::from(tab.element_id()))
                    .flex_none()
                    .px_2()
                    .py_0p5()
                    .rounded_sm()
                    .text_sm()
                    .whitespace_nowrap()
                    .bg(rgb(if watched && !gone { 0x375d8c } else { 0x2f3d52 }))
                    .when(watched && !gone, |button| {
                        button.font_weight(gpui::FontWeight::SEMIBOLD)
                    })
                    .cursor_pointer()
                    .on_click(cx.listener(move |view, _, window, cx| {
                        view.switch_to(&target, window, cx);
                    }))
                    .child(tab.label.clone())
            }))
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
        let enabled = self.can_answer();
        let panel_width = (window.viewport_size().width - px(32.)).min(px(520.));
        let inset = px(8.);
        let prompt = self
            .prompt
            .as_ref()
            .map(|prompt| line_field(self, &prompt.line, panel_width - inset * 2., window, cx));
        let button = |label: &'static str, accept, cx: &mut Context<Self>| {
            div()
                .id((label, id))
                .px_3()
                .py_1()
                .rounded_sm()
                .bg(rgb(if accept { 0x375d8c } else { 0x465269 }))
                .when(enabled, |button| button.cursor_pointer())
                .when(!enabled, |button| button.opacity(0.5))
                .on_mouse_down(
                    MouseButton::Left,
                    cx.listener(move |view, _, _, _| {
                        let enabled = view.can_answer()
                            && view
                                .control
                                .dialog
                                .as_ref()
                                .is_some_and(|open| open.id == id);
                        view.dialog_input.press_button(accept, enabled);
                    }),
                )
                .on_click(cx.listener(move |view, _, _, cx| {
                    if view.dialog_input.take_button_press(accept) {
                        view.answer_dialog(id, accept, cx);
                    }
                }))
                .child(label)
        };
        let buttons = self.control.driving.then(|| {
            div()
                .flex()
                .flex_none()
                .gap_2()
                .justify_end()
                .children(dismiss.map(|label| button(label, false, cx)))
                .child(button(accept, true, cx))
        });
        let leave = kind == DialogKind::BeforeUnload;
        let origin =
            dialog_origin(&opened.dialog.message.origin).unwrap_or_else(|| "this page".into());
        let (message, truncated) = if leave {
            (String::new(), false)
        } else {
            dialog_message(&opened.dialog.message.text)
        };
        let scroll = self.message_scroll.clone();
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
                        .w(panel_width)
                        .max_h_full()
                        .p(inset)
                        .flex()
                        .flex_col()
                        .gap_1()
                        .bg(rgb(0x263346))
                        .text_color(rgb(0xf1f5f9))
                        .text_sm()
                        .line_height(DIALOG_LINE_HEIGHT)
                        .rounded_md()
                        .child(
                            div()
                                .flex_none()
                                .text_base()
                                .font_weight(gpui::FontWeight::SEMIBOLD)
                                .child(title),
                        )
                        .child(
                            div()
                                .flex()
                                .flex_shrink_0()
                                .gap_1()
                                .text_color(rgb(0xb9c9dd))
                                .child(div().flex_none().child(if leave {
                                    "Requested by"
                                } else {
                                    "Message from"
                                }))
                                .child(
                                    div()
                                        .min_w_0()
                                        .overflow_hidden()
                                        .whitespace_nowrap()
                                        .text_ellipsis_start()
                                        .child(origin),
                                ),
                        )
                        .children(leave.then(|| {
                            div()
                                .flex_none()
                                .child("Changes you made may not be saved.")
                        }))
                        .children((!message.is_empty()).then(|| {
                            div()
                                .relative()
                                .min_h_0()
                                .max_h(px(280.))
                                .flex()
                                .flex_col()
                                .bg(rgb(0x10151d))
                                .child(
                                    div()
                                        .id(("message", id))
                                        .min_h_0()
                                        .px(inset)
                                        .overflow_y_scroll()
                                        .track_scroll(&scroll)
                                        .restrict_scroll_to_axis()
                                        .whitespace_normal()
                                        .child(message),
                                )
                                .child(scrollbar(scroll))
                        }))
                        .children(
                            truncated.then(|| {
                                div().flex_none().child("The page message was shortened.")
                            }),
                        )
                        .children(
                            (!self.control.driving)
                                .then(|| div().flex_none().child("Take control to answer.")),
                        )
                        .children(prompt)
                        .children(buttons),
                ),
        )
    }
}

/// `line` as a field `width` wide, with what is being composed in it. Typing
/// reaches it while the person may change it.
fn line_field(
    view: &WatchWindow,
    line: &LineEdit,
    width: Pixels,
    window: &Window,
    cx: &mut Context<WatchWindow>,
) -> impl IntoElement + use<> {
    let inset = px(8.);
    let (before, selected, after) = line.parts();
    let all_selected = !selected.is_empty() && before.is_empty() && after.is_empty();
    let selection = if view.composer.marked().is_empty() {
        selected
    } else {
        view.composer.marked()
    };
    let before: String = before.chars().map(visible_char).collect();
    let selection: String = selection.chars().map(visible_char).collect();
    let after: String = after.chars().map(visible_char).collect();
    let style = window.text_style();
    let font_size = style.font_size.to_pixels(window.rem_size());
    let text_width = |text: &str| {
        window
            .text_system()
            .layout_line(text, font_size, &[style.to_run(text.len())], None)
            .width
    };
    let caret_width = px(1.);
    let caret = text_width(&before) + text_width(&selection) + caret_width;
    // A line selected whole shows its start, any other its caret.
    let shift = if all_selected {
        px(0.)
    } else {
        (caret - (width - inset * 2. - px(2.))).max(px(0.))
    };
    let view = cx.entity();
    div()
        .relative()
        .flex()
        .flex_none()
        .items_center()
        .px(inset)
        .h(px(30.))
        .border_1()
        .border_color(rgb(0x7196c2))
        .rounded_sm()
        .cursor(CursorStyle::IBeam)
        .child(
            div().w_full().min_w_0().overflow_hidden().child(
                div()
                    .relative()
                    .left(-shift)
                    .flex()
                    .items_center()
                    .text_size(font_size)
                    .whitespace_nowrap()
                    .child(div().flex_none().child(before))
                    .child(div().flex_none().bg(rgb(0x375d8c)).child(selection))
                    .child(
                        div()
                            .w(caret_width)
                            .h(px(16.))
                            .flex_none()
                            .bg(rgb(0xf1f5f9)),
                    )
                    .child(div().flex_none().child(after)),
            ),
        )
        .child(
            canvas(
                |_, _, _| {},
                move |bounds, (), window, cx| {
                    let state = view.read(cx);
                    if state.can_answer() || state.can_drive() {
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
}

fn scrollbar(scroll: ScrollHandle) -> impl IntoElement {
    canvas(
        |_, _, _| {},
        move |bounds, (), window, _| {
            let max = scroll.max_offset().y;
            let height = bounds.size.height;
            if max > px(0.) && height > px(0.) {
                let thumb = (height * (height / (height + max))).clamp(px(12.).min(height), height);
                let y = bounds.top() + (height - thumb) * (-scroll.offset().y / max);
                let thumb = Bounds::new(point(bounds.left(), y), size(bounds.size.width, thumb));
                window.paint_quad(fill(thumb, rgb(0x9bb7d5)));
            }
        },
    )
    .absolute()
    .top_0()
    .right(px(2.))
    .h_full()
    .w(px(4.))
}

impl EntityInputHandler for WatchWindow {
    fn text_for_range(
        &mut self,
        range: Range<usize>,
        adjusted_range: &mut Option<Range<usize>>,
        _window: &mut Window,
        _cx: &mut Context<Self>,
    ) -> Option<String> {
        if let Some(line) = self.line() {
            let (before, selected, after) = line.parts();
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
        let range = match self.line() {
            Some(line) if self.composer.marked().is_empty() => line.selection_utf16(),
            Some(line) => {
                let start = line.selection_utf16().start;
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
        // GPUI passes on the end of a composition only while there is a mark.
        // One left behind in another field has none, but its end must arrive,
        // or the next composition would count as that one.
        (!self.composer.marked().is_empty() || self.composing_in.left_behind(self.field())).then(
            || {
                let start = self.line().map_or(0, |line| line.selection_utf16().start);
                start..start + self.marked_len()
            },
        )
    }

    fn unmark_text(&mut self, _window: &mut Window, cx: &mut Context<Self>) {
        self.input_method(Composer::unmark, true, cx);
    }

    fn replace_text_in_range(
        &mut self,
        _range: Option<Range<usize>>,
        text: &str,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.input_method(|composer| composer.commit(text), true, cx);
    }

    fn replace_and_mark_text_in_range(
        &mut self,
        _range: Option<Range<usize>>,
        text: &str,
        selection: Option<Range<usize>>,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let ends = text.is_empty();
        self.input_method(|composer| composer.mark(text, selection), ends, cx);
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
        if !ended && let Some(deadline) = self.dialog_input.show(Instant::now()) {
            let timer = cx
                .background_executor()
                .timer(deadline.saturating_duration_since(Instant::now()));
            cx.spawn_in(window, async move |view, window| {
                timer.await;
                let _ = view.update_in(window, |_, _, cx| cx.notify());
            })
            .detach();
        }
        let live = (self.frame.is_some() || self.control.dialog.is_some()) && !ended;
        let status = match &self.pending {
            _ if ended => "Watch ended",
            _ if !live => "Connecting…",
            Some(Pending::Answer) => "Answering the page dialog…",
            Some(Pending::HandBack) => "Handing back…",
            Some(Pending::TakeControl) => "Taking control…",
            None if self.control.opening => "Opening the page…",
            None if driving => "Human control",
            None => "Agent control",
        };
        let tabs = self.tabs.as_deref().unwrap_or_default();
        let notice = self
            .ended
            .as_deref()
            .map(|message| strip::ended_notice(tabs, &self.tab.0, message))
            .or(self.control.error.as_deref())
            .or(self.address_bar.error())
            .or(self.strip_notice)
            .or(matches!(self.pending, Some(Pending::TakeControl))
                .then_some("Waiting for the agent's current action to finish."))
            .or(
                (self.control.right_click_notice && !self.control.right_click)
                    .then_some("Update the browser service to enable right-click."),
            );
        let offer = self
            .hand_back_offer
            .as_ref()
            .filter(|_| driving && !ended && self.pending.is_none());
        let view = cx.entity();
        let enabled = live && self.pending.is_none();
        let toolbar_row = div()
            .h(BAR)
            .flex_none()
            .px_3()
            .gap_3()
            .flex()
            .items_center()
            .child(
                div()
                    .id("sessions")
                    .flex_none()
                    .px_3()
                    .py_1()
                    .rounded_sm()
                    .bg(rgb(0x465269))
                    .cursor_pointer()
                    .on_click(cx.listener(|view, _, window, cx| {
                        view.leave_for(None, window, cx);
                    }))
                    .child("Sessions"),
            )
            .children((!ended).then(|| {
                div()
                    .id("control")
                    .flex_none()
                    .px_3()
                    .py_1()
                    .rounded_sm()
                    .bg(rgb(if enabled { 0x375d8c } else { 0x465269 }))
                    .when(enabled, |button| {
                        button
                            .cursor_pointer()
                            .on_click(cx.listener(|view, _, window, cx| {
                                view.change_control(window, cx);
                            }))
                    })
                    .child(label)
            }))
            .child(
                div()
                    .min_w_0()
                    .flex_1()
                    .truncate()
                    .text_sm()
                    .line_height(px(16.))
                    .child(status),
            )
            .child(
                div()
                    .max_w(px(130.))
                    .truncate()
                    .text_sm()
                    .child(format!("Tab {}", self.tab.0)),
            );
        let toolbar = div()
            .flex()
            .flex_col()
            .flex_none()
            .bg(rgb(0x263346))
            .text_color(rgb(0xf1f5f9))
            .child(toolbar_row)
            .child(self.strip_row(cx))
            .child(self.address_row(window, cx))
            .children(notice.map(|message| {
                div()
                    .id("notice")
                    .max_h(px(54.))
                    .overflow_y_scroll()
                    .px_3()
                    .pb_2()
                    .text_sm()
                    .line_height(px(18.))
                    .whitespace_normal()
                    .child(message.to_owned())
            }))
            .children(offer.map(|tab| {
                let target = tab.id.clone();
                div().px_3().pb_2().flex().child(
                    div()
                        .id("hand-back-and-watch")
                        .min_w_0()
                        .truncate()
                        .px_2()
                        .py_0p5()
                        .rounded_sm()
                        .text_sm()
                        .bg(rgb(0x375d8c))
                        .cursor_pointer()
                        .on_click(cx.listener(move |view, _, window, cx| {
                            // Control can end between the press and this
                            // click, which would then take it.
                            if view.control.driving {
                                view.after_hand_back = Some(target.clone());
                                view.change_control(window, cx);
                            }
                        }))
                        .child(format!("Hand back and watch {}", tab.label)),
                )
            }));
        div()
            .size_full()
            .flex()
            .flex_col()
            .bg(rgb(0x10151d))
            .track_focus(&self.focus)
            .on_key_up(cx.listener(|view, event: &gpui::KeyUpEvent, _, _| {
                view.dialog_input.key_up(&event.keystroke.key);
            }))
            .on_key_down(cx.listener(|view, event: &gpui::KeyDownEvent, window, cx| {
                if let Some(forward) = strip::shortcut(&event.keystroke) {
                    cx.stop_propagation();
                    let tabs = view.tabs.as_deref().unwrap_or_default();
                    // A notice moves the page, so not under a press in it.
                    if !event.is_held
                        && view.press.is_none()
                        && let Some(tab) = strip::neighbor(tabs, &view.tab.0, forward).cloned()
                    {
                        view.switch_to(&tab, window, cx);
                    }
                    return;
                }
                if view.control.dialog.is_some() {
                    view.dialog_key_down(event, cx);
                    return;
                }
                if view.popup.is_some() {
                    view.popup_key_down(event, cx);
                    return;
                }
                if view.can_drive()
                    && let Some(shortcut) = address::shortcut(&event.keystroke)
                {
                    cx.stop_propagation();
                    match shortcut {
                        _ if event.is_held => {}
                        Shortcut::EditAddress => view.edit_address(cx),
                        Shortcut::Go(input) => view.go(input, cx),
                    }
                    return;
                }
                if view.address_bar.edit().is_some() {
                    view.address_key_down(event, cx);
                    return;
                }
                if view
                    .dialog_input
                    .blocks_page_key(&event.keystroke.key, event.is_held)
                {
                    cx.stop_propagation();
                    return;
                }
                if view.control.opening && event.keystroke.key == "escape" {
                    view.stop_loading();
                    cx.stop_propagation();
                    return;
                }
                if !view.can_reach_page() {
                    return;
                }
                // Windows reports AltGr as Ctrl and Alt, so its characters
                // look like chords.
                if event.prefer_character_input {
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
                            if view.can_reach_page()
                                && let Some([x, y]) = view.at(event.position, false)
                            {
                                view.stop_editing_address(cx);
                                let count = event.click_count.clamp(1, 2) as u8;
                                view.press = Some(LeftPress {
                                    count,
                                    other_button_released: false,
                                });
                                view.focus.focus(window, cx);
                                view.input(DriveInput::Down { x, y, count });
                            }
                        }),
                    )
                    .on_mouse_down(
                        MouseButton::Right,
                        cx.listener(|view, event: &gpui::MouseDownEvent, window, cx| {
                            if view.can_reach_page()
                                && view.press.is_none()
                                && let Some([x, y]) = view.at(event.position, false)
                            {
                                view.stop_editing_address(cx);
                                view.focus.focus(window, cx);
                                view.input(DriveInput::RightClick { x, y });
                            }
                        }),
                    )
                    .on_mouse_move(cx.listener(|view, event: &MouseMoveEvent, _, _| {
                        if view.press.is_none()
                            && let Some([x, y]) = view.at(event.position, false)
                        {
                            view.input(DriveInput::Move {
                                x,
                                y,
                                pressed: false,
                            });
                        }
                    }))
                    .on_scroll(cx.listener(|view, event: &gpui::ScrollEvent, _, _| {
                        if let Some([x, y]) = view.at(event.position, false) {
                            let css = view.frame.as_ref().map_or([0.; 2], |frame| frame.css);
                            let [delta_x, delta_y] = wheel_delta(event.delta, css);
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
                                state.page_bounds.set(bounds);
                                if state.can_reach_page()
                                    && state.popup.is_none()
                                    && state.address_bar.edit().is_none()
                                {
                                    window.handle_input(
                                        &state.focus,
                                        ElementInputHandler::new(bounds, view.clone()),
                                        cx,
                                    );
                                }
                                let mouse_up = view.clone();
                                window.on_mouse_event(move |event: &MouseUpEvent, phase, _, cx| {
                                    if phase == DispatchPhase::Capture
                                        && mouse_up.read(cx).press.is_some()
                                    {
                                        mouse_up.update(cx, |state, _| state.mouse_up(event));
                                    }
                                });
                                let exit = view.clone();
                                window.on_mouse_event(move |_: &MouseExitEvent, phase, _, cx| {
                                    if phase == DispatchPhase::Capture {
                                        exit.update(cx, |state, _| {
                                            if let Some(press) = &mut state.press {
                                                // On reentry a buttonless move can signal a missed left release.
                                                press.other_button_released = false;
                                            }
                                        });
                                    }
                                });
                                window.on_mouse_event(
                                    move |event: &MouseMoveEvent, phase, _, cx| {
                                        if phase != DispatchPhase::Capture {
                                            return;
                                        }
                                        let state = view.read(cx);
                                        let Some(press) = &state.press else {
                                            return;
                                        };
                                        if press.lost(event.pressed_button) {
                                            view.update(cx, |state, _| {
                                                state.release(event.position)
                                            });
                                        } else if let Some([x, y]) = state.at(event.position, true)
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
                    .children(self.popup_panel(cx))
                    .children(self.dialog_panel(window, cx)),
            )
    }
}

fn point_on_frame(
    position: Point<Pixels>,
    bounds: Bounds<Pixels>,
    css: [f64; 2],
    clamp: bool,
) -> Option<[f64; 2]> {
    let view = [f64::from(bounds.size.width), f64::from(bounds.size.height)];
    if view[0] <= 0. || view[1] <= 0. {
        return None;
    }
    let local = position - bounds.origin;
    let local = [f64::from(local.x), f64::from(local.y)];
    if clamp {
        page_point_clamped(local, view, css)
    } else {
        page_point(local, view, css)
    }
}

/// How far a turn of the wheel scrolls a page of the size `css`. Windows can
/// be set to scroll a screen at a time, which arrives as billions of lines.
fn wheel_delta(delta: ScrollDelta, css: [f64; 2]) -> [f64; 2] {
    match delta {
        ScrollDelta::Pixels(delta) => [-f64::from(delta.x), -f64::from(delta.y)],
        ScrollDelta::Lines(delta) => [
            (-f64::from(delta.x) * 40.).clamp(-css[0], css[0]),
            (-f64::from(delta.y) * 40.).clamp(-css[1], css[1]),
        ],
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
    // Let the system hand printable keys to the input handler, including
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

    #[test]
    fn notice_moves_the_drawn_frame_and_its_pointer_coordinates_together() {
        let viewport = size(px(420.), px(260.));
        let css = [800., 400.];
        let frame_bounds = |toolbar_height| {
            Bounds::new(
                point(px(0.), toolbar_height),
                size(viewport.width, viewport.height - toolbar_height),
            )
        };
        let normal = frame_bounds(BAR);
        let with_notice = frame_bounds(BAR + px(36.));
        let center = point(px(210.), px(169.));
        assert_eq!(
            point_on_frame(center, with_notice, css, false),
            Some([400., 200.])
        );
        assert_ne!(
            point_on_frame(center, normal, css, false),
            Some([400., 200.])
        );
        let notice = point(px(210.), BAR + px(10.));
        assert!(point_on_frame(notice, with_notice, css, false).is_none());
        assert_eq!(
            point_on_frame(notice, with_notice, css, true),
            Some([400., 0.])
        );
    }

    #[test]
    fn a_wheel_set_to_a_screen_at_a_time_scrolls_one_page() {
        let css = [1280., 720.];
        let lines = |y| ScrollDelta::Lines(point(0., y));
        assert_eq!(wheel_delta(lines(-3.), css), [0., 120.]);
        assert_eq!(wheel_delta(lines(-(u32::MAX as f32)), css), [0., 720.]);
        assert_eq!(wheel_delta(lines(u32::MAX as f32), css), [0., -720.]);
        let pixels = ScrollDelta::Pixels(point(px(0.), px(-900.)));
        assert_eq!(wheel_delta(pixels, css), [0., 900.]);
    }

    #[test]
    fn keys_send_page_chords_and_leave_text_to_the_input_handler() {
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
    fn a_secondary_release_only_makes_buttonless_moves_ambiguous_until_exit() {
        let mut press = LeftPress {
            count: 1,
            other_button_released: false,
        };
        assert!(!press.lost(Some(MouseButton::Left)));
        assert!(!press.lost(Some(MouseButton::Right)));
        assert!(press.lost(None));

        press.other_button_released = true;
        assert!(!press.lost(None));
        press.other_button_released = false;
        assert!(press.lost(None));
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
}
