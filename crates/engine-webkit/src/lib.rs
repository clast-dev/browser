//! WebKit engine for macOS. The host pumps the main AppKit run loop while
//! callers await engine operations from their async runtime.

#![cfg(target_os = "macos")]

mod backstage;
mod bodies;
mod console;
mod cookies;
mod dialog;
mod drag;
mod files;
mod full_page;
pub mod inspector;
mod kept;
mod keys;
mod lifecycle;
mod markers;
mod metadata;
mod navigation;
mod network;
mod page;
mod passwords;
mod picker;
mod pointer;
mod popups;
mod records;
mod sign_in;
mod unthrottle;
mod upload;

use base64::Engine as _;
use clast_browser_engine::passwords::Passwords;
use clast_browser_engine::shown::{self, hide_inspected, hide_shown};
use clast_browser_engine::{
    AnchorMatch, AppRequests, Area, BriefTraffic, Capability, Chord, ConsoleMessage, Context,
    Described, Dialog, Engine, EngineError, HeldKey, InspectOptions, InspectTarget, Inspected,
    Located, LoginBinding, LoginField, MarkerPlacement, MarkerTarget, NetworkRequest, PageSnapshot,
    Recorded, RequestDetails, ResponseBody, Result, Screenshot, SelectedOption, ShownText,
    StartCheck, TabEvent, TabId, TabInfo, Traffic, TrafficPoint, UploadFile, Viewport,
};
use objc2::rc::Retained;
use objc2::{MainThreadMarker, Message as _};
use objc2_foundation::{NSString, NSUUID};
use objc2_web_kit::WKWebView;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use tokio::sync::{broadcast, oneshot};

use navigation::Navigation;
use page::{Action, Image};

pub use backstage::{Backstage, off_screen};
pub use cookies::{
    SameSite, StoreCookie, copy_cookies, delete_cookies, persistent_stores, read_cookies,
    write_cookies,
};
pub use lifecycle::set_automatic_frame;
pub use metadata::{LoadPhase, LoadStatus, TabMetadata};
pub use page::{CapturedElement, CapturedShot, search_link};
pub use pointer::{Mouse, Placement};
pub use records::TabRecords;
pub use sign_in::{Filled, LoginEvent, LoginForm, Password, SavedLogins, SignIn, fill_login};
pub use unthrottle::{HiddenThrottling, hidden_throttling};
pub use upload::UploadMeta;

/// Console messages, and requests, kept per tab, as the Chromium engine
/// keeps them.
pub const RECORDS_KEPT: usize = 1000;

/// An async handle to native WebKit contexts on the process's main thread.
///
/// Every operation is dispatched to the main queue, so the host must keep
/// the AppKit main run loop running (for example `NSApplication::run`, or
/// pumping `NSRunLoop` as the fixture test does). A host that blocks the main
/// thread instead, say in `block_on`, sees every call end in
/// [`clast_browser_engine::EngineError::Timeout`].
pub struct WebKitEngine {
    _private: (),
}

impl WebKitEngine {
    /// `mtm` only proves construction on the AppKit main thread; callers may
    /// then use the engine and its contexts from any thread. Await its futures
    /// inside a Tokio runtime with the time driver enabled: each operation is
    /// bounded by `tokio::time::timeout`.
    pub fn new(_mtm: MainThreadMarker) -> Self {
        Self { _private: () }
    }

    /// All capabilities, including those that need optional WebKit selectors.
    /// `Events` is not advertised: [`Context::events`] carries only pick
    /// and dialog events, not the navigation and title events that
    /// capability promises. The service never runs this engine directly; a
    /// WebKit tab reaches it through `engine-hosted`, whose host forwards
    /// these events.
    pub const CAPABILITIES: &'static [Capability] = &[
        Capability::Open,
        Capability::Navigate,
        Capability::SetViewport,
        Capability::History,
        Capability::Snapshot,
        Capability::SnapshotRoot,
        Capability::Input,
        Capability::Press,
        Capability::KeyHold,
        Capability::Fill,
        Capability::SelectOption,
        Capability::Paste,
        Capability::Upload,
        Capability::Screenshot,
        Capability::Pick,
        Capability::Markers,
        Capability::Anchor,
        Capability::AnchorLookup,
        Capability::Overlay,
        Capability::Locate,
        Capability::Describe,
        Capability::Inspect,
        Capability::Dialogs,
        Capability::Console,
        Capability::Network,
        Capability::RequestDetails,
        Capability::ResponseBody,
        Capability::Traffic,
    ];

    /// What this version of WebKit supports, also used for the app's hello.
    pub fn available_capabilities() -> &'static [Capability] {
        static AVAILABLE: OnceLock<Vec<Capability>> = OnceLock::new();
        AVAILABLE.get_or_init(|| {
            Self::CAPABILITIES
                .iter()
                .copied()
                .filter(|c| *c != Capability::SetViewport || lifecycle::supports_viewport())
                .collect()
        })
    }
}

impl Engine for WebKitEngine {
    type Context = WebKitContext;

    fn capabilities(&self) -> &'static [Capability] {
        Self::available_capabilities()
    }

    async fn create_context(&self) -> Result<WebKitContext> {
        lifecycle::create_context(None).await
    }
}

/// Names a persistent WebKit data store: cookies and site storage that
/// outlive the process, kept apart from every other store's. Never all
/// zeros.
#[derive(Clone, Copy, PartialEq, Eq)]
pub struct StoreId([u8; 16]);

impl StoreId {
    /// The store named by 32 hex digits, not all zeros.
    pub fn parse(hex: &str) -> Option<Self> {
        if hex.len() != 32 || !hex.bytes().all(|b| b.is_ascii_hexdigit()) {
            return None;
        }
        let mut bytes = [0; 16];
        for (i, byte) in bytes.iter_mut().enumerate() {
            *byte = u8::from_str_radix(&hex[2 * i..2 * i + 2], 16).ok()?;
        }
        (bytes != [0; 16]).then_some(Self(bytes))
    }

    /// As an `NSUUID`. Built from its string: objc2's `NSUUID::from_bytes`
    /// fails its own argument-type check in debug builds.
    fn uuid(&self) -> Retained<NSUUID> {
        let hex: String = self.0.iter().map(|b| format!("{b:02X}")).collect();
        let text = format!(
            "{}-{}-{}-{}-{}",
            &hex[..8],
            &hex[8..12],
            &hex[12..16],
            &hex[16..20],
            &hex[20..]
        );
        NSUUID::from_string(&NSString::from_str(&text)).expect("a formatted UUID parses")
    }
}

impl std::fmt::Debug for StoreId {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("StoreId(..)")
    }
}

impl WebKitEngine {
    /// A context whose cookies and site storage live in persistent store
    /// `store`, created on first use: a later context in the same store, in
    /// this process or the next, sees them. Before macOS 14, which has no
    /// such stores, an ephemeral store of its own, as [`Engine::create_context`].
    pub async fn create_context_in(&self, store: StoreId) -> Result<WebKitContext> {
        lifecycle::create_context(Some(store)).await
    }

    /// Deletes persistent store `store` and everything in it. Drop every
    /// context in it first; fails if WebKit still refuses after a few
    /// seconds.
    pub async fn remove_store(&self, store: StoreId) -> Result<()> {
        lifecycle::remove_store(store).await
    }
}

/// A group of tabs sharing one website data store: an ephemeral one of its
/// own, or a persistent [`StoreId`].
pub struct WebKitContext {
    id: u64,
    events: broadcast::Sender<TabEvent>,
    metadata: broadcast::Sender<(TabId, TabMetadata)>,
    dialogs: lifecycle::Dialogs,
    logins: broadcast::Sender<(TabId, LoginEvent)>,
    /// The app's saved logins, once it lends them for agents' fills.
    saved: OnceLock<Arc<dyn SavedLogins>>,
    /// The password fields bound for a fill, by binding id.
    bindings: Mutex<Bindings>,
    /// Input to a view outside any window first parks it in the backstage.
    input_needs_window: AtomicBool,
    /// Whether a window a page opens becomes a tab ([`Self::refuse_popups`]).
    popups: Arc<AtomicBool>,
}

/// A field bound for a saved-login fill ([`Context::bind_login`]).
struct Bound {
    tab: TabId,
    origin: String,
    field: LoginField,
    /// The document's revision when the field was bound.
    revision: u64,
}

/// The most bindings a tab keeps; binding another drops its oldest.
const BINDINGS_PER_TAB: usize = 8;

/// The bound fields by binding id, oldest first.
#[derive(Default)]
struct Bindings(Vec<(String, Bound)>);

impl Bindings {
    /// Keeps `bound` under `binding`, after dropping the tab's bindings of
    /// earlier documents and its oldest ones beyond [`BINDINGS_PER_TAB`].
    fn add(&mut self, binding: String, bound: Bound) {
        self.0
            .retain(|(_, held)| held.tab != bound.tab || held.revision == bound.revision);
        let own = |(_, held): &(String, Bound)| held.tab == bound.tab;
        if self.0.iter().filter(|entry| own(entry)).count() >= BINDINGS_PER_TAB {
            let oldest = self.0.iter().position(own).expect("the tab holds one");
            self.0.remove(oldest);
        }
        self.0.push((binding, bound));
    }

    /// Takes the binding, if `tab` holds it.
    fn take(&mut self, binding: &str, tab: &TabId) -> Option<Bound> {
        let at = self
            .0
            .iter()
            .position(|(id, held)| id == binding && held.tab == *tab)?;
        Some(self.0.remove(at).1)
    }

    fn forget_tab(&mut self, tab: &TabId) {
        self.0.retain(|(_, held)| held.tab != *tab);
    }
}

/// The largest screenshot: in base64, it fits in the 64 MiB a host's message
/// may hold. A longer message would end the host's connection.
const MAX_PNG: usize = 44 << 20;

/// Bytes of a file sent to the page per call, before base64.
const UPLOAD_CHUNK: usize = 1 << 20;

/// A paste whose page changed under it, with or without a target ref.
fn paste_page_changed(r: Option<String>) -> EngineError {
    match r {
        Some(r) => EngineError::StaleRef(r),
        None => EngineError::Engine("the page changed during the paste".into()),
    }
}

/// The page's dialog count when a call started. A dialog the page opens
/// ends the call ([`EngineError::DialogOpened`]), but WebKit still runs the
/// call's later stages once the dialog is answered; a stage that finds a
/// newer dialog sends no more input. Read on AppKit, where the dialog
/// opens, so no answer from another caller can come in between.
#[derive(Clone)]
struct Since(Retained<WKWebView>, u64);

impl Since {
    fn now(view: &WKWebView) -> Self {
        Self(view.retain(), dialog::opened_count(view))
    }

    fn dialog_opened(&self) -> bool {
        dialog::opened_count(&self.0) != self.1
    }
}

/// Parks a view that is in no window in the backstage, when the context
/// asks for one: WebKit throttles a page in no window. Runs on AppKit right
/// before the input, and again after each page script it waited for, so a
/// tab the person switched away from mid-call still gets the rest. A parked
/// view gets its window's focus.
fn ensure_window(windowed: bool, view: &WKWebView) {
    if windowed && view.window().is_none() {
        backstage::park_for_input(view);
    }
    backstage::focus_for_input(view);
}

impl WebKitContext {
    /// Refuses the windows this context's pages open from now on, for a
    /// host with nowhere to show them. By default each becomes a tab.
    pub fn refuse_popups(&self) {
        self.popups.store(false, Ordering::Relaxed);
    }

    /// With `css_element`, captures elements at CSS scale and returns their
    /// sampled frame when it maps to the image.
    pub async fn capture(
        &self,
        tab: &TabId,
        area: Area,
        css_element: bool,
    ) -> Result<CapturedShot> {
        let by = tokio::time::Instant::now() + lifecycle::TIMEOUT;
        let shot = self
            .on_page(tab, "screenshot", move |view, delegate, reply| {
                page::screenshot(view, delegate.clone(), area, css_element, reply);
            })
            .await?;
        let png = match shot.image {
            Image::Png(png) => png,
            Image::Pdf(pdf, part) => full_page::png(pdf, part, by).await?,
        };
        if png.len() > MAX_PNG {
            return Err(EngineError::CannotCapture(format!(
                "its image is larger than {} MiB; capture a smaller area",
                MAX_PNG >> 20
            )));
        }
        Ok(CapturedShot {
            png,
            revision: shot.revision,
            element: shot.element,
            geometry: shot.geometry,
        })
    }

    /// From now on, input to a view that is in no window first parks it in
    /// a [`Backstage`] window, where it stays until the app mounts it, it
    /// sleeps or it closes. A host app that shows one tab at a time asks for
    /// this: its other views are detached.
    pub fn park_for_input(&self) {
        self.input_needs_window.store(true, Ordering::Relaxed);
    }

    fn windowed(&self) -> bool {
        self.input_needs_window.load(Ordering::Relaxed)
    }

    fn shown(&self, tab: &TabId) -> Option<dialog::Shown> {
        self.dialogs.lock().unwrap().get(tab).cloned()
    }

    /// The page's snapshot, or that of the element `root`, before what to
    /// hide in it is.
    async fn projected(
        &self,
        tab: &TabId,
        root: Option<&str>,
        show_revealed: bool,
    ) -> Result<passwords::Projected> {
        let root = root.map(str::to_owned);
        self.on_page(tab, "snapshot", move |view, delegate, reply| {
            let url = delegate.metadata(view).info.url;
            page::snapshot(view, delegate.clone(), url, root, show_revealed, reply);
        })
        .await
    }

    /// [`lifecycle::on_page`], ending as soon as the page opens a dialog:
    /// with [`EngineError::DialogOpened`] once `work` began, and with
    /// [`EngineError::DialogOpen`] before it, when `work` never runs.
    async fn on_page<T: Send + 'static>(
        &self,
        tab: &TabId,
        operation: &'static str,
        work: impl FnOnce(
            &WKWebView,
            &Retained<navigation::NavigationDelegate>,
            oneshot::Sender<Result<T>>,
        ) + Send
        + 'static,
    ) -> Result<T> {
        let start = dialog::Start::default();
        let page = lifecycle::on_page(self.id, tab, operation, start.clone(), |_| {}, work);
        dialog::unless_open(self.shown(tab), start, page).await
    }

    /// [`Self::on_page`] for input in stages: the call begins when `work`
    /// says through its [`dialog::Begin`], as its first page script runs,
    /// so a dialog a busy page opens before then refuses the call (#228).
    async fn staged<T: Send + 'static>(
        &self,
        tab: &TabId,
        operation: &'static str,
        work: impl FnOnce(
            &WKWebView,
            &Retained<navigation::NavigationDelegate>,
            dialog::Begin,
            oneshot::Sender<Result<T>>,
        ) + Send
        + 'static,
    ) -> Result<T> {
        let start = dialog::Start::from_page();
        let begin = dialog::Begin::new(start.clone());
        let page = lifecycle::on_page(
            self.id,
            tab,
            operation,
            start.clone(),
            |_| {},
            move |view, delegate, reply| work(view, delegate, begin, reply),
        );
        dialog::unless_open(self.shown(tab), start, page).await
    }

    /// [`Self::staged`] for an agent's text input: the sign-in script marks
    /// what it types as the agent's, so a password an agent typed is not
    /// offered to save (#149). The mark ends with the input; a mark the end
    /// cannot reach, as behind a dialog, runs out on its own.
    async fn agent_input<T: Send + 'static>(
        &self,
        tab: &TabId,
        operation: &'static str,
        work: impl FnOnce(
            &WKWebView,
            &Retained<navigation::NavigationDelegate>,
            dialog::Begin,
            oneshot::Sender<Result<T>>,
        ) + Send
        + 'static,
    ) -> Result<T> {
        // An unmarked input only offers what a person would be offered.
        let _ = self.start_agent_input(tab).await;
        let result = self.staged(tab, operation, work).await;
        // Ended past an open dialog too: the page runs it once the dialog
        // closes, before the person can type there.
        lifecycle::on_view(self.id, tab, |view| {
            sign_in::mark_agent_input(view, false, |_| {});
        });
        result
    }

    async fn start_agent_input(&self, tab: &TabId) -> Result<()> {
        self.on_page(tab, "mark agent input", move |view, _, reply| {
            sign_in::mark_agent_input(view, true, move |marked| {
                let _ = reply.send(marked.map(|_| ()));
            });
        })
        .await
    }

    /// [`Self::on_page`] for a release: with a dialog open it may not reach
    /// the blocked page, so `blocked` decides what happens to the hold: a
    /// button's waits for the dialog's answer to send it, held keys go at
    /// once. Either way input after the answer starts with nothing held.
    async fn on_page_releasing<T: Send + 'static>(
        &self,
        tab: &TabId,
        operation: &'static str,
        blocked: fn(&WKWebView),
        work: impl FnOnce(
            &WKWebView,
            &Retained<navigation::NavigationDelegate>,
            oneshot::Sender<Result<T>>,
        ) + Send
        + 'static,
    ) -> Result<T> {
        let start = dialog::Start::default();
        let page = lifecycle::on_page(self.id, tab, operation, start.clone(), blocked, work);
        let released = dialog::until_opened(self.shown(tab), start, page).await;
        if matches!(
            released,
            Err(EngineError::DialogOpened(_) | EngineError::DialogOpen(_))
        ) {
            // The release may not have reached AppKit before the dialog
            // ended it.
            lifecycle::on_view(self.id, tab, blocked);
        }
        released
    }

    async fn navigate_tab(&self, tab: &TabId, operation: Navigation) -> Result<()> {
        lifecycle::navigate(self.id, tab, operation, false, self.shown(tab)).await
    }

    /// Maps `points` in the element behind `r`, offsets from its content
    /// box's corner (border box's with `border`) in CSS pixels (fractions
    /// of the box with `frac`), to viewport points from one reading, after
    /// scrolling them into view with `scroll`. A point the pointer cannot
    /// reach fails with [`EngineError::PointRefused`].
    pub async fn place(
        &self,
        tab: &TabId,
        r: &str,
        points: Vec<[f64; 2]>,
        border: bool,
        frac: bool,
        scroll: bool,
    ) -> Result<Placement> {
        let (r, windowed) = (r.to_owned(), self.windowed());
        self.on_page(tab, "place points", move |view, delegate, reply| {
            ensure_window(windowed, view);
            let delegate = delegate.clone();
            let revision = delegate.revision();
            let reference = r.clone();
            pointer::place(view, r, points, border, frac, scroll, move |placed| {
                // Points read from a document that was replaced meanwhile
                // belong to no page the pointer could reach.
                let placed = match placed {
                    Ok(_) if delegate.revision() != revision => {
                        Err(EngineError::StaleRef(reference))
                    }
                    Ok((points, frame)) => Ok(Placement {
                        points,
                        frame,
                        revision,
                    }),
                    Err(e) => Err(e),
                };
                let _ = reply.send(placed);
            });
        })
        .await
    }

    /// Sends one native mouse event to the tab's view and returns once the
    /// page has it.
    pub async fn mouse(&self, tab: &TabId, mouse: Mouse) -> Result<()> {
        self.mouse_in(tab, mouse, None).await
    }

    /// [`Self::mouse`] into the document at `revision` only: checked as
    /// the event is dispatched, so a document that replaced it after any
    /// earlier check never gets the event ([`EngineError::StaleRevision`]).
    pub async fn mouse_in(&self, tab: &TabId, mouse: Mouse, revision: Option<u64>) -> Result<()> {
        let windowed = self.windowed();
        let work = move |view: &WKWebView,
                         delegate: &Retained<navigation::NavigationDelegate>,
                         reply: oneshot::Sender<Result<()>>| {
            // A button is held only in a window: the rest of a drag whose view
            // left its window ends in `pointer::send`.
            if !matches!(mouse, Mouse::Up(_) | Mouse::Move { held: true, .. }) {
                ensure_window(windowed, view);
            }
            if revision.is_some_and(|r| r != delegate.revision()) {
                let _ = reply.send(Err(EngineError::StaleRevision(
                    "the page changed before the mouse event".into(),
                )));
                return;
            }
            pointer::send(view.retain(), mouse, move |r| {
                let _ = reply.send(r);
            });
        };
        if matches!(mouse, Mouse::Up(_)) {
            self.on_page_releasing(tab, "mouse", pointer::block_release, work)
                .await
        } else {
            self.on_page(tab, "mouse", work).await
        }
    }

    /// Releases the synthetic left button at the last point sent to the
    /// view; an HTML drag in progress ends without a drop. A detached view
    /// has already released it; so has one whose page a dialog blocks,
    /// without the page seeing the release.
    pub async fn release_pointer(&self, tab: &TabId) -> Result<()> {
        self.on_page_releasing(
            tab,
            "release pointer",
            pointer::block_release,
            |view, _, reply| {
                pointer::release(view.retain(), move |r| {
                    let _ = reply.send(r);
                });
            },
        )
        .await
    }

    /// Keeps `data`, base64, in the page as the next bytes of file `file`
    /// of `upload`, an id its caller chose. The input behind `r` must take
    /// `count` files, as for [`Context::upload`]. The page sees nothing until
    /// [`Self::upload_commit`].
    pub async fn upload_chunk(
        &self,
        tab: &TabId,
        r: &str,
        upload: u64,
        (count, file): (usize, usize),
        data: String,
    ) -> Result<()> {
        let (r, windowed) = (r.to_owned(), self.windowed());
        self.on_page(tab, "send a file", move |view, _, reply| {
            ensure_window(windowed, view);
            upload::chunk(view, r, upload, (count, file), &data, move |r| {
                let _ = reply.send(r);
            });
        })
        .await
    }

    /// Sets the file input behind `r` to `files`, built from the chunks
    /// `upload` sent, with `input` and `change`. Fails and sets nothing when
    /// a file's chunks do not add up to its size. A commit that ran counts
    /// as done, also when the page's handler then navigates.
    pub async fn upload_commit(
        &self,
        tab: &TabId,
        r: &str,
        upload: u64,
        files: Vec<UploadMeta>,
    ) -> Result<()> {
        let (r, windowed) = (r.to_owned(), self.windowed());
        self.on_page(tab, "set files", move |view, _, reply| {
            ensure_window(windowed, view);
            upload::commit(view, r, upload, &files, move |r| {
                let _ = reply.send(r);
            });
        })
        .await
    }

    /// Frees the chunks `upload` left in the page, without waiting for it: a
    /// page a dialog blocks frees them once the dialog closes.
    pub fn upload_discard(&self, tab: &TabId, upload: u64) {
        lifecycle::on_view(self.id, tab, move |view| upload::discard(view, upload));
    }

    /// The size of the views of tabs opened from now on: the app's page
    /// area, so showing a tab for the first time does not resize its page.
    pub fn set_page_size(
        &self,
        mtm: MainThreadMarker,
        size: objc2_foundation::NSSize,
    ) -> Result<()> {
        lifecycle::set_page_size(self.id, mtm, size)
    }

    /// Whether the app has the tab's view in a window: not detached, and
    /// not only parked for input ([`Self::park_for_input`]).
    pub async fn in_window(&self, tab: &TabId) -> Result<bool> {
        lifecycle::with_tab(self.id, tab, "read the view's window", |view, _, reply| {
            let _ = reply.send(Ok(!backstage::off_screen(view)));
        })
        .await
    }

    /// The current committed page metadata and latest load, including
    /// their update sequence.
    pub async fn tab_metadata(&self, tab: &TabId) -> Result<TabMetadata> {
        lifecycle::with_tab(self.id, tab, "read tab info", |view, delegate, reply| {
            let _ = reply.send(Ok(delegate.metadata(view)));
        })
        .await
    }

    /// Observe load progress, committed navigation, same-document changes
    /// and titles on native tabs, including changes initiated outside this
    /// context's calls. Each update is a full snapshot ordered by its
    /// sequence, so a reader that lags can catch up from `tab_metadata`.
    pub fn tab_updates(&self) -> broadcast::Receiver<(TabId, TabMetadata)> {
        self.metadata.subscribe()
    }

    /// The person's sign-ins on native tabs, with their passwords, and the
    /// login forms they show. They stay in this process: nothing relays them
    /// to the service.
    pub fn logins(&self) -> broadcast::Receiver<(TabId, LoginEvent)> {
        self.logins.subscribe()
    }

    /// Lends the app's saved logins to this context, so agents can fill them
    /// ([`Context::bind_login`], [`Context::fill_login`]); until then both
    /// are unsupported. The first call counts.
    pub fn lend_saved_logins(&self, saved: Arc<dyn SavedLogins>) {
        let _ = self.saved.set(saved);
    }

    fn saved_logins(&self) -> Result<&Arc<dyn SavedLogins>> {
        self.saved
            .get()
            .ok_or(EngineError::Unsupported(Capability::FillLogin))
    }

    /// Disposes of a native view whose hosted tab still exists. Any active
    /// pick emits its cancellation before the native view goes away. Returns
    /// what the tab recorded until then, and the passwords to hide once it is
    /// loaded again ([`Self::restore_passwords`]).
    pub async fn close_tab_for_sleep(&self, tab: &TabId) -> Result<(TabRecords, Passwords)> {
        self.bindings.lock().unwrap().forget_tab(tab);
        let closed = lifecycle::close_for_sleep(self.id, tab).await?;
        let passwords = closed.passwords.clone();
        Ok((closed.hidden(), passwords))
    }

    /// Hides `earlier` in what `tab` records, besides what its fields hold.
    pub async fn restore_passwords(&self, tab: &TabId, earlier: Passwords) -> Result<()> {
        lifecycle::restore_passwords(self.id, tab, earlier).await
    }

    /// Close an idle view only if it still shows the captured revision,
    /// is detached and has no playing media. The predicate runs on AppKit
    /// immediately before closing, with the latest committed URL. Returns the
    /// closed tab's last metadata and what [`Self::close_tab_for_sleep`] does.
    pub async fn close_idle_tab(
        &self,
        tab: &TabId,
        revision: u64,
        eligible: impl FnOnce(&str) -> bool + Send + 'static,
    ) -> Result<Option<(TabMetadata, (TabRecords, Passwords))>> {
        let closed = lifecycle::close_idle_tab(self.id, tab, revision, eligible).await?;
        Ok(closed.map(|(metadata, records)| {
            self.bindings.lock().unwrap().forget_tab(tab);
            let passwords = records.passwords.clone();
            (metadata, (records.hidden(), passwords))
        }))
    }

    /// Follow the visible outline in viewport points as the page scrolls.
    pub fn observe_outline(
        &self,
        mtm: MainThreadMarker,
        tab: &TabId,
        observer: std::rc::Weak<dyn Fn([f64; 4])>,
    ) -> Result<()> {
        lifecycle::observe_outline(self.id, mtm, tab, observer)
    }

    /// Gets an open tab's view on the AppKit thread so the host can size it,
    /// attach it to its own view hierarchy, or detach it again.
    ///
    /// The context owns navigation and the view's navigation delegate. Closing
    /// the tab or dropping the context detaches the view from its superview.
    pub fn view(&self, mtm: MainThreadMarker, tab: &TabId) -> Result<Retained<WKWebView>> {
        lifecycle::tab_view(self.id, mtm, tab)
    }
}

impl Drop for WebKitContext {
    fn drop(&mut self) {
        lifecycle::drop_context(self.id);
    }
}

impl Context for WebKitContext {
    /// Call it inside the Tokio runtime. A tab that a page opened only to
    /// download then closes, with [`TabEventKind::Closed`].
    fn set_app_requests(&self, apps: Arc<dyn AppRequests>) {
        lifecycle::set_apps(self.id, files::Apps::new(apps));
    }

    async fn open_tab(&self, url: Option<&str>) -> Result<TabId> {
        lifecycle::open_tab(self.id, url.unwrap_or("about:blank")).await
    }

    async fn tab_info(&self, tab: &TabId) -> Result<TabInfo> {
        self.tab_metadata(tab).await.map(|state| state.info)
    }

    async fn list_tabs(&self) -> Result<Vec<(TabId, TabInfo)>> {
        lifecycle::list_tabs(self.id).await
    }

    async fn close_tab(&self, tab: &TabId) -> Result<()> {
        let closed = lifecycle::close_tab(self.id, tab).await;
        // A refused close leaves the tab as it was.
        if !matches!(closed, Err(EngineError::UnderHumanControl(_))) {
            self.bindings.lock().unwrap().forget_tab(tab);
        }
        closed
    }

    async fn navigate(&self, tab: &TabId, url: &str) -> Result<()> {
        self.navigate_tab(tab, Navigation::Url(url.into())).await
    }

    async fn set_viewport(&self, tab: &TabId, viewport: Option<Viewport>) -> Result<()> {
        lifecycle::set_viewport(self.id, tab, viewport).await
    }

    async fn back(&self, tab: &TabId) -> Result<()> {
        self.navigate_tab(tab, Navigation::Back).await
    }

    async fn forward(&self, tab: &TabId) -> Result<()> {
        self.navigate_tab(tab, Navigation::Forward).await
    }

    async fn reload(&self, tab: &TabId) -> Result<()> {
        self.navigate_tab(tab, Navigation::Reload).await
    }

    async fn dialog(&self, tab: &TabId) -> Result<Option<Dialog>> {
        Ok(self.identified_dialog(tab).await?.map(|(_, dialog)| dialog))
    }

    async fn identified_dialog(&self, tab: &TabId) -> Result<Option<(u64, Dialog)>> {
        lifecycle::dialog(self.id, tab).await
    }

    async fn answer_dialog(&self, tab: &TabId, accept: bool, text: Option<&str>) -> Result<()> {
        lifecycle::answer_dialog(self.id, tab, None, accept, text.map(str::to_owned)).await
    }

    async fn answer_identified_dialog(
        &self,
        tab: &TabId,
        id: u64,
        accept: bool,
        text: Option<&str>,
    ) -> Result<()> {
        lifecycle::answer_dialog(self.id, tab, Some(id), accept, text.map(str::to_owned)).await
    }

    async fn stop(&self, tab: &TabId) -> Result<()> {
        let check = StartCheck::current();
        lifecycle::with_tab(self.id, tab, "stop", move |view, delegate, reply| {
            let _ = reply.send(check.run().map(|()| delegate.stop(view)));
        })
        .await
    }

    async fn snapshot(&self, tab: &TabId) -> Result<PageSnapshot> {
        let snapshot = self.projected(tab, None, false).await?;
        let held = lifecycle::passwords(self.id, tab, snapshot.fields.clone()).await?;
        Ok(snapshot.without(held))
    }

    async fn snapshot_root(&self, tab: &TabId, r: &str) -> Result<PageSnapshot> {
        let snapshot = self.projected(tab, Some(r), false).await?;
        let held = lifecycle::passwords(self.id, tab, snapshot.fields.clone()).await?;
        Ok(snapshot.without(held))
    }

    async fn snapshot_with_revealed_passwords(
        &self,
        tab: &TabId,
        root: Option<&str>,
    ) -> Result<PageSnapshot> {
        let shown = self.projected(tab, root, true).await?;
        Ok(PageSnapshot {
            url: shown.url,
            text: shown.text,
            revision: shown.revision,
            held: None,
        })
    }

    async fn screenshot(&self, tab: &TabId, area: &Area) -> Result<Screenshot> {
        let shot = self.capture(tab, area.clone(), false).await?;
        Ok(Screenshot {
            png: shot.png,
            revision: shot.revision,
            element: None,
            geometry: shot.geometry,
        })
    }

    async fn click(&self, tab: &TabId, r: &str) -> Result<()> {
        let (r, windowed) = (r.to_owned(), self.windowed());
        self.staged(tab, "click", move |view, _, begin, reply| {
            ensure_window(windowed, view);
            let (since, view) = (Since::now(view), view.retain());
            page::first_input(
                &view.clone(),
                begin,
                r.clone(),
                Action::Reach,
                move |reached| {
                    // A focus handler's dialog ended the call: no click follows.
                    if since.dialog_opened() {
                        return;
                    }
                    if let Err(e) = reached {
                        let _ = reply.send(Err(e));
                        return;
                    }
                    ensure_window(windowed, &view);
                    let click = Action::Click(keys::held_modifiers(&view));
                    page::input(&view, r, click, move |r| {
                        let _ = reply.send(r);
                    });
                },
            );
        })
        .await
    }

    async fn type_text(&self, tab: &TabId, r: &str, text: &str) -> Result<()> {
        let (r, text) = (r.to_owned(), text.to_owned());
        let windowed = self.windowed();
        self.agent_input(tab, "type text", move |view, _, begin, reply| {
            ensure_window(windowed, view);
            let (since, view) = (Since::now(view), view.retain());
            page::first_input(
                &view.clone(),
                begin,
                r.clone(),
                Action::Focus,
                move |focused| {
                    // A focus handler's dialog ended the call: no text follows.
                    if since.dialog_opened() {
                        return;
                    }
                    if let Err(e) = focused {
                        let _ = reply.send(Err(e));
                        return;
                    }
                    ensure_window(windowed, &view);
                    // The field already has focus, so no focus handler runs again.
                    page::input(&view, r, Action::Type(text), move |r| {
                        let _ = reply.send(r);
                    });
                },
            );
        })
        .await
    }

    async fn press(&self, tab: &TabId, r: Option<&str>, key: &Chord) -> Result<()> {
        let (r, key) = (r.map(str::to_owned), key.clone());
        let windowed = self.windowed();
        self.agent_input(tab, "press", move |view, _, begin, reply| {
            ensure_window(windowed, view);
            let (view, since) = (view.retain(), Since::now(view));
            let finish = move |r| {
                let _ = reply.send(r);
            };
            // Focusing and arming run script first: a dialog may have ended
            // the call, or the view left its window, by the time the
            // keydown goes.
            let ready = {
                let since = since.clone();
                move |view: &WKWebView| {
                    if since.dialog_opened() {
                        return Err(EngineError::Engine("a dialog ended the press".into()));
                    }
                    ensure_window(windowed, view);
                    Ok(())
                }
            };
            match r {
                None => {
                    begin.now();
                    keys::press(view, key, ready, finish);
                }
                Some(r) => {
                    page::first_input(&view.clone(), begin, r, Action::Focus, move |focused| {
                        // A focus handler's dialog ended the call: no key follows.
                        if since.dialog_opened() {
                            return;
                        }
                        match focused {
                            Ok(()) => keys::press(view, key, ready, finish),
                            Err(e) => finish(Err(e)),
                        }
                    })
                }
            }
        })
        .await
    }

    async fn key_down(&self, tab: &TabId, key: &HeldKey) -> Result<()> {
        let (held, windowed) = (key.clone(), self.windowed());
        let pressed = self
            .agent_input(tab, "key down", move |view, _, begin, reply| {
                ensure_window(windowed, view);
                let (view, since) = (view.retain(), Since::now(view));
                let ready = move |view: &WKWebView| {
                    if since.dialog_opened() {
                        return Err(EngineError::Engine("a dialog ended the key down".into()));
                    }
                    ensure_window(windowed, view);
                    Ok(())
                };
                begin.now();
                keys::down(view, held, ready, move |r| {
                    let _ = reply.send(r);
                });
            })
            .await;
        if pressed.is_err() {
            // The key may have reached the page before the call failed.
            let code = key.key.code.clone();
            lifecycle::on_view(self.id, tab, move |view| {
                keys::up(view.retain(), &code, |_| {});
            });
        }
        pressed
    }

    async fn key_up(&self, tab: &TabId, key: &HeldKey) -> Result<()> {
        let code = key.key.code.clone();
        self.staged(tab, "key up", move |view, _, begin, reply| {
            begin.now();
            keys::up(view.retain(), &code, move |r| {
                let _ = reply.send(r);
            });
        })
        .await
    }

    async fn release_keys(&self, tab: &TabId) -> Result<()> {
        // The button first: it comes up with the modifiers still held.
        let button = self.release_pointer(tab).await;
        let keys = self
            .on_page_releasing(tab, "release keys", keys::release_now, |view, _, reply| {
                keys::release(view.retain(), move |r| {
                    let _ = reply.send(r);
                });
            })
            .await;
        match button.and(keys) {
            // A tab that is gone holds nothing, and a dialog leaves nothing
            // held either: the releases are sent without the page's answer.
            Err(
                EngineError::UnknownTab(_)
                | EngineError::DialogOpen(_)
                | EngineError::DialogOpened(_),
            ) => Ok(()),
            released => released,
        }
    }

    /// Selects the field's text and replaces it with native text input, so
    /// the page sees trusted `beforeinput` and `input` events.
    async fn fill(&self, tab: &TabId, r: &str, text: &str) -> Result<String> {
        let (r, text) = (r.to_owned(), text.to_owned());
        let windowed = self.windowed();
        self.agent_input(tab, "fill", move |view, delegate, begin, reply| {
            ensure_window(windowed, view);
            let (since, view, delegate) = (Since::now(view), view.retain(), delegate.clone());
            let revision = delegate.revision();
            let select = move |view: Retained<WKWebView>, r: String, selected: Result<()>| {
                // Selecting runs script: the view may have left its window
                // before the text goes.
                if let Err(e) = selected {
                    let _ = reply.send(Err(e));
                    return;
                }
                ensure_window(windowed, &view);
                let read_back = move |view: Retained<WKWebView>, edited: Result<()>| {
                    if let Err(e) = edited {
                        let _ = reply.send(Err(e));
                        return;
                    }
                    page::field_value(&view, r.clone(), move |value| {
                        let value = match value {
                            Ok(_) if delegate.revision() != revision => {
                                Err(EngineError::StaleRef(r))
                            }
                            other => other,
                        };
                        let _ = reply.send(value);
                    });
                };
                if text.is_empty() {
                    // Inserting nothing leaves the selection; deleting it is
                    // the browser's own edit, with its input events.
                    keys::delete_selection(view.clone(), move |r| read_back(view, r));
                } else {
                    keys::insert_text(view.clone(), &text, move |r| read_back(view, r));
                }
            };
            // Focus first, then select: a focus handler's dialog ends the
            // call before the engine selects or edits anything.
            page::first_input(
                &view.clone(),
                begin,
                r.clone(),
                Action::Reach,
                move |reached| {
                    if since.dialog_opened() {
                        return;
                    }
                    if let Err(e) = reached {
                        select(view, r, Err(e));
                        return;
                    }
                    let target = view.clone();
                    page::input(&target, r.clone(), Action::Select, move |selected| {
                        // A select handler's dialog ended the call: no text follows.
                        if since.dialog_opened() {
                            return;
                        }
                        select(view, r, selected);
                    });
                },
            );
        })
        .await
    }

    /// Binds the password, username or email field in the sign-in bridge's
    /// world and notes the tab, origin, kind and document revision it was
    /// bound at.
    async fn bind_login(&self, tab: &TabId, r: &str) -> Result<LoginBinding> {
        let saved = self.saved_logins()?;
        let r = r.to_owned();
        let (revision, binding, origin, field) = self
            .on_page(tab, "bind login", move |view, delegate, reply| {
                let (delegate, revision) = (delegate.clone(), delegate.revision());
                page::bind_login(view, r.clone(), move |bound| {
                    let bound = match bound {
                        // A script that replaced the document leaves no field.
                        Ok(_) if delegate.revision() != revision => Err(EngineError::StaleRef(r)),
                        other => other,
                    };
                    let _ =
                        reply
                            .send(bound.map(|(binding, origin, field)| {
                                (revision, binding, origin, field)
                            }));
                });
            })
            .await?;
        let usernames = saved.usernames(&origin);
        // With no saved login the agent's call ends here: nothing fills.
        if !usernames.is_empty() {
            let bound = Bound {
                tab: tab.clone(),
                origin: origin.clone(),
                field,
                revision,
            };
            self.bindings.lock().unwrap().add(binding.clone(), bound);
        }
        Ok(LoginBinding {
            binding,
            site: saved.site(&origin),
            usernames,
            origin,
            field,
        })
    }

    /// Reads the password from the app's store and fills it into a bound
    /// password field, or fills only the username into a bound username
    /// field, without reading the password: a changed tab, origin or document, or a field that is no
    /// longer the connected one, fails with [`EngineError::StaleRef`] and
    /// fills nothing. The binding ends with the call.
    async fn fill_login(&self, tab: &TabId, binding: &str, username: &str) -> Result<()> {
        let saved = self.saved_logins()?;
        let held = self.bindings.lock().unwrap().take(binding, tab);
        let stale = || EngineError::StaleRef(binding.to_owned());
        let held = held.ok_or_else(stale)?;
        let password = match held.field {
            LoginField::Password => saved
                .password(&held.origin, username)
                .ok_or_else(|| EngineError::Engine("the saved login is gone".into()))?,
            LoginField::Username => {
                if !saved.usernames(&held.origin).iter().any(|u| u == username) {
                    return Err(EngineError::Engine("the saved login is gone".into()));
                }
                String::new()
            }
        };
        let windowed = self.windowed();
        let (name, username) = (binding.to_owned(), username.to_owned());
        let filled = self
            .on_page(tab, "fill login", move |view, delegate, reply| {
                ensure_window(windowed, view);
                if delegate.revision() != held.revision {
                    let _ = reply.send(Err(EngineError::StaleRef(name.clone())));
                    return;
                }
                let origin = held.origin;
                sign_in::fill_bound(
                    view,
                    (&name, &origin),
                    (&username, &password),
                    move |filled| {
                        let _ = reply.send(filled);
                    },
                );
            })
            .await?;
        if filled { Ok(()) } else { Err(stale()) }
    }

    /// Sets the option from the isolated world and fires synthetic `input`
    /// and `change` events, as the Chromium engine does.
    async fn select_option(&self, tab: &TabId, r: &str, option: &str) -> Result<SelectedOption> {
        let (r, option) = (r.to_owned(), option.to_owned());
        let windowed = self.windowed();
        self.staged(tab, "select option", move |view, delegate, begin, reply| {
            ensure_window(windowed, view);
            let (delegate, revision) = (delegate.clone(), delegate.revision());
            let (since, view) = (Since::now(view), view.retain());
            page::first_input(
                &view.clone(),
                begin,
                r.clone(),
                Action::FocusSelect,
                move |focused| {
                    // A focus handler's dialog ended the call: no option is chosen.
                    if since.dialog_opened() {
                        return;
                    }
                    if let Err(e) = focused {
                        let _ = reply.send(Err(e));
                        return;
                    }
                    ensure_window(windowed, &view);
                    page::select_option(&view, r.clone(), &option, move |selected| {
                        // A change handler that replaced the document leaves no
                        // select to report.
                        let selected = match selected {
                            Ok(_) if delegate.revision() != revision => {
                                Err(EngineError::StaleRef(r))
                            }
                            other => other,
                        };
                        let _ = reply.send(selected);
                    });
                },
            );
        })
        .await
    }

    /// A synthetic `paste` event from the isolated world, then native text
    /// input unless the page cancelled it, as the Chromium engine does.
    async fn paste(&self, tab: &TabId, r: Option<&str>, text: &str) -> Result<()> {
        let (r, text) = (r.map(str::to_owned), text.to_owned());
        let windowed = self.windowed();
        self.agent_input(tab, "paste", move |view, delegate, begin, reply| {
            ensure_window(windowed, view);
            let (since, view, delegate) = (Since::now(view), view.retain(), delegate.clone());
            let revision = delegate.revision();
            let (target, focus) = (r.clone(), view.clone());
            let send = move |focused: Result<()>| {
                // A focus handler's dialog ended the call: no paste follows.
                if since.dialog_opened() {
                    return;
                }
                // Focusing ran page script: the event must not carry the
                // text into a page the caller never saw.
                let focused = match focused {
                    Ok(()) if delegate.revision() != revision => Err(paste_page_changed(r.clone())),
                    focused => focused,
                };
                if let Err(e) = focused {
                    let _ = reply.send(Err(e));
                    return;
                }
                ensure_window(windowed, &view);
                let payload = text.clone();
                page::paste_event(&view.clone(), &payload, move |insert| {
                    // A paste handler's dialog ended the call: no text follows.
                    if since.dialog_opened() {
                        return;
                    }
                    // A handler that replaced the document gets no text: it
                    // would land in a page the caller never saw.
                    let insert = match insert {
                        Ok(_) if delegate.revision() != revision => Err(paste_page_changed(r)),
                        insert => insert,
                    };
                    ensure_window(windowed, &view);
                    match insert {
                        // A paste the page handled itself inserts nothing
                        // more, as in a browser; neither does an empty one.
                        Ok(true) if !text.is_empty() => keys::insert_text(view, &text, move |r| {
                            let _ = reply.send(r);
                        }),
                        other => {
                            let _ = reply.send(other.map(drop));
                        }
                    }
                });
            };
            match target {
                None => {
                    begin.now();
                    send(Ok(()));
                }
                Some(target) => page::first_input(&focus, begin, target, Action::Focus, send),
            }
        })
        .await
    }

    async fn upload(&self, tab: &TabId, r: &str, files: &[UploadFile]) -> Result<()> {
        /// Frees the page's chunks, also when the caller goes away. After a
        /// commit there are none left.
        struct Discard<'a>(&'a WebKitContext, &'a TabId, u64);
        impl Drop for Discard<'_> {
            fn drop(&mut self) {
                self.0.upload_discard(self.1, self.2);
            }
        }
        static UPLOADS: AtomicU64 = AtomicU64::new(0);
        let upload = UPLOADS.fetch_add(1, Ordering::Relaxed);
        let _discard = Discard(self, tab, upload);
        for (i, file) in files.iter().enumerate() {
            for chunk in file.bytes.chunks(UPLOAD_CHUNK) {
                let data = base64::engine::general_purpose::STANDARD.encode(chunk);
                self.upload_chunk(tab, r, upload, (files.len(), i), data)
                    .await?;
            }
        }
        let files = files
            .iter()
            .map(|f| UploadMeta {
                name: f.name.clone(),
                mime: f.mime.clone(),
                size: f.bytes.len() as u64,
            })
            .collect();
        self.upload_commit(tab, r, upload, files).await
    }

    fn events(&self) -> Result<broadcast::Receiver<TabEvent>> {
        Ok(self.events.subscribe())
    }

    async fn pick_start(&self, tab: &TabId) -> Result<()> {
        self.on_page(tab, "start pick", |view, delegate, reply| {
            delegate
                .picker()
                .start(view, delegate.revision(), false, reply);
        })
        .await
    }

    async fn pick_start_with_revealed_passwords(&self, tab: &TabId) -> Result<()> {
        self.on_page(tab, "start pick", |view, delegate, reply| {
            delegate
                .picker()
                .start(view, delegate.revision(), true, reply);
        })
        .await
    }

    async fn pick_cancel(&self, tab: &TabId) -> Result<()> {
        let ended = lifecycle::with_tab(self.id, tab, "cancel pick", |view, delegate, reply| {
            let _ = reply.send(Ok(delegate.picker().end(view)));
        });
        if !ended.await? {
            return Ok(());
        }
        // Scripts run in order: this one ends once the overlay is gone. Behind
        // a dialog both wait for its answer, and the caller does not.
        let removed = self.on_page(tab, "cancel pick", |view, _, reply| {
            page::evaluate_script(view, "'ok'", move |result| {
                let _ = reply.send(result.map(drop));
            });
        });
        match removed.await {
            Err(EngineError::DialogOpen(_) | EngineError::DialogOpened(_)) => Ok(()),
            removed => removed,
        }
    }

    async fn has_picked_ref(&self, tab: &TabId, reference: &str, revision: u64) -> Result<bool> {
        let reference = reference.to_owned();
        lifecycle::with_tab(
            self.id,
            tab,
            "check picked ref",
            move |_, delegate, reply| {
                let issued = delegate.revision() == revision
                    && delegate.picker().has_picked_ref(&reference, revision);
                let _ = reply.send(Ok(issued));
            },
        )
        .await
    }

    async fn picked_anchor(
        &self,
        tab: &TabId,
        reference: &str,
        revision: u64,
    ) -> Result<Option<String>> {
        let reference = reference.to_owned();
        lifecycle::with_tab(
            self.id,
            tab,
            "read picked anchor",
            move |_, delegate, reply| {
                let anchor = (delegate.revision() == revision)
                    .then(|| delegate.picker().picked_anchor(&reference, revision))
                    .flatten();
                let _ = reply.send(Ok(anchor));
            },
        )
        .await
    }

    async fn find_anchor(&self, tab: &TabId, anchor: &str) -> Result<Option<String>> {
        let anchor = anchor.to_owned();
        self.on_page(
            tab,
            "find anchor",
            move |view, delegate, reply| match kept::whole(&anchor, None) {
                Some(anchor) => page::find_anchor(view, delegate.clone(), &anchor, reply),
                None => drop(reply.send(Ok(None))),
            },
        )
        .await
    }

    async fn lookup_anchor(
        &self,
        tab: &TabId,
        anchor: &str,
    ) -> Result<clast_browser_engine::AnchorMatch> {
        let anchor = anchor.to_owned();
        self.on_page(tab, "look up anchor", move |view, delegate, reply| {
            let url = delegate.metadata(view).info.url;
            match kept::whole(&anchor, Some(&url)) {
                Some(anchor) => page::lookup_anchor(view, delegate.clone(), &anchor, reply),
                None => drop(reply.send(Ok(AnchorMatch::Missing))),
            }
        })
        .await
    }

    async fn console(&self, tab: &TabId) -> Result<Recorded<ConsoleMessage>> {
        let records = lifecycle::records(self.id, tab).await?;
        Ok(Recorded {
            entries: records.hidden().console,
            missed_events: false,
        })
    }

    async fn network(&self, tab: &TabId) -> Result<Recorded<NetworkRequest>> {
        let records = lifecycle::records(self.id, tab).await?.hidden();
        Ok(Recorded {
            entries: records
                .network
                .ok_or(EngineError::Unsupported(Capability::Network))?,
            missed_events: false,
        })
    }

    async fn response_body(
        &self,
        tab: &TabId,
        request: &str,
        max_bytes: usize,
    ) -> Result<ResponseBody> {
        let id = request.to_owned();
        let (target, passwords) =
            lifecycle::network_record(self.id, tab, Capability::Network, move |net, revision| {
                net.body_target(&id, revision)
            })
            .await?;
        let passwords = passwords.values();
        self.on_page(tab, "read a response body", move |view, delegate, reply| {
            bodies::read(
                view,
                target,
                delegate.revision_cell(),
                passwords,
                max_bytes,
                reply,
            );
        })
        .await
    }

    async fn request_details(&self, tab: &TabId, request: &str) -> Result<RequestDetails> {
        let request = request.to_owned();
        let (mut details, passwords) =
            lifecycle::network_record(self.id, tab, Capability::RequestDetails, move |net, _| {
                net.details(&request)
            })
            .await?;
        shown::traffic::hide_details(&mut details, &passwords.values());
        Ok(details)
    }

    async fn traffic_point(&self, tab: &TabId) -> Result<TrafficPoint> {
        lifecycle::network_record(self.id, tab, Capability::Traffic, |net, revision| {
            Ok(net.point(revision))
        })
        .await
        .map(|(point, _)| point)
    }

    async fn network_since(&self, tab: &TabId, since: Option<TrafficPoint>) -> Result<Traffic> {
        let (mut traffic, passwords) =
            lifecycle::network_record(self.id, tab, Capability::Traffic, move |net, revision| {
                net.since(revision, since)
            })
            .await?;
        let passwords = passwords.values();
        if !passwords.is_empty() {
            for entry in &mut traffic.recorded.entries {
                shown::traffic::hide_request(entry, &passwords);
            }
        }
        Ok(traffic)
    }

    async fn brief_traffic(
        &self,
        tab: &TabId,
        credential_header: fn(&str) -> bool,
    ) -> Result<BriefTraffic> {
        let (mut brief, passwords) =
            lifecycle::network_record(self.id, tab, Capability::Traffic, move |net, revision| {
                Ok(net.brief(revision, credential_header))
            })
            .await?;
        shown::traffic::hide_brief(&mut brief, &passwords.values());
        Ok(brief)
    }

    async fn locate(&self, tab: &TabId, selector: &str) -> Result<Option<Located>> {
        let selector = selector.to_owned();
        self.on_page(tab, "locate", move |view, delegate, reply| {
            page::locate(view, delegate.clone(), selector, reply);
        })
        .await
    }

    async fn is_visible(&self, tab: &TabId, r: &str) -> Result<bool> {
        let r = r.to_owned();
        self.on_page(tab, "check visibility", move |view, delegate, reply| {
            page::is_visible(view, delegate.clone(), r, reply);
        })
        .await
    }

    async fn describe(&self, tab: &TabId, r: &str) -> Result<Described> {
        let r = r.to_owned();
        // Guarded like any page call: a dialog that opens meanwhile ends it
        // rather than leaving it, and the tab's queue, waiting on the answer.
        let read = self
            .on_page(tab, "describe", move |view, delegate, reply| {
                page::describe(view, delegate.clone(), r, reply);
            })
            .await?;
        let passwords = lifecycle::passwords(self.id, tab, read.held).await?;
        Ok(shown::hide_described(read.described, read.cut, &passwords))
    }

    async fn inspect(
        &self,
        tab: &TabId,
        target: &InspectTarget,
        options: &InspectOptions,
    ) -> Result<Option<Inspected>> {
        let (target, options) = (target.clone(), options.clone());
        let found = self.on_page(tab, "inspect", move |view, delegate, reply| {
            page::inspect(view, delegate.clone(), target, &options, reply);
        });
        // The page's script hides what a field holds now, and a snapshot gave
        // the name.
        let found = found.await?;
        let held = lifecycle::passwords(self.id, tab, Vec::new()).await?;
        Ok(found.map(|found| hide_inspected(found, &held)))
    }

    async fn hidden_by_app(&self, tab: &TabId, texts: &[ShownText]) -> Result<Option<Vec<String>>> {
        let held = lifecycle::passwords(self.id, tab, Vec::new()).await?;
        Ok(Some(texts.iter().map(|t| hide_shown(t, &held)).collect()))
    }

    async fn set_overlay(
        &self,
        tab: &TabId,
        layer: &str,
        revision: u64,
        items: &[clast_browser_engine::OverlayItem],
    ) -> Result<clast_browser_engine::OverlayPlacement> {
        if items.is_empty() {
            self.clear_overlay(tab, layer).await?;
            return Ok(Default::default());
        }
        let script = page::overlay_script(layer, items);
        self.on_page(tab, "set overlay", move |view, delegate, reply| {
            if revision != delegate.revision() {
                let _ = reply.send(Err(EngineError::StaleRevision("the page changed".into())));
                return;
            }
            let delegate = delegate.clone();
            page::evaluate_script(view, &script, move |result| {
                let result = result.and_then(|json| {
                    if revision != delegate.revision() {
                        return Err(EngineError::StaleRevision("the page changed".into()));
                    }
                    clast_browser_engine::from_page_json(&json).map_err(|error| {
                        EngineError::Engine(format!("could not place overlay: {error}"))
                    })
                });
                let _ = reply.send(result);
            });
        })
        .await
    }

    async fn clear_overlay(&self, tab: &TabId, layer: &str) -> Result<()> {
        let script = page::overlay_script(layer, &[]);
        lifecycle::with_tab(self.id, tab, "clear overlay", move |view, _, reply| {
            // Queue cleanup even if a dialog delays WebKit's evaluation.
            page::evaluate_script(view, &script, move |result| {
                let _ = reply.send(result.map(drop));
            });
        })
        .await
    }

    async fn set_markers(
        &self,
        tab: &TabId,
        revision: Option<u64>,
        markers: &[MarkerTarget],
    ) -> Result<MarkerPlacement> {
        let stale = || EngineError::StaleRevision("the page changed".into());
        if markers.is_empty() {
            // Also under a dialog: the badges are the view's, not the page's.
            return lifecycle::with_tab(
                self.id,
                tab,
                "clear markers",
                move |view, delegate, reply| {
                    let current = revision.is_none_or(|r| r == delegate.revision());
                    if current {
                        delegate.picker().remove_markers(view);
                    }
                    let cleared = current.then(MarkerPlacement::default);
                    let _ = reply.send(cleared.ok_or_else(stale));
                },
            )
            .await;
        }
        let markers = markers.to_vec();
        self.on_page(tab, "set markers", move |view, delegate, reply| {
            if revision.is_some_and(|r| r != delegate.revision()) {
                let _ = reply.send(Err(stale()));
                return;
            }
            delegate.picker().set_markers(view, &markers, reply);
        })
        .await
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn bound(tab: &str, revision: u64) -> Bound {
        Bound {
            tab: TabId(tab.into()),
            origin: "https://example.com".into(),
            field: LoginField::Password,
            revision,
        }
    }

    #[test]
    fn a_tab_keeps_a_few_bindings_and_drops_the_oldest() {
        let mut bindings = Bindings::default();
        bindings.add("other".into(), bound("t2", 1));
        for n in 0..=BINDINGS_PER_TAB {
            bindings.add(format!("b{n}"), bound("t1", 1));
        }
        let t1 = TabId("t1".into());
        assert!(bindings.take("b0", &t1).is_none());
        assert!(bindings.take("b1", &t1).is_some());
        // Another tab's binding is not the first tab's to take or lose.
        assert!(bindings.take("other", &t1).is_none());
        assert_eq!(bindings.0.len(), BINDINGS_PER_TAB);
    }

    #[test]
    fn a_new_document_or_a_closed_tab_ends_bindings() {
        let (t1, t2) = (TabId("t1".into()), TabId("t2".into()));
        let mut bindings = Bindings::default();
        bindings.add("old".into(), bound("t1", 1));
        bindings.add("kept".into(), bound("t2", 1));
        bindings.add("new".into(), bound("t1", 2));
        assert!(bindings.take("old", &t1).is_none());
        bindings.forget_tab(&t1);
        assert!(bindings.take("new", &t1).is_none());
        assert!(bindings.take("kept", &t2).is_some());
    }
}
