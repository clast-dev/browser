//! The window on Linux and Windows: the agents' sessions, and one watched
//! Chromium or Firefox tab. Only its start and the item in the desktop's
//! status area differ between the two.

use std::{
    borrow::Cow,
    cell::{Cell, RefCell},
    ops::Range,
    path::{Path, PathBuf},
    rc::Rc,
    sync::{Arc, Mutex, MutexGuard, PoisonError},
    time::{Duration, Instant},
};

use clast_browser_sdk::{
    AnyEndpoint, Client, DRIVE_KEYS, DialogKind, DriveInput, Endpoint, Error, ErrorCode,
    FrameFormat, Press, RemoteEndpoint, RemoteFailure, Tab,
};
use gpui::{
    AnyView, App, Bounds, BoxShadow, ClipboardItem, Context, CursorStyle, DispatchPhase, Div,
    Edges, ElementInputHandler, Entity, EntityInputHandler, FocusHandle, Image, ImageFormat, Img,
    Keystroke, Modifiers, MouseButton, MouseExitEvent, MouseMoveEvent, MouseUpEvent, ObjectFit,
    Pixels, Point, RenderImage, ScrollDelta, ScrollHandle, SharedString, Size, Stateful,
    Subscription, SvgRenderer, Task, UTF16Selection, Window, WindowBounds, WindowDecorations,
    WindowOptions, canvas, div, img, point, prelude::*, px, relative, rgb, size,
};
use gpui_component::{
    Disableable as _, Icon, Root, Sizable as _,
    button::{Button, ButtonVariants as _},
    tooltip::Tooltip,
    window_paddings,
};
use gpui_kit_assets::IconName;
use tokio::sync::{mpsc, watch};
use tokio::time::timeout;

mod address;
mod agent_files;
mod background;
mod files;
mod history;
mod home;
mod notes;
mod own;
mod own_window;
mod popup;
#[cfg(all(test, target_os = "linux"))]
mod servers_tests;
mod settings;
mod strip;
mod suggestions;
mod usage;

use address::{AddressBar, Shortcut};
use agent_files::asks_mark;
use background::Background;
use files::Files;
use home::{HomeWindow, Selected};
use notes::Notes;
use own::OwnDriver;
use strip::StripTab;

use clast_browser_kit::tab_control::sdk::{DialogDriver, Watched};
use clast_browser_kit::tab_control::{self, Command, CopyDone, State as Control, Step, Update};

use crate::instance::{Claim, Request, claim};
use crate::recording::{self, Source};
use crate::sessions::{SessionKey, canonical};
use crate::ui::recording::{RecordingFailed, RecordingView};
use crate::ui::servers::{Chosen, ServerId, ServerTab, Servers, app_servers};
use crate::ui::settings::agents::agent_apps;
use crate::ui::{self, RAW_KEYS, ShellAssets, scrollbar, theme};
use crate::watched_input::dialogs::{
    DialogInput, DialogKey, LineEdit, Prompt, dialog_key, dialog_labels, dialog_message,
    dialog_origin, prompt_for,
};
use crate::watched_input::{
    Composer, Composition, Field, PageCursor, page_point, page_point_clamped, visible_char,
};
use crate::watched_notes::PICK_WAIT;

const BAR: f32 = 42.;
const DIALOG_LINE_HEIGHT: f32 = 20.;
/// The height a prompt needs with one line of its message in view, and what
/// the note under a shortened message adds.
const DIALOG_ROOM: f32 = 150.;
const SHORTENED_ROOM: f32 = 24.;

/// The rem this window's own views are laid out for. The component library's
/// root sets the smaller one of the shared screens before each frame.
const REM: f32 = 16.;

/// A toolbar narrower than this moves together and leaves out the tab's id.
const COMPACT_BELOW: f32 = 480.;
/// And one narrower than this shows who has control as an icon.
const ICON_BELOW: f32 = 380.;
/// And the narrowest has an arrow for Sessions.
const ARROW_BELOW: f32 = 320.;

/// How long a window keeps its size before the page of an own tab follows.
const RESIZED_AFTER: Duration = Duration::from_millis(150);

/// They take control and hand it back.
const CONTROL_KEYS: &str = "Ctrl+Alt+H";

/// Leaving the watched tab drops its window view, and the clip with it.
const UNSAVED_CLIP: &str = "Save or discard the recording before you leave this tab.";

/// This many frames in a row that do not decode end the watch.
const MAX_BAD_FRAMES: usize = 10;
/// How long an exit waits for what gives the notes' grants back, which can be
/// waiting for a pick itself.
const EXIT_WAIT: Duration = PICK_WAIT.saturating_add(Duration::from_secs(1));

pub fn run() -> Result<(), Box<dyn std::error::Error>> {
    let mut args = std::env::args().skip(1);
    let watched = match (args.next(), args.next(), args.next()) {
        (None, ..) => None,
        (Some(session), Some(tab), None) => Some((session, Tab(canonical(&tab)))),
        _ => return Err("Usage: clast-browser-shell [SESSION TAB]".into()),
    };
    #[cfg(target_os = "linux")]
    if std::env::var_os("WAYLAND_DISPLAY").is_none() {
        return Err("Clast Browser's window requires a native Wayland session.".into());
    }

    let endpoint = Endpoint::from_env()?;
    // The service of a socket given alone can have its settings, and with
    // them `sessions.update_agents`, in another state directory.
    let given = |name| std::env::var_os(name).is_some_and(|value| !value.is_empty());
    let elsewhere = given("CLAST_BROWSER_SOCKET") && !given("CLAST_BROWSER_STATE_DIR");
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
    app.with_assets(ShellAssets).run(move |cx| {
        ui::init(cx);
        let state_dir = endpoint.state_dir.as_deref();
        theme::set_interface_size(state_dir.map_or(100, crate::interface_size), cx);
        history::bind_keys(cx);
        cx.set_app_identity("clast-browser", "Clast Browser");
        let svg = cx.svg_renderer();
        let options = window_options(cx);
        let opened = match watched {
            Some((session, tab)) => {
                let link = Link {
                    home: endpoint,
                    server: None,
                    session,
                    created_ms: None,
                    own: None,
                    tasks,
                    svg,
                };
                cx.open_window(options, move |window, cx| {
                    rooted(window, cx, |window, cx| {
                        WatchWindow::new(link, tab, window, cx)
                    })
                })
                .map(drop)
            }
            None => {
                let home = (endpoint.clone(), tasks.clone(), svg.clone());
                cx.open_window(options, move |window, cx| {
                    let (endpoint, tasks, svg) = home;
                    rooted(window, cx, |window, cx| {
                        HomeWindow::new(endpoint, tasks, svg, None, window, cx)
                    })
                })
                .map(|window| {
                    tasks.spawn(own::end_leftover(endpoint.clone()));
                    if cfg!(target_os = "linux") && !elsewhere {
                        agent_apps(cx).update(cx, |apps, cx| {
                            apps.start(endpoint.state_dir.as_deref(), None, cx);
                        });
                    }
                    if let Some(launches) = launches {
                        let servers = app_servers(endpoint.state_dir.clone(), tasks.clone(), cx);
                        let background = Background {
                            endpoint,
                            tasks,
                            svg,
                            window: window.into(),
                            requests: Vec::new(),
                            servers,
                            waiting: None,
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
    // The runtime takes its tasks along. A worker still gives back its grant.
    runtime.block_on(async {
        let done = async { tokio::join!(notes::workers_done(), own::workers_done()) };
        let _ = timeout(EXIT_WAIT, done).await;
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

/// A view in the root the shared components need.
fn rooted<V: Render>(
    window: &mut Window,
    cx: &mut App,
    build: impl FnOnce(&mut Window, &mut Context<V>) -> V,
) -> Entity<Root> {
    let view = cx.new(|cx| build(window, cx));
    cx.new(|cx| Root::new(view, window, cx))
}

/// Shows another view in the window.
fn replace_view<V: Render>(
    window: &mut Window,
    cx: &mut App,
    build: impl FnOnce(&mut Window, &mut Context<V>) -> V,
) {
    window.replace_root(cx, |window, cx| {
        let view = cx.new(|cx| build(window, cx));
        Root::new(view, window, cx)
    });
}

/// The view `root` shows, if it is a `V`.
fn shown<V: Render>(root: AnyView, cx: &App) -> Option<Entity<V>> {
    let root = root.downcast::<Root>().ok()?;
    root.read(cx).view().clone().downcast().ok()
}

/// The room inside the frame.
fn content_size(window: &Window) -> Size<Pixels> {
    let (frame, window) = (ui::frame(window), window.viewport_size());
    size(
        window.width - frame.left - frame.right,
        window.height - frame.top - frame.bottom,
    )
}

/// The width inside the frame.
fn content_width(window: &Window) -> Pixels {
    content_size(window).width
}

/// Whether a left press at `at` resizes the window: the root's band for that
/// reaches a little over the content, which gets the press first. The band
/// starts at the root's `padding`, outside its border.
fn on_resize_band(padding: Edges<Pixels>, window: Size<Pixels>, at: Point<Pixels>) -> bool {
    const BAND: Pixels = px(4.);
    [
        (padding.left, at.x),
        (padding.right, window.width - at.x),
        (padding.top, at.y),
        (padding.bottom, window.height - at.y),
    ]
    .into_iter()
    .any(|(side, distance)| side > px(0.) && distance <= side + BAND)
}

/// What reaches the tabs of one session.
struct Link {
    /// This computer's service, which the list of sessions goes back to
    /// wherever the session is. [`Link::here`] and [`Link::service`] are for
    /// what is done with the session.
    home: Endpoint,
    /// The server the session is on, if it is not on this computer. Its id
    /// and those of its tabs can be those of other ones here.
    server: Option<OnServer>,
    session: String,
    /// When the session was made, once known: the list marks it when the
    /// person comes back.
    created_ms: Option<u64>,
    /// The person's own tabs: the endpoint acts for them in the session, and
    /// no agent has these.
    own: Option<own::Unsent>,
    tasks: tokio::runtime::Handle,
    svg: SvgRenderer,
}

/// What an alert opens.
enum Target {
    Tab(Box<Link>, Tab),
    /// The list of sessions with this marked, for a request whose tab cannot
    /// be watched from here.
    Server(Chosen),
}

/// The server of a watched session.
struct OnServer {
    id: ServerId,
    name: String,
    /// To that very session: a restarted service gives the id to another.
    endpoint: RemoteEndpoint,
    /// The list it is in.
    servers: Entity<Servers>,
}

/// Where the toolbar's notice comes from.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Notice {
    Control,
    Address,
    Strip,
    Recording,
    Notes,
    RightClick,
    MiddleClick,
    Ended,
    /// It goes by itself once the person has control.
    Waiting,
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
    /// The tab of an agent on a server. For it the window only looks and
    /// helps: it is no host there.
    fn on_server(
        on: &ServerTab,
        servers: Entity<Servers>,
        home: Endpoint,
        tasks: tokio::runtime::Handle,
        svg: SvgRenderer,
    ) -> Self {
        Self {
            home,
            server: Some(OnServer {
                id: on.server,
                name: on.name.clone(),
                endpoint: on.endpoint.clone(),
                servers,
            }),
            session: on.session.id.clone(),
            created_ms: Some(on.session.created_ms),
            own: None,
            tasks,
            svg,
        }
    }

    fn same_session(&self, other: &Self) -> bool {
        let server = |link: &Self| link.server.as_ref().map(|on| on.id);
        // On this computer the time may not be known yet.
        let known = self.created_ms.zip(other.created_ms);
        server(self) == server(other)
            && self.session == other.session
            && known.is_none_or(|(one, other)| one == other)
    }

    /// The service that has the session.
    fn service(&self) -> AnyEndpoint {
        match &self.server {
            Some(on) => on.endpoint.clone().into(),
            None => self.home.clone().into(),
        }
    }

    /// The same if it is this computer's. Notes, recordings, settings and
    /// the person's own tabs work with no other.
    fn here(&self) -> Option<&Endpoint> {
        self.server.is_none().then_some(&self.home)
    }

    /// The session in the list the person comes back to.
    fn left(&self) -> Option<Selected> {
        let session = SessionKey {
            id: self.session.clone(),
            created_ms: self.created_ms?,
        };
        Some(match &self.server {
            Some(on) => Selected::There(Chosen {
                server: on.id,
                session: Some(session),
            }),
            None => Selected::Here(session),
        })
    }

    fn open(&self, tab: &Tab) -> Connection {
        let (frames, frame_updates) = watch::channel(Feed::Waiting);
        let (control, control_updates) = watch::channel(Control::default());
        let (send, receive) = mpsc::unbounded_channel();
        let (copied, copies) = mpsc::unbounded_channel();
        let session = self.session.clone();
        let window = Controls {
            state: Mutex::default(),
            updates: control,
            copied,
        };
        // Dropped with its task, the driver's connection hands the tab back.
        let drives = match self.own.clone() {
            Some(unsent) => self.tasks.spawn(drive(
                OwnDriver::new(self.home.clone(), session, tab.clone(), unsent),
                receive,
                window,
            )),
            None => self.tasks.spawn(drive(
                DialogDriver::new(self.service(), session, tab.clone()),
                receive,
                window,
            )),
        };
        let tasks = vec![
            self.tasks.spawn(read_frames(
                self.service(),
                self.session.clone(),
                tab.clone(),
                self.svg.clone(),
                frames,
                drives.abort_handle(),
            )),
            drives,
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
    endpoint: AnyEndpoint,
    session: String,
    updates: watch::Sender<Option<Vec<StripTab>>>,
) {
    let mut client = None;
    let mut wait = Duration::ZERO;
    let mut refused = false;
    // Signing in to a server takes longer. It has limits of its own.
    let within = match endpoint {
        AnyEndpoint::Local(_) => Duration::from_secs(3),
        AnyEndpoint::Remote(_) => Duration::MAX,
    };
    loop {
        tokio::select! {
            () = updates.closed() => return,
            () = tokio::time::sleep(wait) => {}
        }
        // Another look would ask the person to sign in again. A tab they choose
        // does that.
        if refused && matches!(&endpoint, AnyEndpoint::Remote(server) if !server.is_connected()) {
            continue;
        }
        let list = timeout(within, async {
            let client = match &mut client {
                Some(client) => client,
                None => client.insert(match &endpoint {
                    AnyEndpoint::Local(endpoint) => endpoint.driver().await?,
                    AnyEndpoint::Remote(server) => server.for_person().await?,
                }),
            };
            client.browser().session_tabs(&session).await
        });
        let listed = tokio::select! {
            () = updates.closed() => return,
            listed = list => listed,
        };
        wait = strip::next_poll(wait, matches!(listed, Ok(Ok(_))));
        refused = matches!(
            listed,
            Ok(Err(Error::Remote {
                reason: RemoteFailure::SignIn,
                ..
            }))
        );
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

/// Reads the tab's pictures. After the last one nothing of the person's
/// reaches the tab: `driver` ends before the window even hears of it.
async fn read_frames(
    endpoint: AnyEndpoint,
    session: String,
    tab: Tab,
    svg: SvgRenderer,
    updates: watch::Sender<Feed>,
    driver: tokio::task::AbortHandle,
) {
    let mut watch = Watched::new(endpoint, session, tab).waiting_for_dialogs();
    let mut bad = 0;
    let message = loop {
        let frame = match watch.shot().await {
            Ok(frame) => frame,
            Err(message) => break message,
        };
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
                    return;
                }
            }
            Err(error) => {
                bad += 1;
                if bad == MAX_BAD_FRAMES {
                    break format!("Watching stopped: {error}");
                }
            }
        }
    };
    driver.abort();
    updates.send(Feed::Ended(message)).ok();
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

/// The drive task's side of the window, for [`tab_control::drive`]: it
/// keeps the [`Control`] the window draws from and hands it the copied
/// text, which only the window's thread may put on the clipboard.
struct Controls {
    state: Mutex<(Control, Option<String>)>,
    updates: watch::Sender<Control>,
    copied: mpsc::UnboundedSender<Option<String>>,
}

impl Controls {
    /// The state, and the text of the last copy for a paste queued
    /// behind it.
    fn state(&self) -> MutexGuard<'_, (Control, Option<String>)> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

impl tab_control::Window for Controls {
    async fn update(&self, update: Update) -> bool {
        self.state().0.apply(&update);
        !self.updates.is_closed()
    }

    fn copied(&self, text: &str, after_copy: bool) {
        let last_copy = &mut self.state().1;
        *last_copy = copied_text(last_copy.take(), after_copy, text);
        self.copied
            .send((!text.is_empty()).then(|| text.to_owned()))
            .ok();
    }

    fn paste_text(&self, held: Option<String>, after_copy: bool) -> Option<String> {
        paste_text(held, after_copy, self.state().1.as_deref())
    }

    fn holds_popups(&self) -> bool {
        true
    }

    fn settled(&self, step: Step, driving: bool) {
        let mut state = self.state();
        state.0.settle(step, driving);
        if !driving {
            state.1 = None;
        }
        self.updates.send_if_modified(|shown| {
            let changed = *shown != state.0;
            if changed {
                *shown = state.0.clone();
            }
            changed
        });
    }
}

async fn drive(
    mut driver: impl tab_control::Drive,
    mut commands: mpsc::UnboundedReceiver<Command>,
    window: Controls,
) {
    tab_control::drive(&mut driver, &window, &mut commands).await;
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
    /// The middle button went down on the page and is not up yet.
    middle_down: bool,
    composer: Composer,
    composing_in: Composition,
    /// The last key only started or went on with a sequence, such as that of
    /// the Compose key, which types something at its end.
    in_sequence: bool,
    prompt: Option<Prompt>,
    dialog_input: DialogInput,
    /// Scrolls a dialog's message, or the whole dialog in a low page area.
    message_scroll: ScrollHandle,
    /// The open dialog scrolls as a whole, as last drawn.
    dialog_scrolls: Cell<bool>,
    popup: Option<popup::OpenPanel>,
    /// The popup shown last, which never opens again.
    last_popup: Option<u64>,
    address_bar: AddressBar,
    /// Where the person's `search.engine` is set, also for a tab on a server.
    state_dir: Option<PathBuf>,
    /// The document the last press or key was for, and a popup it opens.
    input_revision: Cell<u64>,
    page_bounds: Cell<Bounds<Pixels>>,
    copies_pending: usize,
    /// Why the last choice in the tab strip did nothing.
    strip_notice: Option<&'static str>,
    /// The tab that choice was for, when handing back would let it through.
    hand_back_offer: Option<StripTab>,
    /// The person closed the notice of `control.error`.
    error_closed: bool,
    /// The person closed the notice that there is no right-click.
    right_click_closed: bool,
    /// The person clicked the middle button in a tab that takes none.
    middle_click_notice: bool,
    /// The person closed the notice of `ended`.
    ended_closed: bool,
    /// The tab to watch once the hand back on its way succeeded.
    after_hand_back: Option<String>,
    strip_scroll: ScrollHandle,
    /// The next drawing scrolls the strip to the watched tab.
    reveal_watched: bool,
    /// The window's width when it was last drawn.
    drawn_width: Pixels,
    recording: Entity<RecordingView>,
    /// Why there is no recording.
    recording_error: Option<String>,
    /// Where the person clicked to pick the element, until they have control.
    pick_at: Option<[f64; 2]>,
    /// The session's browser is Chromium on this computer: it can record an
    /// element, and its tabs take notes.
    chromium: bool,
    notes: Notes,
    /// What agents' tabs want to save and to read: those of the watched
    /// session, if it is on this computer, and then what is left of others.
    files: Vec<Entity<Files>>,
    files_events: Vec<Subscription>,
    _recording_events: [Subscription; 2],
    send: mpsc::UnboundedSender<Command>,
    /// The watch and drive tasks of `tab`.
    tasks: Vec<tokio::task::JoinHandle<()>>,
    /// Feeds `tab`'s updates in. Dropping it stops them.
    listener: Option<Task<()>>,
    tab_listener: Option<Task<()>>,
    /// The page area an own tab was last sized for, and what sizes it next.
    laid_out: Option<Size<Pixels>>,
    /// How often it was given that size again.
    layouts: u32,
    layout: Option<Task<()>>,
}

impl WatchWindow {
    fn new(link: Link, tab: Tab, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let focus = cx.focus_handle();
        let (listed, tab_updates) = watch::channel(None);
        let own = link.own.is_some();
        // One of the person's own tabs is a part of their window, which has
        // the list and says what gets the focus.
        if !own {
            window.set_window_title(&match &link.server {
                Some(on) => format!("Clast Browser — Watched tab on {}", on.name),
                None => "Clast Browser — Watched tab".to_owned(),
            });
            // The app can outlive the window, and gpui drops a closed window's
            // view only seconds later. The person's control ends right here.
            let view = cx.weak_entity();
            window.on_window_should_close(cx, move |window, cx| {
                view.update(cx, |view, cx| {
                    view.detach(window, cx);
                    view.stop_files(cx);
                })
                .ok();
                true
            });
            focus.focus(window, cx);
            // What had the keys is gone, as a button after its last use. They
            // stay as near as they can.
            cx.on_focus_lost(window, |view, window, cx| {
                let near = window.focus_lost_restore_target(cx);
                near.unwrap_or(view.focus.clone()).focus(window, cx);
            })
            .detach();
            cx.observe_window_activation(window, |view, _, _| view.notes.picker_enter_held = false)
                .detach();
            link.tasks
                .spawn(poll_tabs(link.service(), link.session.clone(), listed));
        }
        // GPUI forgets the sequence too.
        cx.observe_window_activation(window, |view, _, _| view.in_sequence = false)
            .detach();
        let connection = link.open(&tab);
        let notes = Notes::new(false, window, cx);
        let recording = cx.new(|_| RecordingView::default());
        let recording_events = [
            cx.subscribe(&recording, |view, _, failed: &RecordingFailed, cx| {
                view.recording_error = Some(failed.0.clone());
                cx.notify();
            }),
            // The button and the page's clicks follow it.
            cx.observe(&recording, |view, recording, cx| {
                if view.strip_notice == Some(UNSAVED_CLIP) && !recording.read(cx).is_unsaved() {
                    view.clear_strip_notice();
                }
                cx.notify();
            }),
        ];
        let mut view = Self {
            focus,
            tab,
            tabs: None,
            state_dir: link.home.state_dir.clone(),
            link,
            frame: None,
            ended: None,
            control: Control::default(),
            pending: None,
            press: None,
            middle_down: false,
            composer: Composer::default(),
            composing_in: Composition::default(),
            in_sequence: false,
            prompt: None,
            dialog_input: DialogInput::default(),
            message_scroll: ScrollHandle::new(),
            dialog_scrolls: Cell::default(),
            popup: None,
            last_popup: None,
            address_bar: AddressBar::default(),
            input_revision: Cell::default(),
            page_bounds: Cell::default(),
            copies_pending: 0,
            strip_notice: None,
            error_closed: false,
            right_click_closed: false,
            middle_click_notice: false,
            ended_closed: false,
            hand_back_offer: None,
            after_hand_back: None,
            strip_scroll: ScrollHandle::new(),
            reveal_watched: false,
            drawn_width: px(0.),
            recording,
            recording_error: None,
            pick_at: None,
            chromium: false,
            notes,
            files: Vec::new(),
            files_events: Vec::new(),
            _recording_events: recording_events,
            send: connection.send.clone(),
            tasks: Vec::new(),
            listener: None,
            tab_listener: None,
            laid_out: None,
            layouts: 0,
            layout: None,
        };
        view.attach(connection, window, cx);
        if !own {
            view.listen_for_tabs(tab_updates, window, cx);
            view.start_files(window, cx);
            match &view.link.server {
                None => view.learn_session(cx),
                Some(on) => {
                    let id = on.id;
                    cx.observe_in(&on.servers, window, move |view, servers, window, cx| {
                        // Once: the person can have closed the message.
                        if view.tab_listener.is_some() && !servers.read(cx).has(id) {
                            view.lose_server(window, cx);
                        }
                    })
                    .detach();
                }
            }
        }
        view
    }

    /// One of the person's own tabs, in a page area of `size`. They have it
    /// from the start, and `load` is where it goes first.
    fn own(
        link: Link,
        tab: Tab,
        size: Size<Pixels>,
        load: Option<DriveInput>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let mut view = Self::new(link, tab, window, cx);
        view.lay_out(size);
        view.take_own();
        if let Some(input) = load {
            view.load_own(input, cx);
        }
        view
    }

    /// Asks for an own tab, unless the person has it. Something else took it:
    /// another window that drives a tab, or an input that failed.
    fn take_own(&mut self) {
        if !self.control.driving && self.pending.is_none() && self.ended.is_none() {
            self.pending = Some(Pending::TakeControl);
            self.send.send(Command::TakeControl).ok();
        }
    }

    /// Sends an own tab to another page, also while the person's control is
    /// on its way.
    fn load_own(&mut self, input: DriveInput, cx: &mut Context<Self>) {
        self.take_own();
        self.compose(Composer::unmark, cx);
        self.close_popup(cx);
        self.address_bar.clear_error();
        if let Some(unsent) = &self.link.own {
            unsent.note(&input);
        }
        self.send_load(input);
        cx.notify();
    }

    /// Lets go of an own tab. Where it still has to go, and the task that is
    /// sending it there, if one is.
    fn leave_own(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Option<(String, Option<tokio::task::JoinHandle<()>>)> {
        let unsent = self.link.own.as_ref().and_then(own::Unsent::leave);
        let unsent = unsent.filter(|_| self.ended.is_none());
        // The driver is the last of the tasks. It ends with that load, since
        // nobody hears of it any more.
        let driver = match &unsent {
            Some((_, true)) => self.tasks.pop(),
            _ => None,
        };
        self.detach(window, cx);
        unsent.map(|(url, _)| (url, driver))
    }

    /// Whether an own tab's page was given `size` and no picture shows another
    /// one. The driver gives up on a page that takes long to come or to answer.
    fn fits(&self, size: Size<Pixels>) -> bool {
        let sides = own::page_sides([size.width, size.height].map(f64::from));
        self.laid_out == Some(size) && self.frame.as_ref().is_none_or(|frame| frame.css == sides)
    }

    /// Gives an own tab's page the size of its area.
    fn lay_out(&mut self, size: Size<Pixels>) {
        self.layout = None;
        self.layouts += u32::from(self.laid_out == Some(size));
        self.laid_out = Some(size);
        let size = [f64::from(size.width), f64::from(size.height)];
        self.send.send(Command::View { size, scale: 1. }).ok();
    }

    /// The same once the person is done resizing the window, and again while
    /// the page has another size.
    fn lay_out_soon(&mut self, size: Size<Pixels>, window: &mut Window, cx: &mut Context<Self>) {
        let fits = self.fits(size);
        if fits || self.laid_out != Some(size) {
            self.layouts = 0;
        }
        // Each further try waits longer.
        let wait = RESIZED_AFTER * (1 << self.layouts.min(5));
        self.layout = (!fits).then(|| {
            cx.spawn_in(window, async move |this, cx| {
                loop {
                    cx.background_executor().timer(wait).await;
                    let laid_out = this.update(cx, |view, cx| {
                        if view.fits(size) {
                            view.layout = None;
                            return true;
                        }
                        // The page loses a drag and a composition with it.
                        let free = view.press.is_none() && view.composer.marked().is_empty();
                        if free {
                            // Browsers close a menu or a picker, too, when
                            // the window gets another size.
                            view.close_popup(cx);
                            view.lay_out(size);
                        }
                        free
                    });
                    if !matches!(laid_out, Ok(false)) {
                        break;
                    }
                }
            })
        });
    }

    /// Which browser it is. And a notification and the command line
    /// know only the session's id, while the list marks the session by when it
    /// was made, too.
    fn learn_session(&self, cx: &mut Context<Self>) {
        let Some(endpoint) = self.link.here().cloned() else {
            return;
        };
        let session = self.link.session.clone();
        let tasks = self.link.tasks.clone();
        cx.spawn(async move |this, cx| {
            // Without an answer the window offers no recording and no notes:
            // ask again.
            while this.upgrade().is_some() {
                let endpoint = endpoint.clone();
                let listed = tasks.spawn(async move {
                    timeout(Duration::from_secs(3), endpoint.list_sessions()).await
                });
                let Ok(Ok(Ok(sessions))) = listed.await else {
                    cx.background_executor().timer(Duration::from_secs(2)).await;
                    continue;
                };
                if let Some(session) = sessions.into_iter().find(|s| s.id == session) {
                    this.update(cx, |view, cx| {
                        view.link.created_ms = Some(session.created_ms);
                        view.chromium = session.engine.as_deref() == Some("chromium");
                        cx.notify();
                    })
                    .ok();
                }
                return;
            }
        })
        .detach();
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
                            view.control_changed(control, window, cx);
                            if settled {
                                view.finish_pick(cx);
                            }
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
                                    if view.layout.is_none()
                                        && let Some(size) = view.laid_out
                                    {
                                        view.lay_out_soon(size, window, cx);
                                    }
                                    view.close_popup_of_another_document();
                                }
                                Feed::Ended(message) => view.end(message, window, cx),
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
                        view.show_tabs(tabs);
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

    fn show_tabs(&mut self, tabs: Option<Vec<StripTab>>) {
        let first = self.tabs.is_none();
        self.tabs = tabs;
        // Later the strip stays where the person scrolled it.
        self.reveal_watched |= first;
    }

    fn scroll_to_watched_tab(&self) {
        let mut tabs = self.tabs.iter().flatten();
        if let Some(place) = tabs.position(|tab| tab.id == self.tab.0) {
            self.strip_scroll.scroll_to_item(place);
        }
    }

    /// The watch is over: the last frame stays, dimmed. What the person did
    /// just before reaches the tab no more, and the agent has it.
    fn end(&mut self, message: String, window: &mut Window, cx: &mut Context<Self>) {
        for task in self.tasks.drain(..) {
            task.abort();
        }
        self.recording.update(cx, RecordingView::stop);
        self.composer.cancel();
        self.press = None;
        self.prompt = None;
        self.popup = None;
        self.address_bar.reset();
        self.clear_strip_notice();
        self.after_hand_back = None;
        self.stop_files(cx);
        self.ended = Some(message);
        self.ended_closed = false;
        // What still runs is told here, too.
        self.start_files(window, cx);
        self.stop_notes(window, cx);
    }

    /// The person took the server off the list: nothing connects to it from
    /// here any more.
    fn lose_server(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.tab_listener = None;
        self.tabs = None;
        self.listener = None;
        self.end(
            "This server is not in your list any more.".into(),
            window,
            cx,
        );
        cx.notify();
    }

    fn clear_strip_notice(&mut self) {
        self.strip_notice = None;
        self.hand_back_offer = None;
    }

    /// What the toolbar says went wrong or is happening: the most important
    /// one of what there is.
    fn notice(&self) -> Option<(Notice, Cow<'_, str>)> {
        let (notice, text) = self.said()?;
        // Whose service stopped, or which tab closed.
        let of_service = matches!(notice, Notice::Control | Notice::RightClick | Notice::Ended);
        let on = self.link.server.as_ref().filter(|_| of_service);
        Some((
            notice,
            match on {
                Some(on) => format!("{}: {text}", on.name).into(),
                None => text.into(),
            },
        ))
    }

    fn said(&self) -> Option<(Notice, &str)> {
        if let Some(ended) = &self.ended {
            let tabs = self.tabs.as_deref().unwrap_or_default();
            // What the person just tried after the watch ended goes first.
            return match self.strip_notice {
                Some(text) => Some((Notice::Strip, text)),
                None if self.ended_closed => None,
                None => Some((Notice::Ended, strip::ended_notice(tabs, &self.tab.0, ended))),
            };
        }
        let error = self.control.error.as_deref();
        let right_click = self.control.right_click_notice
            && !self.control.right_click
            && !self.right_click_closed;
        [
            (Notice::Control, error.filter(|_| !self.error_closed)),
            (Notice::Address, self.address_bar.error()),
            (Notice::Strip, self.strip_notice),
            (Notice::Recording, self.recording_error.as_deref()),
            (Notice::Notes, self.notes.error.as_deref()),
            (
                Notice::Waiting,
                (matches!(self.pending, Some(Pending::TakeControl)) && self.link.own.is_none())
                    .then_some("Waiting for the agent's current action to finish."),
            ),
            (
                Notice::RightClick,
                right_click.then_some("Update the browser service to enable right-click."),
            ),
            (
                Notice::MiddleClick,
                self.middle_click_notice
                    .then_some("The middle button does not work in this tab."),
            ),
        ]
        .into_iter()
        .find_map(|(notice, text)| Some((notice, text?)))
    }

    fn close_notice(&mut self, notice: Notice, cx: &mut Context<Self>) {
        match notice {
            Notice::Control => self.error_closed = true,
            Notice::Address => self.address_bar.clear_error(),
            Notice::Strip => self.clear_strip_notice(),
            Notice::Recording => self.recording_error = None,
            Notice::Notes => self.notes.error = None,
            Notice::RightClick => self.right_click_closed = true,
            Notice::MiddleClick => self.middle_click_notice = false,
            Notice::Ended => self.ended_closed = true,
            Notice::Waiting => {}
        }
        cx.notify();
    }

    /// Takes control of the watched tab, or hands it back.
    fn change_control(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let (command, pending) = if self.control.driving {
            (Command::HandBack, Pending::HandBack)
        } else {
            (Command::TakeControl, Pending::TakeControl)
        };
        // The notes have the tab while the person picks or writes.
        let free = self.pending.is_none() && !self.annotating();
        if self.ended.is_none() && free && self.send.send(command).is_ok() {
            self.pending = Some(pending);
            self.popup = None;
            self.address_bar.reset();
            self.focus.focus(window, cx);
            cx.notify();
        }
    }

    /// Ctrl+Alt+H takes control and hands it back, wherever the keys are.
    fn switch_control(
        &mut self,
        event: &gpui::KeyDownEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        let modifiers = event.keystroke.modifiers;
        let asked = self.link.own.is_none()
            && event.keystroke.key == "h"
            && modifiers.control
            && modifiers.alt
            && !modifiers.shift
            && !modifiers.platform
            && !event.prefer_character_input;
        if asked && !event.is_held && self.notes.viewer_is_closed() {
            self.change_control(window, cx);
        }
        asked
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

    /// Stops the tasks of the watched tab and drops its frame and notes.
    fn detach(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.close_viewer(window, cx);
        self.notes = Notes::new(self.notes.shown, window, cx);
        self.send.send(Command::Stop).ok();
        self.recording.update(cx, RecordingView::stop);
        for task in self.tasks.drain(..) {
            task.abort();
        }
        self.listener = None;
        if let Some(frame) = self.frame.take() {
            cx.drop_image(frame.image, Some(window));
        }
    }

    /// Shows `target`, or goes back to the list of sessions where it was left.
    /// Like a switch to another tab, it never hands control back by itself.
    /// Nor does it drop a clip the person has yet to save, or what they write
    /// in a note.
    fn leave_for(&mut self, target: Option<Target>, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(Target::Tab(link, tab)) = &target
            && self.link.same_session(link)
            && *tab == self.tab
            && self.ended.is_none()
        {
            return;
        }
        self.hand_back_offer = None;
        let unsent = self.unsent_note(window, cx);
        self.strip_notice = match (self.ended.is_some(), &self.pending, self.control.driving) {
            (false, Some(_), _) => Some("Wait for the current action, then choose Sessions again."),
            (false, None, true) => Some("Hand back control before you leave this tab."),
            _ if self.recording.read(cx).is_unsaved() => Some(UNSAVED_CLIP),
            _ if unsent.is_some() => unsent,
            _ => {
                self.detach(window, cx);
                self.stop_files(cx);
                self.recording
                    .update(cx, |recording, cx| recording.discard(window, cx));
                let chosen = match target {
                    Some(Target::Tab(link, tab)) => {
                        replace_view(window, cx, |window, cx| {
                            WatchWindow::new(*link, tab, window, cx)
                        });
                        return;
                    }
                    Some(Target::Server(chosen)) => Some(Selected::There(chosen)),
                    None => self.link.left(),
                };
                let home = self.link.home.clone();
                let (tasks, svg) = (self.link.tasks.clone(), self.link.svg.clone());
                replace_view(window, cx, |window, cx| {
                    HomeWindow::new(home, tasks, svg, chosen, window, cx)
                });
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
        if let Some(unsent) = self.unsent_note(window, cx) {
            self.strip_notice = Some(unsent);
            cx.notify();
            return;
        }
        self.detach(window, cx);
        self.tab = Tab(tab.id.clone());
        let ended = self.ended.take().is_some();
        self.recording_error = None;
        self.pick_at = None;
        self.control = Control::default();
        match ended {
            true => self.start_files(window, cx),
            false => self.show_files(cx),
        }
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
        self.reveal_watched = true;
        let connection = self.link.open(&self.tab);
        self.attach(connection, window, cx);
        if self.notes.shown {
            self.start_notes(window, cx);
        }
        self.focus.focus(window, cx);
        cx.notify();
    }

    /// Records the element the person picks next in the page.
    fn record(&mut self, cx: &mut Context<Self>) {
        let Some(endpoint) = self.link.here().cloned() else {
            return;
        };
        if !self.can_pick(cx) || self.annotating() {
            return;
        }
        let (recorder, feed) = recording::channel();
        let tab = self.tab.clone();
        let source = Source::Watched(self.link.session.clone());
        self.link
            .tasks
            .spawn(async move { recorder.run(&endpoint, &tab, source).await });
        self.recording_error = None;
        self.recording
            .update(cx, |recording, cx| recording.begin(true, feed, cx));
    }

    /// A pick starts while the agent has control, as the service wants it.
    fn can_pick(&self, cx: &App) -> bool {
        self.frame.is_some()
            && !self.control.driving
            && self.control.dialog.is_none()
            && self.pending.is_none()
            && self.ended.is_none()
            && !self.recording.read(cx).is_open()
    }

    /// Whether a click picks the element to record. It takes the tab, as a
    /// click into a watched tab does on a Mac.
    fn picks_by_click(&self, cx: &App) -> bool {
        !self.control.driving
            && self.control.dialog.is_none()
            && self.pending.is_none()
            && self.ended.is_none()
            && self.recording.read(cx).is_armed()
    }

    fn pick(&mut self, at: [f64; 2], window: &mut Window, cx: &mut Context<Self>) {
        self.change_control(window, cx);
        self.pick_at = Some(at);
    }

    /// Sends the click that picks, unless the pick ended while the person
    /// waited for control: the page would get it then.
    fn finish_pick(&mut self, cx: &App) {
        if let Some([x, y]) = self.pick_at.take()
            && self.recording.read(cx).is_armed()
        {
            self.input(DriveInput::Click {
                x,
                y,
                count: 1,
                extend: false,
            });
        }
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

    /// The keys are the page's, or the address field's over it: no button has
    /// them, and the notes do not cover the page.
    fn page_takes_keys(&self, window: &Window) -> bool {
        self.focus.is_focused(window)
            && (self.address_bar.edit().is_some() || !self.notes_cover_page(window))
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
                self.scroll_message(theme::ui(DIALOG_LINE_HEIGHT) * f32::from(lines), cx)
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
                    self.show_prompt_line();
                    cx.notify();
                }
            }
            None if self.prompt.is_some() && stroke.key_char.is_some() => return,
            _ => {}
        }
        cx.stop_propagation();
    }

    /// The field of a prompt is at the end of the dialog.
    fn show_prompt_line(&self) {
        if self.prompt.is_some() && self.dialog_scrolls.get() {
            self.message_scroll.scroll_to_bottom();
        }
    }

    fn scroll_message(&self, distance: Pixels, cx: &mut Context<Self>) {
        let scroll = &self.message_scroll;
        let offset = (scroll.offset().y - distance).clamp(-scroll.max_offset().y, px(0.));
        if offset != scroll.offset().y {
            scroll.set_offset(point(px(0.), offset));
            cx.notify();
        }
    }

    fn control_changed(&mut self, control: Control, window: &mut Window, cx: &mut App) {
        let closed = self.control.dialog.is_some() && control.dialog.is_none();
        self.update_control(control, window);
        self.show_files(cx);
        if closed {
            self.reply_after_dialog(window, cx);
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
            self.middle_down = false;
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
        // The same words can answer something the person asked for since.
        self.error_closed &=
            control.error == self.control.error && control.transition == self.control.transition;
        self.control = control;
    }

    fn input(&self, input: DriveInput) {
        self.input_with(input, Press::default());
    }

    fn input_with(&self, input: DriveInput, press: Press) {
        // A release ends a press from before the load; the loop holds it.
        let release = matches!(input, DriveInput::Up { .. }) && self.can_drive();
        if self.can_reach_page() || release {
            if matches!(input, DriveInput::Down { .. } | DriveInput::Key { .. })
                && let Some(frame) = &self.frame
            {
                self.input_revision.set(frame.revision);
            }
            let command = match press.is_plain() {
                true => Command::Input(input),
                false => Command::Press(input, press),
            };
            self.send.send(command).ok();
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

    fn release(&mut self, position: Point<Pixels>, held: Modifiers) {
        if let Some(press) = self.press.take()
            && let Some([x, y]) = self.at(position, true)
        {
            let up = DriveInput::Up {
                x,
                y,
                count: press.count,
            };
            self.input_with(up, held_keys(held));
            // Not on the press: the page moves when the notice goes, and the
            // release would land elsewhere.
            self.address_bar.clear_error();
            self.clear_strip_notice();
            self.recording_error = None;
        }
    }

    fn mouse_up(&mut self, event: &MouseUpEvent) {
        let clicks = event.button == MouseButton::Middle && std::mem::take(&mut self.middle_down);
        if event.button == MouseButton::Left {
            self.release(event.position, event.modifiers);
        } else if let Some(press) = &mut self.press {
            // GPUI now reports no button, even if left is still held.
            press.other_button_released = true;
        } else if clicks {
            self.middle_click(event);
        }
    }

    /// A click of the middle button, once it is up.
    fn middle_click(&mut self, event: &MouseUpEvent) {
        let Some([x, y]) = self.at(event.position, false) else {
            return;
        };
        if !self.can_reach_page() {
            return;
        }
        self.middle_click_notice = !self.control.middle_click;
        if self.control.middle_click {
            let click = DriveInput::Click {
                x,
                y,
                count: 1,
                extend: false,
            };
            let press = Press {
                middle: true,
                ..held_keys(event.modifiers)
            };
            self.input_with(click, press);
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
            self.show_prompt_line();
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
            .h(theme::ui(30.))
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
                let asks = self.asks_for_files(&tab.id, cx);
                let target = tab.clone();
                div()
                    .id(SharedString::from(tab.element_id()))
                    .when(watched, |button| {
                        button.debug_selector(|| "watched-tab".to_owned())
                    })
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
                    .flex()
                    .items_center()
                    .gap_1()
                    .child(tab.label.clone())
                    .when(asks, |button| button.child(asks_mark()))
            }))
    }

    /// The server the session is on, left of its tabs, where it shows in every
    /// size of the window.
    fn server_mark(&self) -> Option<impl IntoElement + use<>> {
        let name = SharedString::from(self.link.server.as_ref()?.name.clone());
        let about = SharedString::from(format!("On the server {name}"));
        let mark = div()
            .id("server")
            .debug_selector(|| "server-mark".to_owned())
            .role(gpui::Role::Image)
            .aria_label(about.clone())
            .flex_none()
            .max_w(relative(0.45))
            .h(theme::ui(30.))
            .pl_3()
            .pb_1()
            .flex()
            .items_center()
            .gap_1()
            .text_sm()
            .text_color(rgb(0xb9c9dd))
            .tooltip(move |window, cx| hint(about.clone(), window, cx))
            .child(Icon::new(IconName::Server).flex_none().size(theme::ui(14.)))
            .child(div().min_w_0().truncate().child(name));
        Some(mark)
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
        let room = match self.link.own.is_some() {
            true => self.page_bounds.get().size.width,
            false => content_width(window),
        };
        let panel_width = (room - theme::ui(32.)).min(theme::ui(520.));
        let inset = theme::ui(8.);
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
        let room = DIALOG_ROOM + if truncated { SHORTENED_ROOM } else { 0. };
        // Without a message there is nothing else to scroll.
        let whole = message.is_empty() || self.page_bounds.get().size.height < theme::ui(room);
        self.dialog_scrolls.set(whole);
        let body = div()
            .id(("dialog-body", id))
            .min_h_0()
            .p(inset)
            .flex()
            .flex_col()
            .gap_1()
            .when(whole, |body| {
                body.overflow_y_scroll()
                    .track_scroll(&scroll)
                    .restrict_scroll_to_axis()
            })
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
                    .flex()
                    .flex_col()
                    .bg(rgb(0x10151d))
                    .when(whole, |message| message.flex_none())
                    .when(!whole, |message| message.min_h_0().max_h(theme::ui(280.)))
                    .child(
                        div()
                            .id(("message", id))
                            .min_h_0()
                            .px(inset)
                            .when(!whole, |message| {
                                message
                                    .overflow_y_scroll()
                                    .track_scroll(&scroll)
                                    .restrict_scroll_to_axis()
                            })
                            .whitespace_normal()
                            .child(message),
                    )
                    .when(!whole, |message| message.child(scrollbar(scroll.clone())))
            }))
            .children(truncated.then(|| div().flex_none().child("The page message was shortened.")))
            .children(
                (!self.control.driving).then(|| div().flex_none().child(self.dialog_advice(cx))),
            )
            .children(prompt)
            .children(buttons);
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
                        .relative()
                        .w(panel_width)
                        .max_h_full()
                        .flex()
                        .flex_col()
                        .bg(rgb(0x263346))
                        .text_color(rgb(0xf1f5f9))
                        .text_sm()
                        .line_height(theme::ui(DIALOG_LINE_HEIGHT))
                        .rounded_md()
                        .child(body)
                        .when(whole, |panel| panel.child(scrollbar(scroll))),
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
    let inset = theme::ui(8.);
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
        .h(theme::ui(30.))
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
                            .h(theme::ui(16.))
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

impl WatchWindow {
    /// The page area: the frame, where the person's pointer goes, and what is
    /// drawn over it.
    fn page(&self, window: &Window, cx: &mut Context<Self>) -> gpui::Stateful<gpui::Div> {
        let ended = self.ended.is_some();
        let view = cx.entity();
        div()
            .id("page")
            .relative()
            .flex_1()
            .min_h_0()
            .overflow_hidden()
            .cursor(if self.annotating() || self.picks_by_click(cx) {
                CursorStyle::Crosshair
            } else {
                cursor_style(self.control.cursor)
            })
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(|view, event: &gpui::MouseDownEvent, window, cx| {
                    let size = window.viewport_size();
                    if on_resize_band(window_paddings(window), size, event.position) {
                        return;
                    }
                    let Some([x, y]) = view.at(event.position, false) else {
                        return;
                    };
                    if view.annotating() {
                        // The words keep the keys until the new pick.
                        window.prevent_default();
                        if event.click_count == 1 {
                            view.point(DriveInput::Click {
                                x,
                                y,
                                count: 1,
                                extend: event.modifiers.shift,
                            });
                        }
                    } else if view.picks_by_click(cx) {
                        view.pick([x, y], window, cx);
                    } else if view.can_reach_page() {
                        view.stop_editing_address(cx);
                        let count = event.click_count.clamp(1, 2) as u8;
                        view.press = Some(LeftPress {
                            count,
                            other_button_released: false,
                        });
                        view.focus.focus(window, cx);
                        let down = DriveInput::Down { x, y, count };
                        view.input_with(down, held_keys(event.modifiers));
                    } else if view.link.own.is_some() {
                        view.focus.focus(window, cx);
                        view.take_own();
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
                        view.right_click_closed = false;
                        view.input(DriveInput::RightClick { x, y });
                    }
                }),
            )
            .on_mouse_down(
                MouseButton::Middle,
                cx.listener(|view, event: &gpui::MouseDownEvent, window, cx| {
                    view.middle_down = view.can_reach_page()
                        && view.press.is_none()
                        && view.at(event.position, false).is_some();
                    if view.middle_down {
                        view.stop_editing_address(cx);
                        view.focus.focus(window, cx);
                    }
                }),
            )
            .on_mouse_move(cx.listener(|view, event: &MouseMoveEvent, _, _| {
                if view.press.is_none()
                    && let Some([x, y]) = view.at(event.position, false)
                {
                    view.point(DriveInput::Move {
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
                        view.point(DriveInput::Wheel {
                            x,
                            y,
                            delta_x,
                            delta_y,
                        });
                    }
                }
            }))
            .children(self.frame.as_ref().map(|frame| {
                page_picture(frame.image.clone()).when(ended, |image| image.opacity(0.4))
            }))
            // An element hears moves only while hovered; a drag goes on
            // outside the page.
            .child(
                canvas(
                    |_, _, _| {},
                    move |bounds, (), window, cx| {
                        let own = view.read(cx).link.own.is_some();
                        let before = view.read(cx).page_bounds.replace(bounds);
                        if own && before != bounds {
                            let view = view.clone();
                            window.defer(cx, move |window, cx| {
                                view.update(cx, |view, cx| {
                                    view.lay_out_soon(bounds.size, window, cx);
                                });
                            });
                        }
                        let state = view.read(cx);
                        // A dialog is laid out for the page area.
                        if before.size != bounds.size && state.control.dialog.is_some() {
                            let view = view.clone();
                            window.on_next_frame(move |_, cx| {
                                view.update(cx, |_, cx| cx.notify());
                            });
                        }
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
                            let state = mouse_up.read(cx);
                            if phase == DispatchPhase::Capture
                                && (state.press.is_some() || state.middle_down)
                            {
                                mouse_up.update(cx, |state, cx| {
                                    state.mouse_up(event);
                                    cx.notify();
                                });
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
                        window.on_mouse_event(move |event: &MouseMoveEvent, phase, _, cx| {
                            if phase != DispatchPhase::Capture {
                                return;
                            }
                            let state = view.read(cx);
                            let Some(press) = &state.press else {
                                return;
                            };
                            if press.lost(event.pressed_button) {
                                let (at, held) = (event.position, event.modifiers);
                                view.update(cx, |state, _| state.release(at, held));
                            } else if let Some([x, y]) = state.at(event.position, true) {
                                state.input(DriveInput::Move {
                                    x,
                                    y,
                                    pressed: true,
                                });
                            }
                        });
                    },
                )
                .absolute()
                .top_0()
                .left_0()
                .size_full(),
            )
            .children(self.popup_panel(cx))
            .children(self.dialog_panel(window, cx))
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
        let own = self.link.own.is_some();
        // The window around an own tab keeps the rem of the shared screens.
        if !own {
            window.set_rem_size(theme::ui(REM));
        }
        let width = window.viewport_size().width;
        if std::mem::replace(&mut self.drawn_width, width) != width {
            // GPUI scrolls by the last layout, so ask again after this one.
            cx.defer_in(window, |view, _, cx| {
                view.reveal_watched = true;
                cx.notify();
            });
        }
        if std::mem::take(&mut self.reveal_watched) {
            self.scroll_to_watched_tab();
        }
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
            None => self.annotating_status().unwrap_or(holder(driving)),
        };
        let held = driving || self.annotating();
        let notice = self
            .notice()
            .map(|(notice, text)| (notice, text.into_owned()));
        let notice_shown = notice.is_some();
        let offer = self
            .hand_back_offer
            .as_ref()
            .filter(|_| driving && !ended && self.pending.is_none());
        let enabled = live && self.pending.is_none() && !self.annotating();
        let width = content_width(window);
        let compact = width < theme::ui(COMPACT_BELOW);
        let (gap, inset) = if compact { (4., 8.) } else { (12., 12.) };
        // The words of an ended watch have the room of the buttons it lacks.
        let status_icon = (width < theme::ui(ICON_BELOW) && live).then(|| {
            let (icon, text) = status_mark(held, status);
            let mark = div()
                // By its text: an open tooltip goes when that changes.
                .id(SharedString::from(format!("status-{text}")))
                .debug_selector(|| "status".to_owned())
                .flex_none()
                .role(gpui::Role::Image)
                .aria_label(text.clone())
                .tooltip(move |window, cx| hint(text.clone(), window, cx))
                .child(Icon::new(icon).size(theme::ui(18.)));
            div()
                .flex_1()
                .flex()
                .justify_end()
                .child(mark)
                .into_any_element()
        });
        let toolbar_row = div()
            .h(theme::ui(BAR))
            .flex_none()
            .px_3()
            .gap(theme::ui(gap))
            .flex()
            .items_center()
            .child(
                div()
                    .id("sessions")
                    // In a wide font it gives its room to who has control.
                    .map(|button| match compact {
                        true => button.min_w_0().truncate(),
                        false => button.flex_none(),
                    })
                    .px(theme::ui(inset))
                    .py_1()
                    .rounded_sm()
                    .bg(rgb(0x465269))
                    .cursor_pointer()
                    .map(tab_stop)
                    .on_click(cx.listener(|view, _, window, cx| {
                        view.leave_for(None, window, cx);
                    }))
                    .map(|button| match width < theme::ui(ARROW_BELOW) {
                        true => button
                            .role(gpui::Role::Button)
                            .aria_label("Sessions")
                            .tooltip(|window, cx| hint("Sessions".into(), window, cx))
                            .child(Icon::new(IconName::ArrowLeft).size(theme::ui(18.))),
                        false => button.child("Sessions"),
                    }),
            )
            .children((!ended).then(|| {
                div()
                    .id("control")
                    .flex_none()
                    .px(theme::ui(inset))
                    .py_1()
                    .rounded_sm()
                    .bg(rgb(if enabled { 0x375d8c } else { 0x465269 }))
                    .tooltip(move |window, cx| {
                        hint(format!("{label} ({CONTROL_KEYS})").into(), window, cx)
                    })
                    .when(enabled, |button| {
                        button.cursor_pointer().map(tab_stop).on_click(cx.listener(
                            |view, _, window, cx| {
                                view.change_control(window, cx);
                            },
                        ))
                    })
                    .child(label)
            }))
            .children((self.chromium && !ended).then(|| {
                Button::new("pick-clip")
                    .ghost()
                    .small()
                    .icon(IconName::Video)
                    .accessibility_label("Pick element to record")
                    // The button wraps no tooltip, and the smallest window
                    // has no room for this one in a line.
                    .tooltip(if driving {
                        "Hand back control before picking"
                    } else {
                        "Pick an element to record\nprivately for up to 60 seconds"
                    })
                    .disabled(!self.can_pick(cx) || self.annotating())
                    .on_click(cx.listener(|view, _, _, cx| view.record(cx)))
            }))
            .children((self.chromium && !ended).then(|| self.annotate_button(cx)))
            .children((self.chromium).then(|| self.notes_button(cx)))
            .child(status_icon.unwrap_or_else(|| {
                div()
                    .min_w_0()
                    .flex_1()
                    .truncate()
                    .text_sm()
                    .line_height(theme::ui(16.))
                    .child(way_out(status))
                    .into_any_element()
            }))
            // The strip under it marks the watched tab.
            .children((!compact).then(|| {
                div()
                    .max_w(theme::ui(130.))
                    .truncate()
                    .text_sm()
                    .child(format!("Tab {}", self.tab.0))
            }));
        let notes_need_room = self.notes_need_room(window);
        let toolbar = div()
            .flex()
            .flex_col()
            .flex_none()
            .bg(rgb(0x263346))
            .text_color(rgb(0xf1f5f9))
            // Over the page, which would follow its area's size.
            .when(own, |toolbar| {
                toolbar
                    .occlude()
                    .absolute()
                    .top_0()
                    .left_0()
                    .right_0()
                    .pt_2()
            })
            .children((!own).then_some(toolbar_row))
            .when(!notes_need_room && !own, |toolbar| {
                toolbar
                    .child(
                        div()
                            .flex()
                            .flex_none()
                            .children(self.server_mark())
                            .child(div().flex_1().min_w_0().child(self.strip_row(cx))),
                    )
                    .child(self.address_row(window, cx))
            })
            .children(notice.map(|(notice, message)| {
                div()
                    .flex()
                    .items_start()
                    .gap_1()
                    .px_3()
                    .pb_2()
                    .child(
                        div()
                            .id("notice")
                            .flex_1()
                            .min_w_0()
                            .text_sm()
                            .line_height(theme::ui(18.))
                            .map(|notice| match notes_need_room {
                                true => notice.truncate().tooltip({
                                    let message = message.clone();
                                    move |window, cx| hint(message.clone().into(), window, cx)
                                }),
                                false => notice
                                    .max_h(theme::ui(54.))
                                    .overflow_y_scroll()
                                    .whitespace_normal(),
                            })
                            .child(message.clone()),
                    )
                    .children((notice != Notice::Waiting).then(|| {
                        // A press closes no notice that came in place of the
                        // one it began on.
                        let asked = self.control.transition;
                        let target = self.hand_back_offer.as_ref().map(|tab| &tab.id);
                        let id = SharedString::from(format!(
                            "close-notice-{asked}-{target:?}-{message}"
                        ));
                        let close = Button::new(id)
                            .ghost()
                            .xsmall()
                            .icon(IconName::Close)
                            .accessibility_label("Close message")
                            .on_click(cx.listener(move |view, _, _, cx| {
                                view.close_notice(notice, cx);
                            }));
                        div()
                            .debug_selector(|| "close-notice".to_owned())
                            .flex_none()
                            .child(close)
                    }))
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
        // Else Tab goes around the window's own buttons. The page is one of its
        // stops while the person has something to do there.
        let driving_here = self.control.driving && !ended;
        let page_keys = self.page_takes_keys(window) && (own || driving_here);
        let page_stop =
            !own && (driving_here || self.annotating()) && !self.notes_cover_page(window);
        let (above, over) = match own {
            true => (None, notice_shown.then_some(toolbar)),
            false => (Some(toolbar), None),
        };
        let page = self.page(window, cx);
        div()
            .relative()
            .size_full()
            .flex()
            .flex_col()
            .bg(rgb(0x10151d))
            .when(page_keys, |view| view.key_context(RAW_KEYS))
            .track_focus(&self.focus.clone().tab_stop(page_stop))
            .on_key_up(cx.listener(|view, event: &gpui::KeyUpEvent, _, _| {
                if event.keystroke.key == "enter" {
                    view.notes.picker_enter_held = false;
                }
                view.dialog_input.key_up(&event.keystroke.key);
            }))
            .capture_key_down(cx.listener(|view, event: &gpui::KeyDownEvent, window, cx| {
                if (event.is_held
                    && event.keystroke.key == "enter"
                    && view.notes.picker_enter_held)
                    || view.switch_note_keys(event, window, cx)
                    || view.switch_control(event, window, cx)
                {
                    cx.stop_propagation();
                }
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
                if view.notes.has_keys(window, cx) {
                    return;
                }
                if view.annotating() && event.keystroke.key == "escape" {
                    cx.stop_propagation();
                    view.cancel_pick(window, cx);
                    return;
                }
                if event.keystroke.key == "escape"
                    && !view.control.driving
                    && view.notes.cancel_link(cx)
                {
                    cx.stop_propagation();
                    return;
                }
                // From a button of the window, only the window's own shortcuts
                // work, and Escape for what is open over the page.
                let closes = event.keystroke.key == "escape"
                    && (view.control.dialog.is_some()
                        || view.popup.is_some()
                        || view.control.opening);
                if !view.page_takes_keys(window)
                    && !closes
                    && !(view.can_drive() && address::shortcut(&event.keystroke).is_some())
                {
                    return;
                }
                if view.annotating()
                    && view.focus.is_focused(window)
                    && let Some(KeyInput::Drive(input)) = key_input(&event.keystroke)
                    && matches!(&input, DriveInput::Key { key } if crate::watched_notes::pick_key(key))
                {
                    if event.keystroke.key != "enter" {
                        view.point(input);
                    } else if !event.is_held {
                        view.notes.picker_enter_held = true;
                        view.point(input);
                    }
                    cx.stop_propagation();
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
                        Shortcut::EditAddress => {
                            // Where the field takes the keys from.
                            view.focus.focus(window, cx);
                            view.edit_address(cx);
                        }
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
                    if view.link.own.is_some() {
                        view.take_own();
                    }
                    return;
                }
                // Windows reports AltGr as Ctrl and Alt, so its characters
                // look like chords.
                if event.prefer_character_input {
                    return;
                }
                let after_sequence =
                    std::mem::replace(&mut view.in_sequence, in_sequence(&event.keystroke));
                // The input method's while it composes, or ends what it
                // composed for another field, and a focused button's of the
                // window.
                let types = view.composer.marked().is_empty()
                    && !view.composing_in.left_behind(view.field())
                    && view.focus.is_focused(window);
                if is_space(&event.keystroke) && !types {
                    return;
                }
                if types
                    && !after_sequence
                    && let Some(text) = typed(&event.keystroke, cfg!(windows)) {
                    // GPUI leaves Shift out of a sign's keystroke.
                    let shift = event.keystroke.modifiers.shift || window.modifiers().shift;
                    let key = Press {
                        key: true,
                        shift,
                        ..Press::default()
                    };
                    view.input_with(DriveInput::Text { text }, key);
                    cx.stop_propagation();
                    return;
                }
                match key_input(&event.keystroke) {
                    Some(KeyInput::Drive(input)) => view.input(input),
                    Some(KeyInput::Copy { cut }) => {
                        let after_copy = view.copies_pending != 0;
                        let copy = Command::Copy {
                            cut,
                            after_copy,
                            done: CopyDone::default(),
                        };
                        if view.send.send(copy).is_ok() {
                            view.copies_pending += 1;
                        }
                    }
                    Some(KeyInput::Paste) => {
                        let fallback = cx.read_from_clipboard().and_then(|item| item.text());
                        view.send
                            .send(Command::Paste {
                                held: fallback,
                                after_copy: view.copies_pending != 0,
                            })
                            .ok();
                    }
                    None => return,
                }
                cx.stop_propagation();
            }))
            .children(above)
            .children(self.recording.read(cx).is_open().then(|| {
                // It scrolls where the toolbar leaves it too little room.
                div()
                    .id("recording")
                    .min_h_0()
                    .overflow_y_scroll()
                    .child(self.recording.clone())
            }))
            .children(self.lost_notes(cx))
            .child(self.with_notes(page, window, cx))
            .children(self.capture_viewer())
            .children(over)
            .children(self.low_files_card(window, cx))
    }
}

/// Tab reaches `button`, and only Tab: a press leaves the keys to the page.
fn tab_stop(button: Stateful<Div>) -> Stateful<Div> {
    button
        .role(gpui::Role::Button)
        .tab_index(0)
        .on_mouse_down(MouseButton::Left, |_, window, _| window.prevent_default())
        .focus(|style| {
            style.shadow(vec![BoxShadow {
                color: rgb(0xf1f5f9).into(),
                offset: point(px(0.), px(0.)),
                blur_radius: px(0.),
                spread_radius: px(2.),
                inset: false,
            }])
        })
}

/// A tooltip that stays inside the window. Text the window is too low for
/// ends in an ellipsis.
fn hint(text: SharedString, window: &mut Window, cx: &mut App) -> AnyView {
    /// What the library's tooltip adds around its text, in rem.
    const AROUND: gpui::Size<f32> = size(2.6, 1.9);
    let hint = move |window: &mut Window, _: &mut App| {
        let (size, rem) = (window.viewport_size(), window.rem_size());
        // As GPUI draws it: many lines would add up what it rounds.
        let line = window.pixel_snap(rem * 1.25);
        let lines = (size.height - rem * AROUND.height) / line;
        div()
            .debug_selector(|| "hint".to_owned())
            .max_w(theme::ui(360.).min(size.width - rem * AROUND.width))
            .line_height(line)
            .line_clamp((lines as usize).max(1))
            .text_ellipsis()
            .child(text.clone())
    };
    Tooltip::element(hint).build(window, cx)
}

/// Who has control of the tab.
fn holder(driving: bool) -> &'static str {
    if driving {
        "Human control"
    } else {
        "Agent control"
    }
}

/// `status`, with the keys that hand back while Tab stays in the page.
fn way_out(status: &'static str) -> SharedString {
    if status == holder(true) {
        format!("{status} · {CONTROL_KEYS} hands back").into()
    } else {
        status.into()
    }
}

/// The icon for who has control and what it says, with `status` when that
/// tells of something else.
fn status_mark(driving: bool, status: &str) -> (IconName, SharedString) {
    let holder = holder(driving);
    let icon = if driving {
        IconName::User
    } else {
        IconName::Bot
    };
    if status == holder {
        (icon, way_out(holder))
    } else {
        (icon, format!("{holder}. {status}").into())
    }
}

/// The page, drawn where [`point_on_frame`] looks for it. In the flow the
/// image's own aspect ratio would win over the height of the page area.
fn page_picture(image: Arc<RenderImage>) -> Img {
    img(image)
        .absolute()
        .top_0()
        .left_0()
        .size_full()
        .object_fit(ObjectFit::Contain)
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

/// The keys held with a press that its page hears of. AltGr counts as Ctrl
/// and Alt on Windows, and is neither.
fn held_keys(held: Modifiers) -> Press {
    Press {
        middle: false,
        platform: held.control && !held.alt,
        shift: held.shift,
        key: false,
    }
}

#[derive(Debug, PartialEq)]
enum KeyInput {
    Drive(DriveInput),
    Copy { cut: bool },
    Paste,
}

/// GPUI names the key by its text when an input method or a keyboard on the
/// screen sends it under Wayland.
fn is_space(stroke: &Keystroke) -> bool {
    matches!(stroke.key.as_str(), "space" | " ")
}

/// The character that the key alone types, in a page that composes nothing.
/// On Windows an accent of a dead key before it shows only in the text, which
/// then is not the key's own. The system must get that key, or the accent
/// stays for the next one.
fn typed(stroke: &Keystroke, windows: bool) -> Option<String> {
    let text = stroke.key_char.as_ref()?;
    let one = text.parse::<char>().is_ok_and(|c| !c.is_control());
    let own = !windows || text.to_lowercase() == stroke.key.to_lowercase();
    (one && own && !is_space(stroke) && stroke.modifiers.is_subset_of(&Modifiers::shift()))
        .then(|| text.clone())
}

/// Whether the key types nothing yet, though it has a character of its own or
/// is there to compose one. GPUI marks no text for some of these, as for the
/// Compose key.
fn in_sequence(stroke: &Keystroke) -> bool {
    // Of the number pad.
    const SIGNS: [&str; 7] = [
        "add",
        "subtract",
        "multiply",
        "divide",
        "decimal",
        "separator",
        "equal",
    ];
    let key = stroke.key.as_str();
    let composes = key == "multi_key" || key.starts_with("dead_");
    let types = key.chars().count() == 1 || is_space(stroke) || SIGNS.contains(&key);
    (composes || types)
        && stroke.key_char.is_none()
        && stroke.modifiers.is_subset_of(&Modifiers::shift())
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
            "Space" => return is_space(stroke),
            name => name,
        };
        name.eq_ignore_ascii_case(&stroke.key)
    });
    // With a dead key before it, Space types an accent.
    let types_space = stroke.key_char.as_deref() == Some(" ")
        && modifiers.is_subset_of(&gpui::Modifiers::shift());
    if key == Some("Space") && !types_space {
        return None;
    }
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
    use gpui::{Modifiers, TestAppContext, VisualTestContext};

    use super::*;

    /// A watched tab in the smallest window at an interface size of 150%.
    pub(super) fn watching(
        cx: &mut TestAppContext,
    ) -> (Entity<WatchWindow>, &mut VisualTestContext) {
        cx.update(|cx| {
            ui::init(cx);
            theme::set_interface_size(150, cx);
        });
        // Nothing drives the runtime, so no service is asked.
        let runtime = tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap();
        let link = Link {
            server: None,
            home: Endpoint {
                socket: "/nowhere/browser.sock".into(),
                state_dir: None,
                token: None,
                host_token: None,
            },
            session: "w1".into(),
            created_ms: None,
            own: None,
            tasks: runtime.handle().clone(),
            svg: cx.update(|cx| cx.svg_renderer()),
        };
        let mut watched = None;
        let (_, window) = cx.add_window_view(|window, cx| {
            let view = cx.new(|cx| WatchWindow::new(link, Tab("t1".into()), window, cx));
            watched = Some(view.clone());
            Root::new(view, window, cx)
        });
        // Dropping it here would end tasks of the window still open.
        std::mem::forget(runtime);
        window.simulate_resize(size(px(420.), px(260.)));
        (watched.unwrap(), window)
    }

    pub(super) fn empty_page(cx: &mut TestAppContext) -> Arc<RenderImage> {
        let page = br#"<svg xmlns="http://www.w3.org/2000/svg" width="1280" height="720"/>"#;
        let image = Image::from_bytes(ImageFormat::Svg, page.to_vec());
        let image = image.to_image_data(cx.update(|cx| cx.svg_renderer()));
        image.unwrap()
    }

    pub(super) fn asked(driving: bool) -> Control {
        let mut control = Control::default();
        control.driving = driving;
        control.dialog = Some(clast_browser_sdk::WatchedDialog {
            id: 1,
            dialog: serde_json::from_value(serde_json::json!({
                "kind": "prompt",
                "message": {
                    "text": "What should the message say?", "origin": "http://a.test", "nonce": "0",
                },
            }))
            .unwrap(),
        });
        control
    }

    /// The driver gave up on the size of a page that took long (#1084).
    #[gpui::test]
    fn an_own_page_is_sized_until_a_picture_has_the_size_of_its_area(cx: &mut TestAppContext) {
        let image = empty_page(cx);
        let (view, cx) = watching(cx);
        let (frames, feed) = watch::channel(Feed::Waiting);
        let (send, mut sent) = mpsc::unbounded_channel();
        let connection = Connection {
            send,
            frames: feed,
            control: watch::channel(Control::default()).1,
            copies: mpsc::unbounded_channel().1,
            tasks: Vec::new(),
        };
        view.update_in(cx, |view, window, cx| {
            view.link.own = Some(own::Unsent::default());
            view.attach(connection, window, cx);
            cx.notify();
        });
        let wait = |cx: &mut VisualTestContext, millis| {
            cx.run_until_parked();
            cx.executor().advance_clock(Duration::from_millis(millis));
            cx.run_until_parked();
        };
        let mut views = || {
            let sent = std::iter::from_fn(|| sent.try_recv().ok());
            sent.filter(|command| matches!(command, Command::View { .. }))
                .count()
        };
        let show = |css| {
            let (image, url) = (image.clone(), String::new());
            let frame = Frame {
                image,
                css,
                revision: 1,
                url,
            };
            frames.send(Feed::Frame(frame)).unwrap();
        };
        let area = |cx: &mut VisualTestContext| {
            let size = view.read_with(cx, |view, _| view.page_bounds.get().size);
            own::page_sides([size.width, size.height].map(f64::from))
        };
        wait(cx, 200);
        let first = area(cx);
        views();

        // Each picture in another size asks once more, later each time.
        show([1280., 720.]);
        wait(cx, 200);
        assert_eq!(views(), 1);
        show([1280., 721.]);
        wait(cx, 200);
        assert_eq!(views(), 0);
        wait(cx, 200);
        assert_eq!(views(), 1);
        show([1280., 720.]);
        show(first);
        wait(cx, 10_000);
        assert_eq!(views(), 0, "it has its size");

        // The person resizes the window and goes back before the page follows.
        show([1280., 720.]);
        cx.run_until_parked();
        for width in [500., 420.] {
            cx.simulate_resize(size(px(width), px(260.)));
            wait(cx, 50);
        }
        assert_eq!(area(cx), first);
        wait(cx, 200);
        assert_eq!(views(), 1, "the page still has another size");
        show(first);

        view.update(cx, |view, _| view.link.own = None);
        view.update(cx, |view, _| view.laid_out = None);
        show([1280., 720.]);
        wait(cx, 10_000);
        assert_eq!(views(), 0, "an agent's tab keeps its size");
    }

    #[gpui::test]
    fn the_smallest_window_says_who_has_control(cx: &mut TestAppContext) {
        let (view, cx) = watching(cx);
        for driving in [false, true] {
            view.update_in(cx, |view, window, cx| {
                view.chromium = true;
                view.update_control(asked(driving), window);
                cx.notify();
            });
            cx.run_until_parked();
            let status = cx.debug_bounds("status").unwrap();
            assert!(status.size.width >= theme::ui(18.), "{status:?}");
            assert!(status.right() <= px(420.), "{status:?}");
        }
        cx.update(|_, cx| theme::set_interface_size(100, cx));
        cx.run_until_parked();
        assert!(cx.debug_bounds("status").is_none(), "in words");
    }

    #[test]
    fn the_icon_names_who_has_control_whatever_the_tab_does() {
        let text = |driving, status| status_mark(driving, status).1;
        let driving = "Human control · Ctrl+Alt+H hands back";
        assert_eq!(text(true, "Human control"), driving);
        assert_eq!(text(false, "Agent control"), "Agent control");
        let opening = text(true, "Opening the page…");
        assert_eq!(opening, "Human control. Opening the page…");
    }

    #[gpui::test]
    fn an_open_tooltip_never_names_who_had_control_before(cx: &mut TestAppContext) {
        let (view, cx) = watching(cx);
        let control = |cx: &mut VisualTestContext, driving| {
            view.update_in(cx, |view, window, cx| {
                view.update_control(asked(driving), window);
                cx.notify();
            });
            cx.run_until_parked();
        };
        control(cx, false);
        let icon = cx.debug_bounds("status").unwrap().center();
        cx.simulate_mouse_move(icon, None, Modifiers::none());
        cx.executor().advance_clock(Duration::from_secs(1));
        cx.run_until_parked();
        assert!(cx.debug_bounds("hint").is_some());
        control(cx, true);
        assert!(cx.debug_bounds("hint").is_none());
    }

    #[gpui::test]
    fn a_press_closes_only_the_notice_it_began_on(cx: &mut TestAppContext) {
        let (view, cx) = watching(cx);
        let fail = |cx: &mut VisualTestContext, text: &str, transition| {
            view.update(cx, |view, cx| {
                view.control.error = Some(text.into());
                view.control.transition = transition;
                cx.notify();
            });
            cx.run_until_parked();
        };
        // Another error, and the same one for something asked since.
        for (text, transition) in [("The second.", 0), ("The first.", 1)] {
            fail(cx, "The first.", 0);
            let at = cx.debug_bounds("close-notice").unwrap().center();
            cx.simulate_mouse_down(at, MouseButton::Left, Modifiers::none());
            fail(cx, text, transition);
            cx.simulate_mouse_up(at, MouseButton::Left, Modifiers::none());
            view.update(cx, |view, _| assert!(!view.error_closed, "{text}"));
            cx.simulate_click(at, Modifiers::none());
            view.update(cx, |view, _| {
                assert!(std::mem::take(&mut view.error_closed), "{text}");
            });
        }
    }

    #[gpui::test]
    fn closing_a_notice_makes_room_for_a_dialog(cx: &mut TestAppContext) {
        let (view, cx) = watching(cx);
        view.update_in(cx, |view, window, cx| {
            view.update_control(asked(true), window);
            view.strip_notice = Some("Hand back control before watching another tab.");
            view.hand_back_offer = Some(StripTab::new("t2", "Another tab", ""));
            cx.notify();
        });
        cx.run_until_parked();
        let room = |cx: &mut VisualTestContext| {
            view.read_with(cx, |view, _| view.page_bounds.get().size.height)
        };
        assert!(room(cx) < theme::ui(28.), "no button fits: {:?}", room(cx));
        let close = cx.debug_bounds("close-notice").unwrap();
        cx.simulate_click(close.center(), Modifiers::none());
        cx.run_until_parked();
        assert!(cx.debug_bounds("close-notice").is_none());
        assert!(room(cx) > theme::ui(60.), "{:?}", room(cx));
    }

    #[gpui::test]
    fn an_ended_watch_can_give_a_clip_the_room_of_its_notices(cx: &mut TestAppContext) {
        let (view, cx) = watching(cx);
        view.update_in(cx, |view, window, cx| {
            view.end("The tab was closed.".into(), window, cx);
            view.strip_notice = Some(UNSAVED_CLIP);
            let shown = |view: &WatchWindow| view.notice().map(|(notice, _)| notice);
            assert_eq!(shown(view), Some(Notice::Strip));
            view.close_notice(Notice::Strip, cx);
            assert_eq!(shown(view), Some(Notice::Ended));
            view.close_notice(Notice::Ended, cx);
            assert_eq!(shown(view), None);
            view.end("The browser service stopped.".into(), window, cx);
            assert_eq!(shown(view), Some(Notice::Ended), "another watch ended");
        });
    }

    #[gpui::test]
    fn a_press_on_an_old_offer_leaves_the_new_one(cx: &mut TestAppContext) {
        let (view, cx) = watching(cx);
        let offer = |cx: &mut VisualTestContext, id: &str| {
            view.update_in(cx, |view, window, cx| {
                view.update_control(asked(true), window);
                view.strip_notice = Some("Hand back control before watching another tab.");
                view.hand_back_offer = Some(StripTab::new(id, "Another tab", ""));
                cx.notify();
            });
            cx.run_until_parked();
        };
        offer(cx, "t2");
        let at = cx.debug_bounds("close-notice").unwrap().center();
        cx.simulate_mouse_down(at, MouseButton::Left, Modifiers::none());
        offer(cx, "t3");
        cx.simulate_mouse_up(at, MouseButton::Left, Modifiers::none());
        view.update(cx, |view, _| assert!(view.hand_back_offer.is_some()));
    }

    #[gpui::test]
    fn a_closed_error_comes_back_only_for_something_new(cx: &mut TestAppContext) {
        let (view, cx) = watching(cx);
        let mut control = asked(true);
        control.error = Some("The page did not take the answer.".into());
        let shown = |cx: &mut VisualTestContext, control: &Control| {
            view.update_in(cx, |view, window, _| {
                view.update_control(control.clone(), window);
                view.notice().map(|(notice, _)| notice)
            })
        };
        assert_eq!(shown(cx, &control), Some(Notice::Control));
        view.update(cx, |view, cx| {
            view.recording_error = Some("Nothing was recorded.".into());
            view.close_notice(Notice::Control, cx);
            let next = view.notice().map(|(notice, _)| notice);
            assert_eq!(next, Some(Notice::Recording), "one closes at a time");
            view.close_notice(Notice::Recording, cx);
        });
        control.loading = true;
        assert_eq!(shown(cx, &control), None, "the same error as before");
        control.transition += 1;
        assert_eq!(shown(cx, &control), Some(Notice::Control), "asked again");
        view.update(cx, |view, cx| view.close_notice(Notice::Control, cx));
        control.error = Some("The browser service is gone.".into());
        assert_eq!(shown(cx, &control), Some(Notice::Control), "another error");
    }

    #[gpui::test]
    fn the_strip_opens_and_resizes_with_the_watched_tab_in_sight(cx: &mut TestAppContext) {
        let (view, cx) = watching(cx);
        let tabs = |ids: &[&str]| {
            let tab = |id: &&str| StripTab::new(id, "A page with a title", "");
            Some(ids.iter().map(tab).collect::<Vec<_>>())
        };
        let in_sight = |cx: &mut VisualTestContext, width: f32| {
            cx.run_until_parked();
            let label = cx.debug_bounds("watched-tab").unwrap();
            label.left() >= px(0.) && label.right() <= px(width)
        };
        let start = point(px(0.), px(0.));
        // Tabs can close before the window draws the first list.
        view.update(cx, |view, cx| {
            view.show_tabs(tabs(&["t2", "t3", "t4", "t5", "t1"]));
            view.show_tabs(tabs(&["t3", "t4", "t5", "t1"]));
            cx.notify();
        });
        assert!(in_sight(cx, 420.));
        // A window can open wide and get its real size after the list.
        for width in [1200., 420.] {
            cx.simulate_resize(size(px(width), px(260.)));
            assert!(in_sight(cx, width), "{width}");
        }
        // A later list leaves the strip where the person scrolled it.
        view.update(cx, |view, cx| {
            view.strip_scroll.set_offset(start);
            view.show_tabs(tabs(&["t3", "t4", "t5", "t1", "t6"]));
            cx.notify();
        });
        assert!(!in_sight(cx, 420.));
    }

    #[gpui::test]
    fn a_right_click_shows_its_closed_notice_again_at_once(cx: &mut TestAppContext) {
        let image = empty_page(cx);
        let (view, cx) = watching(cx);
        view.update_in(cx, |view, window, cx| {
            let mut control = Control::default();
            control.driving = true;
            control.right_click_notice = true;
            view.update_control(control, window);
            view.frame = Some(Frame {
                image,
                css: [1280., 720.],
                revision: 1,
                url: String::new(),
            });
            view.focus.focus(window, cx);
            cx.notify();
        });
        cx.run_until_parked();
        let close = cx.debug_bounds("close-notice").unwrap().center();
        cx.simulate_click(close, Modifiers::none());
        assert!(cx.debug_bounds("close-notice").is_none());
        let page = point(px(210.), px(230.));
        // The first click in the page takes the focus back from the button.
        cx.simulate_click(page, Modifiers::none());
        assert!(cx.debug_bounds("close-notice").is_none());
        cx.simulate_mouse_down(page, MouseButton::Right, Modifiers::none());
        assert!(cx.debug_bounds("close-notice").is_some());
    }

    /// A driven tab over the whole window, and what the window sends it.
    fn driven(
        middle_click: bool,
        cx: &mut TestAppContext,
    ) -> (
        Entity<WatchWindow>,
        mpsc::UnboundedReceiver<Command>,
        &mut VisualTestContext,
    ) {
        let image = empty_page(cx);
        let (view, cx) = watching(cx);
        let (send, sent) = mpsc::unbounded_channel();
        view.update_in(cx, |view, window, cx| {
            view.send = send;
            let mut control = Control::default();
            control.driving = true;
            control.middle_click = middle_click;
            view.update_control(control, window);
            view.frame = Some(Frame {
                image,
                css: [1280., 720.],
                revision: 1,
                url: String::new(),
            });
            cx.notify();
        });
        cx.run_until_parked();
        (view, sent, cx)
    }

    #[gpui::test]
    fn a_press_goes_to_the_page_with_its_keys_and_button(cx: &mut TestAppContext) {
        let (_, mut sent, cx) = driven(true, cx);
        let mut presses = || {
            let commands = std::iter::from_fn(|| sent.try_recv().ok());
            let presses = commands.filter_map(|command| match command {
                Command::Input(DriveInput::Down { .. } | DriveInput::Up { .. }) => {
                    Some(Press::default())
                }
                Command::Press(_, press) => Some(press),
                _ => None,
            });
            presses.collect::<Vec<_>>()
        };
        let page = point(px(210.), px(230.));
        let control = Modifiers::control();
        let alt_gr = Modifiers {
            alt: true,
            ..control
        };
        let press = |middle, platform, shift| Press {
            middle,
            platform,
            shift,
            key: false,
        };
        for (held, left) in [
            (Modifiers::none(), press(false, false, false)),
            (control, press(false, true, false)),
            (Modifiers::shift(), press(false, false, true)),
            (Modifiers::control_shift(), press(false, true, true)),
            (alt_gr, press(false, false, false)),
        ] {
            cx.simulate_click(page, held);
            assert_eq!(presses(), [left, left], "{held:?}");

            let middle = Press {
                middle: true,
                ..left
            };
            cx.simulate_mouse_down(page, MouseButton::Middle, held);
            assert_eq!(presses(), [], "not before it is up");
            cx.simulate_mouse_up(page, MouseButton::Middle, held);
            assert_eq!(presses(), [middle], "{held:?}");
        }
        // Up while the left button is still down: no click, and the drag goes on.
        cx.simulate_mouse_down(page, MouseButton::Middle, Modifiers::none());
        cx.simulate_mouse_down(page, MouseButton::Left, Modifiers::none());
        cx.simulate_mouse_up(page, MouseButton::Middle, Modifiers::none());
        assert_eq!(presses(), [Press::default()]);
        // As Wayland reports a move then.
        cx.simulate_mouse_move(point(px(220.), px(230.)), None, Modifiers::none());
        assert_eq!(presses(), [], "the left button is still down");
        cx.simulate_mouse_up(page, MouseButton::Left, Modifiers::none());
        assert_eq!(presses(), [Press::default()]);
        // It goes up outside the page.
        cx.simulate_mouse_down(page, MouseButton::Middle, Modifiers::none());
        cx.simulate_mouse_up(
            point(px(5.), px(5.)),
            MouseButton::Middle,
            Modifiers::none(),
        );
        cx.simulate_mouse_up(page, MouseButton::Middle, Modifiers::none());
        assert_eq!(presses(), []);
    }

    #[gpui::test]
    fn a_tab_without_the_middle_button_says_so(cx: &mut TestAppContext) {
        let (_, mut sent, cx) = driven(false, cx);
        let page = point(px(210.), px(230.));
        for _ in 0..2 {
            cx.simulate_mouse_down(page, MouseButton::Middle, Modifiers::none());
            cx.simulate_mouse_up(page, MouseButton::Middle, Modifiers::none());
            let close = cx.debug_bounds("close-notice").expect("a notice");
            cx.simulate_click(close.center(), Modifiers::none());
            assert!(cx.debug_bounds("close-notice").is_none());
        }
        let clicks = std::iter::from_fn(|| sent.try_recv().ok())
            .filter(|command| matches!(command, Command::Press(..)));
        assert_eq!(clicks.count(), 0);
    }

    #[test]
    fn a_press_on_the_frames_resize_band_is_not_the_pages() {
        let window = size(px(420.), px(260.));
        let floating = Edges::all(px(20.));
        assert!(on_resize_band(floating, window, point(px(24.), px(130.))));
        assert!(on_resize_band(floating, window, point(px(396.), px(130.))));
        assert!(on_resize_band(floating, window, point(px(200.), px(236.))));
        assert!(!on_resize_band(floating, window, point(px(25.), px(130.))));
        // Maximized, or framed by the desktop: the page goes to the edge.
        let none = Edges::all(px(0.));
        assert!(!on_resize_band(none, window, point(px(0.), px(259.))));
    }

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
        let normal = frame_bounds(px(BAR));
        let with_notice = frame_bounds(px(BAR + 36.));
        let center = point(px(210.), px(169.));
        assert_eq!(
            point_on_frame(center, with_notice, css, false),
            Some([400., 200.])
        );
        assert_ne!(
            point_on_frame(center, normal, css, false),
            Some([400., 200.])
        );
        let notice = point(px(210.), px(BAR + 10.));
        assert!(point_on_frame(notice, with_notice, css, false).is_none());
        assert_eq!(
            point_on_frame(notice, with_notice, css, true),
            Some([400., 0.])
        );
    }

    /// The page area under a toolbar, as the window lays it out.
    struct PageArea {
        toolbar: Pixels,
        image: Arc<RenderImage>,
    }

    impl Render for PageArea {
        fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
            let picture = page_picture(self.image.clone());
            div()
                .size_full()
                .flex()
                .flex_col()
                .child(div().h(self.toolbar).flex_none())
                .child(
                    div()
                        .debug_selector(|| "page".into())
                        .relative()
                        .flex_1()
                        .min_h_0()
                        .overflow_hidden()
                        .child(picture.debug_selector(|| "picture".into())),
                )
        }
    }

    #[gpui::test]
    fn the_page_is_drawn_where_the_pointer_looks_for_it(cx: &mut gpui::TestAppContext) {
        let image = empty_page(cx);
        // Wider and narrower than the page's own shape.
        for toolbar in [px(162.), px(20.)] {
            let image = image.clone();
            let (_, cx) = cx.add_window_view(|_, _| PageArea { toolbar, image });
            cx.simulate_resize(size(px(960.), px(650.)));
            cx.run_until_parked();
            let page = cx.debug_bounds("page").unwrap();
            assert_eq!(page.size.height, px(650.) - toolbar);
            assert_eq!(cx.debug_bounds("picture"), Some(page));
        }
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

    #[gpui::test]
    fn space_is_a_key_of_the_page_unless_an_input_method_composes(cx: &mut TestAppContext) {
        let (view, cx) = watching(cx);
        let (send, mut sent) = mpsc::unbounded_channel();
        view.update_in(cx, |view, window, cx| {
            view.chromium = true;
            view.send = send;
            let mut control = Control::default();
            control.driving = true;
            view.update_control(control, window);
            view.focus.focus(window, cx);
            cx.notify();
        });
        cx.run_until_parked();
        let mut inputs = |cx: &mut VisualTestContext| {
            cx.run_until_parked();
            let mut inputs = Vec::new();
            while let Ok(command) = sent.try_recv() {
                if let Command::Input(input) = command {
                    inputs.push(input);
                }
            }
            inputs
        };
        let key = |key: &str| DriveInput::Key { key: key.into() };
        let text = |text: &str| DriveInput::Text { text: text.into() };
        let stroke = |stroke: &'static str, types: &str| Keystroke {
            key_char: Some(types.into()),
            ..Keystroke::parse(stroke).unwrap()
        };
        inputs(cx);
        let on_screen = Keystroke {
            key: " ".into(),
            ..stroke("space", " ")
        };
        for (pressed, input) in [
            (stroke("space", " "), key("Space")),
            (on_screen, key("Space")),
            (stroke("shift-space", " "), key("Shift+Space")),
            // A dead key came before it.
            (stroke("space", "´"), text("´")),
        ] {
            cx.update(|window, cx| window.dispatch_keystroke(pressed.clone(), cx));
            assert_eq!(inputs(cx), [input], "{pressed:?}");
        }
        view.update_in(cx, |view, window, cx| {
            view.replace_and_mark_text_in_range(None, "に", None, window, cx);
        });
        inputs(cx);
        cx.update(|window, cx| window.dispatch_keystroke(stroke("space", " "), cx));
        assert_eq!(inputs(cx), [text(" ")], "the input method's");
    }

    #[gpui::test]
    fn a_character_goes_to_the_page_as_its_key_unless_an_input_method_typed_it(
        cx: &mut TestAppContext,
    ) {
        let (view, cx) = watching(cx);
        let (send, mut sent) = mpsc::unbounded_channel();
        view.update_in(cx, |view, window, cx| {
            view.chromium = true;
            view.send = send;
            let mut control = Control::default();
            control.driving = true;
            view.update_control(control, window);
            view.focus.focus(window, cx);
            cx.notify();
        });
        cx.run_until_parked();
        let mut inputs = |cx: &mut VisualTestContext| {
            cx.run_until_parked();
            let mut inputs = Vec::new();
            while let Ok(command) = sent.try_recv() {
                match command {
                    Command::Input(input) => inputs.push((input, Press::default())),
                    Command::Press(input, press) => inputs.push((input, press)),
                    _ => {}
                }
            }
            inputs
        };
        let text = |text: &str, key, shift| {
            let press = Press {
                key,
                shift,
                ..Press::default()
            };
            (DriveInput::Text { text: text.into() }, press)
        };
        let key = |key: &str| (DriveInput::Key { key: key.into() }, Press::default());
        let stroke = |stroke: &'static str, types: &str| Keystroke {
            key_char: Some(types.into()),
            ..Keystroke::parse(stroke).unwrap()
        };
        inputs(cx);
        for (pressed, input) in [
            (stroke("x", "x"), text("x", true, false)),
            (stroke("shift-x", "X"), text("X", true, true)),
            (stroke("/", "/"), text("/", true, false)),
            // The system's keyboard on the screen.
            (stroke("7", "7"), text("7", true, false)),
            // A composed text of more than one character.
            (stroke("x", "´x"), text("´x", false, false)),
        ] {
            cx.update(|window, cx| window.dispatch_keystroke(pressed.clone(), cx));
            assert_eq!(inputs(cx), [input], "{pressed:?}");
        }
        // Linux shows the accent of a dead key until the letter comes.
        view.update_in(cx, |view, window, cx| {
            view.replace_and_mark_text_in_range(None, "´", None, window, cx);
        });
        inputs(cx);
        cx.update(|window, cx| window.dispatch_keystroke(stroke("e", "é"), cx));
        assert_eq!(inputs(cx), [text("é", false, false)]);
        cx.update(|window, cx| window.dispatch_keystroke(stroke("e", "e"), cx));
        assert_eq!(inputs(cx), [text("e", true, false)], "the next one");

        // The Compose key, then a letter that GPUI names by what they type.
        let compose = |cx: &mut VisualTestContext| {
            // `dispatch_keystroke` would type the key's name.
            let pressed = gpui::PlatformInput::KeyDown(gpui::KeyDownEvent {
                keystroke: Keystroke {
                    key: "multi_key".into(),
                    ..Keystroke::default()
                },
                is_held: false,
                prefer_character_input: false,
            });
            cx.update(|window, cx| window.dispatch_event(pressed, cx));
        };
        compose(cx);
        assert_eq!(inputs(cx), []);
        let accented = Keystroke {
            key: "eacute".into(),
            ..stroke("e", "é")
        };
        cx.update(|window, cx| window.dispatch_keystroke(accented, cx));
        assert_eq!(inputs(cx), [text("é", false, false)]);
        cx.update(|window, cx| window.dispatch_keystroke(stroke("e", "e"), cx));
        assert_eq!(inputs(cx), [text("e", true, false)], "the next one");
        // Another window had the keys before the sequence ended.
        compose(cx);
        cx.deactivate_window();
        cx.update(|window, _| window.activate_window());
        inputs(cx);
        cx.update(|window, cx| window.dispatch_keystroke(stroke("e", "e"), cx));
        assert_eq!(inputs(cx), [text("e", true, false)], "after the window");

        // The input method ends what it composed in another tab.
        for left in [true, false] {
            for (typed, input) in [("x", text("x", true, false)), (" ", key("Space"))] {
                view.update(cx, |view, _| {
                    if left {
                        view.composing_in.composed(Some(Field::Page), true);
                        view.composing_in.switch_tab();
                    }
                });
                let key = if typed == " " { "space" } else { typed };
                cx.update(|window, cx| window.dispatch_keystroke(stroke(key, typed), cx));
                let went = inputs(cx);
                assert_eq!(went, if left { vec![] } else { vec![input] }, "{typed:?}");
            }
        }
    }

    #[test]
    fn a_key_without_its_character_goes_on_with_a_sequence() {
        let stroke = |key: &str, types: Option<&str>, modifiers| Keystroke {
            key: key.into(),
            key_char: types.map(Into::into),
            modifiers,
        };
        let none = Modifiers::none();
        for (stroke, goes_on) in [
            (stroke("multi_key", None, none), true),
            (stroke("dead_currency", None, none), true),
            (stroke("'", None, none), true),
            (stroke("space", None, none), true),
            (stroke("divide", None, none), true),
            (stroke("'", Some("'"), none), false),
            (stroke("c", None, Modifiers::control()), false),
            (stroke("left", None, none), false),
            (stroke("enter", None, none), false),
        ] {
            assert_eq!(in_sequence(&stroke), goes_on, "{stroke:?}");
        }
    }

    #[test]
    fn a_dead_keys_letter_on_windows_is_the_systems() {
        let typed = |key: &str, types: &str, windows| {
            let stroke = Keystroke {
                key: key.into(),
                key_char: Some(types.into()),
                modifiers: Modifiers::default(),
            };
            super::typed(&stroke, windows).is_some()
        };
        for (key, types, linux, windows) in [
            ("e", "e", true, true),
            ("e", "é", true, false),
            // Caps Lock, and the letter of a German keyboard: Windows names
            // it in upper case, Linux by its place on a US one.
            ("a", "A", true, true),
            ("Ä", "ä", true, true),
            ("'", "ä", true, false),
            // The number pad on Linux.
            ("add", "+", true, false),
            ("space", " ", false, false),
            ("space", "´", false, false),
            ("enter", "\r", false, false),
        ] {
            assert_eq!(typed(key, types, false), linux, "{key} {types} on Linux");
            assert_eq!(typed(key, types, true), windows, "{key} {types} on Windows");
        }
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

    /// The tabs stay listed after the watch ended, so nobody asked for it.
    #[cfg(unix)]
    #[tokio::test]
    async fn after_a_refused_sign_in_the_tabs_ask_nobody() {
        let dir = tempfile::tempdir().unwrap();
        let log = dir.path().join("log");
        let refuses = format!(
            "echo >> '{}'; echo 'debug1: SSH2_MSG_SERVICE_ACCEPT received' >&2; exit 255",
            log.display()
        );
        let server = RemoteEndpoint::new("devbox").unwrap();
        let server = server.with_ssh("/bin/sh", ["-c", &refuses]);
        let (updates, listed) = watch::channel(None);
        let polling = tokio::spawn(poll_tabs(server.into(), "w1".into(), updates));
        let starts = || std::fs::read_to_string(&log).map_or(0, |log| log.lines().count());
        let asks = async {
            while starts() == 0 {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        };
        let asked = timeout(Duration::from_secs(10), asks).await;
        asked.expect("it asks once");
        // It reads the tabs of a server that is off every one to eight seconds.
        tokio::time::sleep(Duration::from_secs(4)).await;
        assert_eq!(starts(), 1);
        drop(listed);
        let ended = timeout(Duration::from_secs(10), polling).await;
        ended.expect("it ends with the window").unwrap();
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
