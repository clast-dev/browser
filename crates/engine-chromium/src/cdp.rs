//! A minimal CDP client over `--remote-debugging-pipe`: Chromium reads
//! NUL-terminated JSON commands on fd 3 and writes replies and events on fd 4.
//! On Windows `--remote-debugging-io-pipes` names the two handles instead.
//! The service holds the only connection; no debugging port is opened.

use std::collections::{HashMap, HashSet};
use std::io::{self, BufRead, BufReader, Read, Write};
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock, Weak, mpsc as std_mpsc};
use std::time::{Duration, Instant};

use clast_browser_engine::NetworkConditions;
use clast_browser_engine::passwords::{self, Passwords};
use clast_browser_engine::request_rules::Rules;
use clast_browser_engine::{CONTROL, Dialog, DialogKind, META, SHIFT, replace_lone_surrogates};
use serde_json::{Value, json};
use tokio::sync::{broadcast, mpsc, oneshot, watch};

use crate::evidence::Log;
use crate::note_watch;
use crate::service_workers::{self, ServiceWorkers};
use crate::test_setup;
use crate::{network_conditions, request_rules, site_data};

#[derive(Debug, Clone)]
pub struct Event {
    pub session: Option<String>,
    pub method: String,
    pub params: Value,
}

/// A CDP error reply, the browser having gone away, or no reply in time.
#[derive(Debug, Clone)]
pub struct CdpError {
    pub message: String,
    pub timed_out: bool,
    /// The browser is gone: its pipe closed before the reply.
    pub exited: bool,
    /// The call's session detached before the reply: its page closed, or
    /// another client took the session over. Chromium may drop the reply
    /// then, so the call fails at once instead of at its deadline (#705).
    pub detached: bool,
    /// The renderer behind the call's session died and no load has started
    /// another, so nothing answers for the page (#660).
    pub crashed: bool,
    /// Chromium holds the call back for good ([`Cdp::hold_stuck`]).
    pub stuck: bool,
}

impl CdpError {
    pub(crate) fn new(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
            timed_out: false,
            exited: false,
            detached: false,
            crashed: false,
            stuck: false,
        }
    }

    fn crashed() -> Self {
        Self {
            crashed: true,
            ..Self::new("the page crashed")
        }
    }

    fn stuck() -> Self {
        Self {
            stuck: true,
            ..Self::new(
                "the page is stuck in a script; close the tab, or end a recording, trace or live \
                 view that holds it",
            )
        }
    }

    fn exited(message: &str) -> Self {
        Self {
            exited: true,
            ..Self::new(message)
        }
    }
}

type Reply = Result<Value, CdpError>;

/// Runs on a reply that arrives after its caller gave up, so a resource the
/// browser created anyway (a target) can still be released.
pub type Late = Box<dyn FnOnce(Value) + Send>;

enum Waiter {
    Caller(oneshot::Sender<Reply>),
    Abandoned(Late),
    /// Runs if the browser refuses the command.
    Refused(Box<dyn FnOnce() + Send>),
    /// Runs once the browser has answered the command.
    Answered(Box<dyn FnOnce() + Send>),
}

/// Set the page's size, or end that.
const SIZES: [&str; 2] = [
    "Emulation.setDeviceMetricsOverride",
    "Emulation.clearDeviceMetricsOverride",
];

/// A call waiting for its reply, with the session it was sent on.
struct Entry {
    session: Option<String>,
    /// Only the page's renderer can answer it ([`needs_renderer`]).
    in_renderer: bool,
    /// One of [`SIZES`]. Chromium answers those at once without a renderer,
    /// but not at all if the renderer dies before it has the size.
    sizes: bool,
    waiter: Waiter,
}

#[derive(Default)]
struct Calls {
    waiting: HashMap<u64, Entry>,
    /// The sessions whose renderer died and is not replaced yet.
    crashed: HashSet<String>,
    /// The sessions [`Cdp::hold_stuck`] named.
    stuck: HashSet<String>,
}

impl Calls {
    /// Ends the calls `ended` picks with `error`.
    fn fail(&mut self, error: &CdpError, ended: impl Fn(&Entry) -> bool) {
        for (_, entry) in self.waiting.extract_if(|_, e| ended(e)) {
            if let Waiter::Caller(tx) = entry.waiter {
                let _ = tx.send(Err(error.clone()));
            }
        }
    }
}

/// Whether only a page's renderer can answer `method`. Once that died,
/// Chromium holds such a call until the tab loads a page again and then fails
/// it, and claims that a key press worked. The rest is what the browser
/// process answers without one, checked on Chromium 157.
fn needs_renderer(method: &str) -> bool {
    let (domain, command) = method.split_once('.').unwrap_or((method, ""));
    match domain {
        "Browser" | "Fetch" | "IO" | "Security" | "Storage" | "Target" | "Tracing" => false,
        "Page" => !matches!(
            command,
            "getNavigationHistory"
                | "handleJavaScriptDialog"
                | "navigate"
                | "navigateToHistoryEntry"
                | "reload"
                | "resetNavigationHistory"
                | "screencastFrameAck"
                | "setWebLifecycleState"
                | "startScreencast"
                | "stopLoading"
                | "stopScreencast"
        ),
        "Emulation" => !matches!(
            command,
            "clearDeviceMetricsOverride" | "setDeviceMetricsOverride"
        ),
        _ => true,
    }
}

/// Whether Chromium holds `method` back while the page's next document waits
/// for a renderer that is stuck.
fn needs_free_renderer(method: &str) -> bool {
    needs_renderer(method)
        || matches!(
            method,
            "Page.navigate" | "Page.navigateToHistoryEntry" | "Page.reload"
        )
}

/// In-flight calls by id; `None` once the browser is gone, so a late call
/// fails at once instead of waiting for a reply that never comes. The reader
/// delivers a reply while holding this lock, so a caller that times out can
/// tell "no reply yet" from "reply already delivered".
type Pending = Arc<Mutex<Option<Calls>>>;

/// Events of one method in one session that go to their own receiver
/// instead of the broadcast (see [`Cdp::route`]).
type Routes = Arc<Mutex<HashMap<(String, String), mpsc::UnboundedSender<Value>>>>;
/// What the pipe reader keeps per page session, before any subscriber
/// could lag past it: the document count, the open dialog and whether
/// another document is on its way.
type Revisions = Arc<Mutex<HashMap<String, Tracked>>>;

type Opening = Arc<watch::Sender<Awaited>>;

#[derive(Default)]
struct Awaited {
    /// The loader of the document the main frame waits for, if it waits.
    loader: Option<String>,
    /// The address of the last document it began to wait for.
    url: String,
    /// How many documents it began to wait for. A receiver sees only the
    /// latest value, and one that got no time to run can miss a whole load.
    begun: u64,
}

impl Awaited {
    /// Waits no more if `ends` says so of the loader. Whether it did wait.
    fn end(&mut self, ends: impl FnOnce(&str) -> bool) -> bool {
        self.loader.take_if(|loader| ends(loader)).is_some()
    }
}

/// Documents that Chromium may not know yet as shown in a page's frames, in the
/// order they started.
type Coming = Arc<watch::Sender<Vec<Navigation>>>;

#[derive(Debug, Clone)]
pub struct Navigation {
    frame: String,
    loader: String,
    /// It may have its way to the network already: it has its answer, or
    /// nobody would tell.
    commits: bool,
    /// The frame's own session went: it shows in its parent's renderer.
    returns: bool,
    /// The frame has just got a session of its own, for this document.
    attaches: bool,
    /// The session whose renderer says that it shows. The browser may not know.
    shown: Option<String>,
}

/// Where a frame is on its way to.
struct Bound {
    loader: String,
    site: String,
}

struct Tracked {
    session: String,
    /// The browser context it is in.
    context: String,
    /// The main frame's id: the target's.
    main: String,
    revision: Arc<AtomicU64>,
    opening: Opening,
    /// The main frame loads: a document on its way, or the one it shows.
    loading: Arc<AtomicBool>,
    coming: Coming,
    /// Its frames that are on their way to a site, by frame id: until they show
    /// it, when the browser attaches to its service worker, or never will.
    bound: HashMap<String, Bound>,
    /// The browser held and stopped [`request_rules::probe`].
    probed: Arc<watch::Sender<bool>>,
    dialog: watch::Sender<Option<Shown>>,
    log: Arc<Mutex<Log>>,
    passwords: Arc<Mutex<Passwords>>,
    /// The page's frames that have a renderer of their own, by frame id: the
    /// session the browser attached to each.
    frames: HashMap<String, String>,
    setup: Arc<Mutex<test_setup::Active>>,
    /// The sessions of the page's dedicated workers, each with the request for
    /// its script. Those of its frames' and workers' workers only while it holds
    /// its requests ([`follow_frames`]).
    workers: HashMap<String, String>,
    network: Arc<Mutex<NetworkConditions>>,
    /// The page crashed while `network` changed: each renderer that comes back
    /// is told, as with `bypass_late`.
    network_late: bool,
    rules: Arc<Mutex<Rules>>,
    /// The browser holds the page's requests for its rules, or is about to:
    /// a frame attached now does too.
    holding: bool,
    /// A first rule is on its way: the hold stays although there is none.
    adding: bool,
    /// Whether to pass service workers by changed while the page had crashed:
    /// each renderer that comes back is told.
    bypass_late: bool,
    /// Whether the page crashed while it was hidden: each document from then
    /// on is shown, until a freeze hides the page again.
    show_late: bool,
    /// Its next page is the first one of a tab that a page opened
    /// ([`crate::first_page_scripts`]).
    first_page: bool,
    /// Requests under way whose body a rule replaced.
    replaced: request_rules::Replaced,
    /// The session ended.
    detached: bool,
    /// The browser closes it: it no longer counts for a service worker.
    closing: bool,
    intercept_picker: bool,
    gesture: Gesture,
    notes: Arc<note_watch::Heard>,
}

impl Tracked {
    fn conditions(&self) -> NetworkConditions {
        *lock(&self.network)
    }

    /// Whether a new frame or worker waits until it is told what applies to it.
    fn holds_parts(&self) -> bool {
        self.holding || lock(&self.setup).reaches_parts()
    }

    /// Has the browser attach to what the page's requests come from, and hold
    /// each new one until it is told what applies to them, if anything does.
    fn follow(&self) -> (&'static str, Value) {
        match (self.conditions().is_online(), self.holds_parts()) {
            (false, _) => attach_to(&["iframe", "worker", "worklet", "service_worker"], true),
            (true, true) => follow_frames(true),
            (true, false) => stop_holding(),
        }
    }
}

/// The page that `session` belongs to: its own session, or that of one of
/// its frames or dedicated workers.
fn page_of<'a>(
    revisions: &'a mut HashMap<String, Tracked>,
    session: &str,
) -> Option<&'a mut Tracked> {
    let owns = |t: &Tracked| {
        t.workers.contains_key(session) || t.frames.values().any(|frame| frame == session)
    };
    let page = match revisions.contains_key(session) {
        true => session.to_owned(),
        false => revisions.iter().find(|(_, t)| owns(t))?.0.clone(),
    };
    revisions.get_mut(&page)
}

/// A dialog a page has open. `id` tells it from the next one, even an
/// identical one.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Shown {
    pub id: u64,
    pub dialog: Dialog,
    /// The prompt's default text as the page gave it, for answering with:
    /// `dialog.default_prompt` is cut for display.
    pub default_answer: Option<String>,
}

const ATTACHED: &str = "Target.attachedToTarget";

/// A link sends its page somewhere, for a click with keys held or the middle
/// button to a new tab or window. Chromium names no opener for that one, and
/// does it for a click that a script made too.
pub(crate) const LINK_OPENS: &str = "Page.frameRequestedNavigation";

/// How long after a press or key a page may still open a tab for it, as in
/// Chromium.
const GESTURE_LASTS: Duration = Duration::from_secs(5);

/// The modifiers of an input command.
fn held_with(params: &Value) -> u8 {
    params["modifiers"].as_u64().unwrap_or_default() as u8
}

/// Whether the input asks a link for another tab, as Ctrl+click does.
fn asks_for_tab(params: &Value) -> bool {
    let platform = if cfg!(target_os = "macos") {
        META
    } else {
        CONTROL
    };
    held_with(params) & platform != 0 || params["button"] == "middle"
}

/// What an input command has to do with the tab of a link
/// ([`crate::Shared::press_turn`]).
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) enum Press {
    /// Ends a click or key that may open one without naming an opener, with
    /// this command.
    Opens(&'static str),
    /// Begins another one.
    Begins,
    Neither,
}

impl Press {
    pub fn of(method: &str, params: &Value) -> Self {
        let opens = asks_for_tab(params) || held_with(params) & SHIFT != 0;
        let (mouse, key) = ("Input.dispatchMouseEvent", "Input.dispatchKeyEvent");
        let touch = crate::touch::METHOD;
        match params["type"].as_str() {
            Some("mouseReleased") if opens && method == mouse => Self::Opens(mouse),
            Some("keyUp") if opens && method == key && params["key"] == "Enter" => Self::Opens(key),
            Some("touchEnd") if opens && method == touch => Self::Opens(touch),
            Some("mousePressed") if method == mouse => Self::Begins,
            Some("touchStart") if method == touch => Self::Begins,
            Some("rawKeyDown" | "keyDown") if method == key => Self::Begins,
            _ => Self::Neither,
        }
    }
}

/// The input in a page that lets it open a tab.
#[derive(Debug, Default)]
struct Gesture {
    last: Pressed,
    /// A finger is down and has not moved: a tap once it lifts there.
    tapping: bool,
}

/// The last press, tap or key in a page, which lets it open one tab. Chromium
/// counts that for `window.open` only.
#[derive(Debug, Default, Clone, Copy, PartialEq)]
enum Pressed {
    #[default]
    None,
    /// When it came, and whether its tab stays behind the shown one.
    Fresh(Instant, bool),
    /// When a link used it up.
    Linked(Instant),
}

impl Gesture {
    /// Takes in the command, if it is input. A release goes with its press.
    fn sent(&mut self, method: &str, params: &Value) {
        if method == crate::touch::METHOD {
            // Only a tap is a press, as in Chromium: no touch that is still
            // down, moved or was cancelled. A key beside it counts by itself.
            let kind = params["type"].as_str();
            let was = std::mem::replace(&mut self.tapping, kind == Some("touchStart"));
            match kind {
                Some("touchStart") => self.last = Pressed::None,
                Some("touchEnd") if was => self.last = Pressed::now(params),
                _ => {}
            }
            return;
        }
        let modifier = matches!(
            params["key"].as_str(),
            Some("Alt" | "Control" | "Meta" | "Shift")
        );
        self.last = match (method, params["type"].as_str(), self.last) {
            ("Input.dispatchMouseEvent", Some("mousePressed"), _) => Pressed::now(params),
            ("Input.dispatchKeyEvent", Some("rawKeyDown" | "keyDown"), _) if !modifier => {
                Pressed::now(params)
            }
            // The keys held then are the click's.
            ("Input.dispatchMouseEvent", Some("mouseReleased"), Pressed::Fresh(..)) => {
                Pressed::now(params)
            }
            ("Input.dispatchKeyEvent", Some("char" | "keyUp"), Pressed::Fresh(_, behind))
                if !modifier =>
            {
                Pressed::Fresh(Instant::now(), behind)
            }
            ("Input.dispatchMouseEvent" | "Input.dispatchKeyEvent", _, same) => same,
            // Text, say, for which Chromium allows a popup of its own.
            (_, _, Pressed::Linked(_)) => Pressed::None,
            (_, _, same) => same,
        };
    }

    /// Whether a link had the tab that the last press or key allows.
    fn is_linked(&self) -> bool {
        matches!(self.last, Pressed::Linked(at) if at.elapsed() < GESTURE_LASTS)
    }

    /// Uses it up for a tab; whether that one stays behind. `None` when the
    /// page may open none.
    fn take(&mut self, link: bool) -> Option<bool> {
        let (at, behind) = match self.last {
            Pressed::Fresh(at, behind) => (at, behind),
            _ => return None,
        };
        self.last = match link {
            true => Pressed::Linked(Instant::now()),
            false => Pressed::None,
        };
        (at.elapsed() < GESTURE_LASTS).then_some(behind)
    }
}

impl Pressed {
    /// By the input command `params`.
    fn now(params: &Value) -> Self {
        let behind = asks_for_tab(params) && held_with(params) & SHIFT == 0;
        Self::Fresh(Instant::now(), behind)
    }
}

/// The writing end of the pipe.
struct Commands {
    next_id: AtomicU64,
    out: mpsc::UnboundedSender<Vec<u8>>,
    file_events: Mutex<Option<Vec<mpsc::Sender<Event>>>>,
    held_pages: Mutex<Vec<mpsc::UnboundedSender<Event>>>,
    /// New pages wait for whoever adopts them ([`attach_browser`]).
    adopts: bool,
    /// Nothing else is locked while this is.
    service_workers: Mutex<ServiceWorkers>,
}

impl Commands {
    fn send_and_forget(&self, session: Option<&str>, method: &str, params: Value) {
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        self.send(id, session, method, params);
    }

    fn send(&self, id: u64, session: Option<&str>, method: &str, params: Value) {
        let mut msg = json!({ "id": id, "method": method, "params": params });
        if let Some(s) = session {
            msg["sessionId"] = json!(s);
        }
        let mut bytes = serde_json::to_vec(&msg).expect("serializable");
        bytes.push(0);
        let _ = self.out.send(bytes);
    }

    /// Whether somebody took `event`: a page that waits to be resumed, or a
    /// link that asks for a page.
    fn held_page(&self, event: &Event) -> bool {
        let mut takers = lock(&self.held_pages);
        takers.retain(|taker| taker.send(event.clone()).is_ok());
        !takers.is_empty()
    }

    fn send_all(&self, commands: service_workers::Commands) {
        for (session, (method, params)) in commands {
            self.send_and_forget(session.as_deref(), method, params);
        }
    }

    /// Tells the service workers what network the pages leave them, after a
    /// change to either. Returns what has the browser follow all of them or
    /// stop, if that changes: for it to be sent next.
    fn tell_service_workers(
        &self,
        tracked: &HashMap<String, Tracked>,
    ) -> Option<(&'static str, Value)> {
        let there = |page: &&Tracked| !(page.detached || page.closing);
        let pages = tracked.values().filter(there);
        let pages: Vec<_> = pages
            .map(|page| service_workers::Page {
                session: &page.session,
                context: &page.context,
                conditions: page.conditions(),
                bound: page.bound.values().map(|to| to.site.as_str()).collect(),
            })
            .collect();
        let (told, watch) = lock(&self.service_workers).settle(&pages);
        self.send_all(told);
        watch.map(|watch| attach_browser(self.adopts, watch))
    }

    /// [`Commands::tell_service_workers`] from the reader.
    fn settle_service_workers(&self, tracked: &HashMap<String, Tracked>) {
        if let Some((method, params)) = self.tell_service_workers(tracked) {
            self.send_and_forget(None, method, params);
        }
    }

    fn file_event(&self, session: Option<&str>, method: &str, params: &Value) {
        let subscribers = {
            let mut routes = lock(&self.file_events);
            let Some(routes) = routes.as_mut() else {
                return;
            };
            routes.retain(|route| !route.is_closed());
            routes.clone()
        };
        for subscriber in subscribers {
            // The actor drains this queue even while CDP replies are outstanding.
            // Backpressure keeps chooser clicks and commit/terminal events in order.
            let event = Event {
                session: session.map(str::to_owned),
                method: method.to_owned(),
                params: params.clone(),
            };
            if let Err(mpsc::error::TrySendError::Full(event)) = subscriber.try_send(event) {
                let _ = subscriber.blocking_send(event);
            }
        }
    }
}

pub struct Cdp {
    commands: Arc<Commands>,
    /// Why the browser exited while it started; unset once it has started.
    launch_failure: Arc<OnceLock<String>>,
    /// Longest wait for one reply. A page stuck in script never answers
    /// session calls; without a deadline its client would wait forever.
    timeout: Duration,
    /// [`LaunchOptions::scale`](crate::LaunchOptions::scale).
    scale: f64,
    pending: Pending,
    /// Only the reader holds the strong sender, so the channel closes when
    /// the browser's pipe does and every event waiter sees it.
    events: broadcast::WeakSender<Event>,
    routes: Routes,
    revisions: Revisions,
}

impl Cdp {
    /// Longest [`Cdp::call`] waits for a reply.
    pub fn timeout(&self) -> Duration {
        self.timeout
    }

    /// The density of a page without an override.
    pub fn scale(&self) -> f64 {
        self.scale
    }

    pub async fn call(&self, session: Option<&str>, method: &str, params: Value) -> Reply {
        self.call_inner(session, method, params, None, self.timeout)
            .await
    }

    /// Like [`Cdp::call`], with its own deadline instead of the configured
    /// one.
    pub async fn call_within(
        &self,
        session: Option<&str>,
        method: &str,
        params: Value,
        timeout: Duration,
    ) -> Reply {
        self.call_inner(session, method, params, None, timeout)
            .await
    }

    /// Like [`Cdp::call`], for a command that creates something: when the
    /// reply comes after the deadline, or after the call was dropped,
    /// `on_late` gets a successful one instead of nobody.
    pub async fn call_creating(
        &self,
        session: Option<&str>,
        method: &str,
        params: Value,
        on_late: Late,
    ) -> Reply {
        self.call_creating_within(session, method, params, on_late, self.timeout)
            .await
    }

    /// Like [`Cdp::call_creating`], with its own deadline.
    pub async fn call_creating_within(
        &self,
        session: Option<&str>,
        method: &str,
        params: Value,
        on_late: Late,
        timeout: Duration,
    ) -> Reply {
        self.call_inner(session, method, params, Some(on_late), timeout)
            .await
    }

    async fn call_inner(
        &self,
        session: Option<&str>,
        method: &str,
        params: Value,
        on_late: Option<Late>,
        timeout: Duration,
    ) -> Reply {
        let waiting = self.begin(session, method, params, on_late)?;
        waiting.reply(method, timeout).await
    }

    /// Sends a command at once. Its reply waits for [`Waiting::reply`].
    fn begin(
        &self,
        session: Option<&str>,
        method: &str,
        params: Value,
        on_late: Option<Late>,
    ) -> Result<Waiting<'_>, CdpError> {
        // Before it is sent, so that the reader finds it.
        if let Some(session) = session
            && method.starts_with("Input.")
            && let Some(page) = page_of(&mut lock(&self.revisions), session)
        {
            page.gesture.sent(method, &params);
        }
        let id = self.commands.next_id.fetch_add(1, Ordering::Relaxed);
        let mut msg = json!({ "id": id, "method": method, "params": params });
        if let Some(s) = session {
            msg["sessionId"] = json!(s);
        }
        let mut bytes = serde_json::to_vec(&msg).expect("serializable");
        bytes.push(0);
        let (tx, rx) = oneshot::channel();
        match lock(&self.pending).as_mut() {
            Some(calls) => {
                let in_renderer = session.is_some() && needs_renderer(method);
                if in_renderer && session.is_some_and(|s| calls.crashed.contains(s)) {
                    return Err(CdpError::crashed());
                }
                if needs_free_renderer(method) && session.is_some_and(|s| calls.stuck.contains(s)) {
                    return Err(CdpError::stuck());
                }
                let entry = Entry {
                    session: session.map(str::to_owned),
                    in_renderer,
                    sizes: SIZES.contains(&method),
                    waiter: Waiter::Caller(tx),
                };
                calls.waiting.insert(id, entry);
            }
            None => {
                let why = self.launch_failure.get();
                return Err(CdpError::exited(
                    why.map_or("browser exited", String::as_str),
                ));
            }
        };
        let waiting = Waiting {
            pending: &self.pending,
            id,
            rx,
            on_late,
            settled: false,
        };
        if self.commands.out.send(bytes).is_err() {
            return Err(CdpError::exited("browser pipe closed"));
        }
        Ok(waiting)
    }

    /// Sends a command whose reply nobody waits for (cleanup from a late
    /// handler, which cannot await).
    pub fn send_and_forget(&self, session: Option<&str>, method: &str, params: Value) {
        self.commands.send_and_forget(session, method, params);
    }

    /// Ends the hold on the requests of `session`'s page unless its rules
    /// need it ([`let_go`]), after a change to them or a failed one.
    pub fn settle_hold(&self, session: &str) {
        if let Some(page) = lock(&self.revisions).get_mut(session) {
            page.adding = false;
            let_go(page, &self.commands);
        }
    }

    /// Puts the page of `session` on `conditions`, with its frames and workers
    /// and each that comes later. Nothing comes between the commands, which
    /// have all been sent when this returns. Fails, and keeps what the page was
    /// on, when that crashed or is stuck. The page is to hear of it once
    /// [`Told::follows`] is answered ([`Cdp::tell_navigator`]).
    pub fn change_network(
        &self,
        session: &str,
        conditions: NetworkConditions,
    ) -> Result<Told<'_>, CdpError> {
        let mut tracked = lock(&self.revisions);
        let Some(page) = tracked.get_mut(session) else {
            return Ok(Told::default());
        };
        let (method, own) = self.ask(session, network_conditions::requests(conditions));
        let own = own.inspect_err(|_| page.network_late = true)?;
        let own = vec![(method, Ok(own))];
        *lock(&page.network) = conditions;
        let parts = self.tell_parts(page);
        let follows = self.commands.tell_service_workers(&tracked);
        let follows =
            follows.map(|(method, params)| (method, self.begin(None, method, params, None)));
        Ok(Told {
            own,
            parts,
            follows,
        })
    }

    /// Has the page of `session` say that it is on `conditions`, which it may
    /// ask its service worker for something about at once.
    pub fn tell_navigator(&self, session: &str, conditions: NetworkConditions) -> Asked<'_> {
        self.ask(session, network_conditions::navigator(conditions))
    }

    /// Puts the page of `session` back on `before`, after a change that it
    /// crashed in: now, or once a page is there again.
    pub fn take_back_network(&self, session: &str, before: NetworkConditions) {
        let mut tracked = lock(&self.revisions);
        let Some(page) = tracked.get_mut(session) else {
            return;
        };
        *lock(&page.network) = before;
        page.network_late = true;
        let (method, params) = network_conditions::requests(before);
        self.send_and_forget(Some(session), method, params);
        drop(self.tell_parts(page));
        self.commands.settle_service_workers(&tracked);
        let (method, params) = network_conditions::navigator(before);
        self.send_and_forget(Some(session), method, params);
    }

    /// The browser agreed to close the page of `target`, which takes a moment.
    pub fn page_closes(&self, target: &str) {
        let mut tracked = lock(&self.revisions);
        let page = tracked.values_mut().find(|page| page.main == target);
        if let Some(page) = page {
            page.closing = true;
            self.commands.settle_service_workers(&tracked);
        }
    }

    /// Tells the frames and dedicated workers of `page` what it is on.
    fn tell_parts(&self, page: &Tracked) -> Vec<(String, Asked<'_>)> {
        let conditions = page.conditions();
        let forget = |session: &str, (method, params): (&'static str, Value)| {
            self.send_and_forget(Some(session), method, params);
        };
        forget(&page.session, page.follow());
        let mut parts = Vec::new();
        let mut tell = |session: &String| {
            forget(session, request_rules::report());
            let asked = self.ask(session, network_conditions::requests(conditions));
            parts.push((session.clone(), asked));
        };
        for frame in page.frames.values() {
            tell(frame);
            forget(frame, page.follow());
            if conditions.is_online() && !page.holding {
                forget(frame, ("Network.disable", json!({})));
            }
        }
        for worker in page.workers.keys() {
            tell(worker);
            forget(worker, page.follow());
        }
        parts
    }

    /// Tells the frames and workers of the page of `session` where the page's
    /// setup says it is, and has new ones wait for that.
    pub fn tell_place(&self, session: &str) {
        let tracked = lock(&self.revisions);
        let Some(page) = tracked.get(session) else {
            return;
        };
        let (frame, worker) = {
            let setup = lock(&page.setup);
            (
                setup.for_frame(true),
                Vec::from_iter(setup.for_worker(true)),
            )
        };
        let frames = page.frames.values().map(|part| (part, &frame[..]));
        let workers = page.workers.keys().map(|part| (part, &worker[..]));
        let parts = frames.chain(workers);
        for (session, told) in [(&page.session, &[][..])].into_iter().chain(parts) {
            for (method, params) in told.iter().cloned().chain([page.follow()]) {
                self.send_and_forget(Some(session), method, params);
            }
        }
    }

    /// Sends a command to `session` at once, for [`answer`] to wait on.
    pub fn ask(&self, session: &str, (method, params): (&'static str, Value)) -> Asked<'_> {
        (method, self.begin(Some(session), method, params, None))
    }

    /// The browser's pipe has closed: no call can succeed any more.
    pub fn exited(&self) -> bool {
        lock(&self.pending).is_none()
    }

    /// The renderer behind `session` died, and no load has started another.
    pub fn crashed(&self, session: &str) -> bool {
        lock(&self.pending)
            .as_ref()
            .is_some_and(|calls| calls.crashed.contains(session))
    }

    /// What a call that needs `session`'s page fails with before it is sent.
    pub fn page_gone(&self, session: &str) -> Result<(), CdpError> {
        match lock(&self.pending).as_ref() {
            Some(calls) if calls.crashed.contains(session) => Err(CdpError::crashed()),
            Some(calls) if calls.stuck.contains(session) => Err(CdpError::stuck()),
            _ => Ok(()),
        }
    }

    /// Fails the calls that wait for `session`'s renderer, and later ones at
    /// once, until the page shows another document or crashes. For a page
    /// stuck in a script while its next document waits to take its place:
    /// Chromium passes nothing on then, not even `Page.crash` (#687). Does
    /// nothing if that document came: `same` says whether it did not. Nor if
    /// the page crashed, which leaves it free to load another.
    pub fn hold_stuck(&self, session: &str, same: impl Fn() -> bool) {
        // The reader counts a new document before it takes this lock.
        if let Some(calls) = lock(&self.pending).as_mut()
            && !calls.crashed.contains(session)
            && same()
        {
            calls.stuck.insert(session.to_owned());
            calls.fail(&CdpError::stuck(), |e| {
                e.in_renderer && e.session.as_deref() == Some(session)
            });
        }
    }

    pub fn subscribe(&self) -> broadcast::Receiver<Event> {
        match self.events.upgrade() {
            Some(sender) => sender.subscribe(),
            // The browser is gone: a receiver that is closed already.
            None => broadcast::channel(1).1,
        }
    }

    /// The sender puts an event of our own behind those that already came. It
    /// does not keep the queue open once the browser went.
    pub(super) fn subscribe_files(&self) -> (mpsc::WeakSender<Event>, mpsc::Receiver<Event>) {
        let (send, receive) = mpsc::channel(128);
        let own = send.downgrade();
        if let Some(routes) = lock(&self.commands.file_events).as_mut() {
            routes.retain(|route| !route.is_closed());
            routes.push(send);
        }
        (own, receive)
    }

    /// Each page the browser holds until its session resumes it, off the
    /// broadcast: a page whose event a busy one pushed out would wait for
    /// good (#801).
    pub fn subscribe_held_pages(&self) -> mpsc::UnboundedReceiver<Event> {
        let (send, receive) = mpsc::unbounded_channel();
        lock(&self.commands.held_pages).push(send);
        receive
    }

    /// The sessions of the page behind `session` and of its frames.
    pub fn page_sessions(&self, session: &str) -> Vec<String> {
        let tracked = lock(&self.revisions);
        let frames = tracked.get(session).into_iter();
        let frames = frames.flat_map(|page| page.frames.values().cloned());
        std::iter::once(session.to_owned()).chain(frames).collect()
    }

    pub(super) fn frame_owner(&self, session: &str) -> Option<String> {
        lock(&self.revisions)
            .values()
            .find(|tab| tab.frames.values().any(|frame| frame == session))
            .map(|tab| tab.session.clone())
    }

    /// Count commits in the pipe reader before later replies are delivered.
    /// A lagging broadcast subscriber must never miss a revision.
    /// Follows the session's open dialog the same way: [`Revision::dialog`].
    /// Records the session's events into `log` the same way, so a call that
    /// waited for a load finds its document's response (#575). Values typed
    /// into password fields go to the log's `passwords`, and only there.
    pub fn track_revision(
        &self,
        session: &str,
        main: &str,
        initial: u64,
        log: Arc<Mutex<Log>>,
    ) -> Revision {
        let passwords = lock(&log).passwords.own.clone();
        let value = Arc::new(AtomicU64::new(initial));
        let (dialog, shown) = watch::channel(None);
        let opening = Opening::default();
        let loading = Arc::<AtomicBool>::default();
        let setup = Arc::<Mutex<test_setup::Active>>::default();
        let coming = Coming::default();
        let probed = Arc::<watch::Sender<bool>>::default();
        let rules = Arc::<Mutex<Rules>>::default();
        let network = Arc::<Mutex<NetworkConditions>>::default();
        let notes = Arc::<note_watch::Heard>::default();
        let tracked = Tracked {
            session: session.to_owned(),
            context: String::new(),
            main: main.to_owned(),
            revision: value.clone(),
            opening: opening.clone(),
            loading: loading.clone(),
            coming: coming.clone(),
            bound: HashMap::new(),
            probed: probed.clone(),
            dialog,
            log,
            passwords,
            frames: HashMap::new(),
            setup: setup.clone(),
            workers: HashMap::new(),
            network: network.clone(),
            network_late: false,
            rules: rules.clone(),
            holding: false,
            adding: false,
            bypass_late: false,
            show_late: false,
            first_page: false,
            replaced: HashMap::new(),
            detached: false,
            closing: false,
            intercept_picker: false,
            gesture: Gesture::default(),
            notes: notes.clone(),
        };
        lock(&self.revisions).insert(session.to_owned(), tracked);
        Revision {
            value,
            opening,
            loading,
            coming,
            probed,
            shown,
            setup,
            rules,
            network,
            notes,
            session: session.to_owned(),
            revisions: self.revisions.clone(),
        }
    }

    /// Takes `method` events of `session` off the broadcast and hands their
    /// params to the returned receiver until it is dropped. For large,
    /// frequent events (screencast frames): in the broadcast every
    /// subscriber would keep them, and they would push out the events other
    /// tabs record. A newer route for the same pair replaces this one.
    pub fn route(&self, session: &str, method: &str) -> Routed {
        let (tx, rx) = mpsc::unbounded_channel();
        let key = (session.to_owned(), method.to_owned());
        lock(&self.routes).insert(key.clone(), tx.clone());
        Routed {
            rx,
            routes: self.routes.clone(),
            key,
            tx,
        }
    }

    /// Hands the paused requests of `session` to the returned receiver. What
    /// comes once that is dropped stays held, until the session ends: nothing
    /// lets a request go to the site.
    pub fn take_requests(&self, session: &str) -> mpsc::UnboundedReceiver<Value> {
        let (tx, rx) = mpsc::unbounded_channel();
        let key = (session.to_owned(), PAUSED.to_owned());
        lock(&self.routes).insert(key, tx);
        rx
    }
}

pub struct Revision {
    value: Arc<AtomicU64>,
    opening: Opening,
    loading: Arc<AtomicBool>,
    coming: Coming,
    probed: Arc<watch::Sender<bool>>,
    shown: watch::Receiver<Option<Shown>>,
    setup: Arc<Mutex<test_setup::Active>>,
    rules: Arc<Mutex<Rules>>,
    network: Arc<Mutex<NetworkConditions>>,
    notes: Arc<note_watch::Heard>,
    session: String,
    revisions: Revisions,
}

impl Revision {
    pub fn get(&self) -> u64 {
        self.value.load(Ordering::Relaxed)
    }

    /// Whether the session ended: its page is gone, or another inspector took
    /// it over.
    pub fn detached(&self) -> bool {
        self.ended()()
    }

    /// [`Revision::detached`], for one that outlives this. The reader notes it
    /// whatever the broadcast loses.
    pub fn ended(&self) -> impl Fn() -> bool + Send + 'static {
        let (revisions, session) = (self.revisions.clone(), self.session.clone());
        move || (lock(&revisions).get(&session)).is_some_and(|page| page.detached)
    }

    /// Has the page take what waits in an unloaded tab, in place of its own.
    pub fn share_setup(&mut self, setup: Arc<Mutex<test_setup::Active>>) {
        if let Some(tracked) = lock(&self.revisions).get_mut(&self.session) {
            tracked.setup = setup.clone();
        }
        self.setup = setup;
    }

    pub fn shared_setup(&self) -> Arc<Mutex<test_setup::Active>> {
        self.setup.clone()
    }

    /// Has the page follow the rules of an unloaded tab, in place of its own.
    pub fn share_rules(&mut self, rules: Arc<Mutex<Rules>>) {
        if let Some(tracked) = lock(&self.revisions).get_mut(&self.session) {
            tracked.rules = rules.clone();
        }
        self.rules = rules;
    }

    pub fn shared_rules(&self) -> Arc<Mutex<Rules>> {
        self.rules.clone()
    }

    /// The page is in the browser context `id`.
    pub fn in_context(&self, id: &str) {
        if let Some(page) = lock(&self.revisions).get_mut(&self.session) {
            page.context = id.to_owned();
        }
    }

    /// The conditions the page is on ([`Cdp::change_network`]).
    pub fn network(&self) -> NetworkConditions {
        *lock(&self.network)
    }

    /// The sessions of the page's frames and dedicated workers.
    pub fn part_sessions(&self) -> Vec<String> {
        let revisions = lock(&self.revisions);
        let parts = revisions.get(&self.session).into_iter().flat_map(|page| {
            let workers = page.workers.keys();
            page.frames.values().chain(workers).cloned()
        });
        parts.collect()
    }

    /// [`Tracked::follow`] for the page as it is now.
    pub fn follow(&self) -> (&'static str, Value) {
        let revisions = lock(&self.revisions);
        let tracked = revisions.get(&self.session);
        tracked.map_or_else(|| follow_frames(true), Tracked::follow)
    }

    /// What waits for the tab's next documents. The reader takes out each
    /// storage item as the page reports it written.
    pub fn setup(&self) -> std::sync::MutexGuard<'_, test_setup::Active> {
        lock(&self.setup)
    }

    /// What the page reports about its notes.
    pub(crate) fn notes(&self) -> &Arc<note_watch::Heard> {
        &self.notes
    }

    /// The session of the page's frame `frame`, when that has a renderer of
    /// its own.
    pub fn frame_session(&self, frame: &str) -> Option<String> {
        let revisions = lock(&self.revisions);
        revisions.get(&self.session)?.frames.get(frame).cloned()
    }

    /// The sessions of all those frames.
    pub fn frame_sessions(&self) -> Vec<String> {
        let revisions = lock(&self.revisions);
        let tracked = revisions.get(&self.session);
        tracked.map_or_else(Vec::new, |t| t.frames.values().cloned().collect())
    }

    pub fn intercept_picker(&self) {
        if let Some(tracked) = lock(&self.revisions).get_mut(&self.session) {
            tracked.intercept_picker = true;
        }
    }

    /// The sessions of its dedicated workers.
    pub fn worker_sessions(&self) -> Vec<String> {
        let revisions = lock(&self.revisions);
        let tracked = revisions.get(&self.session);
        tracked.map_or_else(Vec::new, |t| t.workers.keys().cloned().collect())
    }

    /// A first rule is about to be added: frames attached from now on hold
    /// their requests, until [`Cdp::settle_hold`].
    pub fn start_hold(&self) {
        if let Some(tracked) = lock(&self.revisions).get_mut(&self.session) {
            tracked.holding = true;
            tracked.adding = true;
        }
    }

    /// The documents that may be about to show in the page's frames, or show
    /// without the browser knowing.
    pub fn coming(&self) -> Vec<Navigation> {
        let mut coming = self.coming.borrow().clone();
        coming.retain(|navigation| navigation.commits);
        coming
    }

    /// Resolves once each of `documents` shows, or never will. Returns the
    /// loader and the session of those the browser may not know as shown.
    pub async fn shown(&self, documents: &[Navigation]) -> Vec<(String, String)> {
        let of_these = |now: &Navigation| documents.iter().any(|n| n.loader == now.loader);
        let mut coming = self.coming.subscribe();
        let all = |now: &Vec<Navigation>| !now.iter().any(|n| of_these(n) && n.shown.is_none());
        let Ok(now) = coming.wait_for(all).await else {
            return Vec::new();
        };
        let shown = |n: &Navigation| Some((n.loader.clone(), n.shown.clone()?));
        now.iter()
            .filter(|n| of_these(n))
            .filter_map(shown)
            .collect()
    }

    /// The page is about to make one, not the one of an earlier try.
    pub fn expect_probe(&self) {
        self.probed.send_replace(false);
    }

    /// Resolves once the browser held and stopped the page's
    /// [`request_rules::probe`].
    pub async fn probed(&self) {
        let _ = self.probed.subscribe().wait_for(|held| *held).await;
    }

    /// The browser knows document `loader` as shown, or it is gone.
    pub fn known(&self, loader: &str) {
        end(&self.coming, |navigation| navigation.loader == loader);
    }

    /// Resolves once it does.
    pub async fn is_known(&self, loader: &str) {
        let mut coming = self.coming.subscribe();
        let gone = |now: &Vec<Navigation>| !now.iter().any(|n| n.loader == loader);
        let _ = coming.wait_for(gone).await;
    }

    /// The page crashed before it took [`request_rules::bypass`]: the reader
    /// sends that once a page is there again.
    pub fn bypass_later(&self) {
        if let Some(tracked) = lock(&self.revisions).get_mut(&self.session) {
            tracked.bypass_late = true;
        }
    }

    /// The next page is the first one of a tab that a page opened.
    pub fn first_page_later(&self) {
        if let Some(tracked) = lock(&self.revisions).get_mut(&self.session) {
            tracked.first_page = true;
        }
    }

    /// Whether that page is on its way ([`Revision::first_page_later`]).
    pub fn opens_first_page(&self) -> bool {
        let first = lock(&self.revisions)
            .get(&self.session)
            .is_some_and(|tracked| tracked.first_page);
        first && self.opening()
    }

    /// Whether the reader sends [`show`] once a document is there: the page
    /// crashed before it took that.
    pub fn show_later(&self, late: bool) {
        if let Some(tracked) = lock(&self.revisions).get_mut(&self.session) {
            tracked.show_late = late;
        }
    }

    /// The tab's request rules. The reader applies them as they are when a
    /// request comes.
    pub fn rules(&self) -> std::sync::MutexGuard<'_, Rules> {
        lock(&self.rules)
    }

    /// Whether the main frame is loading another document that has not
    /// replaced this one yet.
    pub fn opening(&self) -> bool {
        self.opening.borrow().loader.is_some()
    }

    /// The address of the document that [`Revision::opening`] tells of.
    pub fn opening_url(&self) -> Option<String> {
        let opening = self.opening.borrow();
        opening.loader.is_some().then(|| opening.url.clone())
    }

    /// Whether the main frame loads: another document, or the one it shows
    /// until that has finished, as a browser shows its stop button.
    pub fn loading(&self) -> bool {
        self.loading.load(Ordering::Relaxed) || self.opening()
    }

    /// Resolves once the main frame loads nothing more.
    pub fn settled(&self) -> impl std::future::Future<Output = ()> + Send + 'static {
        let (opening, loading) = (self.opening.clone(), self.loading.clone());
        async move {
            while loading.load(Ordering::Relaxed) || opening.borrow().loader.is_some() {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        }
    }

    /// Resolves once the main frame starts loading another document, at
    /// once if it already does.
    pub fn opened(&self) -> impl std::future::Future<Output = ()> + Send + 'static {
        let mut opening = self.opening.subscribe();
        let begun = opening.borrow().begun;
        async move {
            // The sender lives as long as the tab: a tab that goes away
            // takes its input with it.
            let begins = |now: &Awaited| now.loader.is_some() || now.begun != begun;
            let _ = opening.wait_for(begins).await;
        }
    }

    /// The session's open dialog now, and every change of it. Set when
    /// Chromium reports it opening, cleared when it reports it closed or
    /// the main frame commits another document.
    pub fn dialog(&self) -> watch::Receiver<Option<Shown>> {
        self.shown.clone()
    }

    /// Forgets dialog `id` if it is still the open one, for a dialog the
    /// browser no longer has (a close event that never came).
    pub fn forget_dialog(&self, id: u64) {
        if let Some(tracked) = lock(&self.revisions).get(&self.session) {
            tracked.dialog.send_if_modified(|open| {
                let same = open.as_ref().is_some_and(|d| d.id == id);
                if same {
                    *open = None;
                }
                same
            });
        }
    }
}

impl Drop for Revision {
    fn drop(&mut self) {
        lock(&self.revisions).remove(&self.session);
    }
}

/// Receives routed events; dropping it removes its route.
pub struct Routed {
    pub rx: mpsc::UnboundedReceiver<Value>,
    routes: Routes,
    key: (String, String),
    /// Identifies this route, so dropping it never removes a newer one.
    tx: mpsc::UnboundedSender<Value>,
}

impl Drop for Routed {
    fn drop(&mut self) {
        let mut routes = lock(&self.routes);
        if routes
            .get(&self.key)
            .is_some_and(|t| t.same_channel(&self.tx))
        {
            routes.remove(&self.key);
        }
    }
}

/// What [`Cdp::change_network`] sent, each with its method.
#[derive(Default)]
pub struct Told<'a> {
    /// To the page's own session.
    pub own: Vec<Asked<'a>>,
    /// To its frames and dedicated workers, by session.
    pub parts: Vec<(String, Asked<'a>)>,
    /// To the browser, to follow the service workers or stop. Those that run
    /// already have been told once it answers.
    pub follows: Option<Asked<'a>>,
}

pub type Asked<'a> = (&'static str, Result<Waiting<'a>, CdpError>);

/// The reply to what [`Told`] has.
pub async fn answer((method, asked): Asked<'_>, timeout: Duration) -> Reply {
    asked?.reply(method, timeout).await
}

/// A call waiting for its reply. Settled on the deadline, or when dropped
/// with the call: the late handler then takes over the reply.
pub struct Waiting<'a> {
    pending: &'a Pending,
    id: u64,
    rx: oneshot::Receiver<Reply>,
    on_late: Option<Late>,
    settled: bool,
}

impl Waiting<'_> {
    async fn reply(mut self, method: &str, timeout: Duration) -> Reply {
        if let Ok(reply) = tokio::time::timeout(timeout, &mut self.rx).await {
            return reply
                .unwrap_or_else(|_| Err(CdpError::exited("browser pipe closed")))
                .map_err(|mut e| {
                    if e.detached {
                        e.message = format!("{method}: {}", e.message);
                    }
                    e
                });
        }
        self.settle().unwrap_or_else(|| {
            Err(CdpError {
                timed_out: true,
                ..CdpError::new(format!("{method}: no reply within {timeout:?}"))
            })
        })
    }

    /// Hands a reply still to come to the late handler (or drops it) and
    /// returns `None`; returns the reply when it came just now.
    fn settle(&mut self) -> Option<Reply> {
        self.settled = true;
        let mut guard = lock(self.pending);
        match guard.as_mut().map(|calls| calls.waiting.remove(&self.id)) {
            Some(Some(entry)) => {
                if let (Some(calls), Some(on_late)) = (guard.as_mut(), self.on_late.take()) {
                    let waiter = Waiter::Abandoned(on_late);
                    calls.waiting.insert(self.id, Entry { waiter, ..entry });
                }
                None
            }
            _ => Some(
                self.rx
                    .try_recv()
                    .unwrap_or_else(|_| Err(CdpError::exited("browser exited"))),
            ),
        }
    }
}

impl Drop for Waiting<'_> {
    fn drop(&mut self) {
        if self.settled {
            return;
        }
        // Dropped with the call. A reply delivered meanwhile was never
        // read: the late handler gets it now.
        if let Some(Ok(value)) = self.settle()
            && let Some(on_late) = self.on_late.take()
        {
            on_late(value);
        }
    }
}

/// How much of the browser's stderr is kept: what it says while it starts.
const MAX_STDERR: u64 = 8 << 10;

/// How long a browser that exited gets to close its stderr, which a process
/// it started can still hold.
const STDERR_WITHIN: Duration = Duration::from_secs(1);

/// Starts the browser reading commands from `commands` and writing to
/// `replies`. This process keeps neither end. The browser keeps `holds` open.
#[cfg(unix)]
fn spawn_with_pipes(
    mut cmd: Command,
    commands: io::PipeReader,
    replies: io::PipeWriter,
    holds: Option<&std::fs::File>,
) -> io::Result<Child> {
    use std::os::fd::AsRawFd as _;
    use std::os::unix::process::CommandExt as _;
    let (r, w) = (commands.as_raw_fd(), replies.as_raw_fd());
    let held = holds.map(|file| file.as_raw_fd());
    // SAFETY: only async-signal-safe calls (fcntl, dup2, the system calls of
    // `skip_core_dumps`) between fork and exec. Duplicating above 10 first keeps dup2 correct even when a
    // source fd is already 3 or 4; dup2 clears close-on-exec on 3 and 4.
    unsafe {
        cmd.pre_exec(move || {
            if let Some(held) = held
                && libc::fcntl(held, libc::F_DUPFD, 10) < 0
            {
                return Err(io::Error::last_os_error());
            }
            let r2 = libc::fcntl(r, libc::F_DUPFD_CLOEXEC, 10);
            let w2 = libc::fcntl(w, libc::F_DUPFD_CLOEXEC, 10);
            if r2 < 0 || w2 < 0 || libc::dup2(r2, 3) < 0 || libc::dup2(w2, 4) < 0 {
                return Err(io::Error::last_os_error());
            }
            #[cfg(target_os = "linux")]
            skip_core_dumps();
            Ok(())
        });
    }
    clast_browser_os::process::ready_to_fork();
    cmd.spawn()
}

/// Has the kernel write no core dump of this process and its children. A
/// crashed renderer is gone only once its dump is written, and Chromium
/// reports the crash only then: on Ubuntu, whose dumps go through
/// systemd-coredump and apport, that took over 25 s (#687). A limit of 1 is
/// the one that also stops a dump handed to a program; 0 does not. The dump
/// would hold what the page did, too.
#[cfg(target_os = "linux")]
fn skip_core_dumps() {
    let mut limit = libc::rlimit {
        rlim_cur: 0,
        rlim_max: 0,
    };
    // SAFETY: both only read or write `limit`. Without them a crash is
    // reported late, no more.
    unsafe {
        if libc::getrlimit(libc::RLIMIT_CORE, &raw mut limit) == 0 {
            limit.rlim_cur = limit.rlim_max.min(1);
            libc::setrlimit(libc::RLIMIT_CORE, &raw const limit);
        }
    }
}

#[cfg(windows)]
fn spawn_with_pipes(
    mut cmd: Command,
    commands: io::PipeReader,
    replies: io::PipeWriter,
    holds: Option<&std::fs::File>,
) -> io::Result<Child> {
    use std::os::windows::io::{AsHandle as _, AsRawHandle as _};
    let (r, w) = (commands.as_raw_handle(), replies.as_raw_handle());
    cmd.arg(format!(
        "--remote-debugging-io-pipes={},{}",
        r as usize, w as usize
    ));
    let handles = [commands.as_handle(), replies.as_handle()];
    let mut child = clast_browser_os::process::spawn_with(&mut cmd, &handles)?;
    if let Some(file) = holds
        && let Err(e) = clast_browser_os::process::give(&child, file)
    {
        let _ = child.kill();
        return Err(e);
    }
    Ok(child)
}

/// The browser process and the one CDP connection to it. Dropping it kills
/// the process.
pub struct Browser {
    child: Mutex<Child>,
    pub cdp: Arc<Cdp>,
    /// The profile when the caller gave none ([`crate::LaunchOptions::profile`]).
    _profile: Option<tempfile::TempDir>,
    pub(crate) profile: std::path::PathBuf,
    pub(crate) saves: Arc<clast_browser_os::downloads::Saves>,
}

impl Browser {
    pub fn launch(executable: &Path, opts: &crate::LaunchOptions) -> io::Result<Self> {
        let temporary = match opts.profile {
            Some(_) => None,
            None => Some(
                tempfile::Builder::new()
                    .prefix("clast-browser-profile-")
                    .tempdir()?,
            ),
        };
        let profile = opts.profile.as_deref().unwrap_or_else(|| {
            let made = temporary.as_ref();
            made.expect("made when none is given").path()
        });
        let (to_chrome_r, to_chrome_w) = io::pipe()?;
        let (from_chrome_r, from_chrome_w) = io::pipe()?;

        let mut cmd = Command::new(executable);
        cmd.arg("--remote-debugging-pipe")
            .arg(format!("--user-data-dir={}", profile.display()))
            .args([
                "--no-first-run",
                "--no-default-browser-check",
                "--disable-background-networking",
                "--disable-component-update",
                "--disable-sync",
                "--disable-dev-shm-usage",
                "--mute-audio",
                "--hide-scrollbars",
            ]);
        // Chromium asks Windows for a random local port on each connection.
        // Windows 11 and Server 2025 fail about 1 in 20,000 of those with
        // ERR_NO_BUFFER_SPACE while ports are free, to any address, and the
        // page load or request with it (#595).
        #[cfg(windows)]
        cmd.arg("--disable-features=TcpPortRandomizationWin");
        if opts.no_sandbox {
            cmd.arg("--no-sandbox");
        }
        if let Some((w, h)) = opts.window_size {
            cmd.arg(format!("--window-size={w},{h}"));
        }
        if let Some(scale) = opts.scale {
            cmd.arg(format!("--force-device-scale-factor={scale}"));
        }
        if opts.isolate_sites {
            cmd.arg("--site-per-process");
        }
        cmd.arg("about:blank")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::piped());

        let mut child = spawn_with_pipes(cmd, to_chrome_r, from_chrome_w, opts.holds.as_deref())?;

        let pending: Pending = Arc::new(Mutex::new(Some(Calls::default())));
        let (events, _) = broadcast::channel(1024);
        let routes: Routes = Arc::default();
        let revisions: Revisions = Arc::default();
        let (out, mut out_rx) = mpsc::unbounded_channel::<Vec<u8>>();

        let mut from_stderr = child.stderr.take().expect("piped");
        let (stderr_closed, stderr) = std_mpsc::channel();
        std::thread::Builder::new()
            .name("chromium-stderr".into())
            .spawn(move || {
                let mut kept = Vec::new();
                let _ = (&mut from_stderr).take(MAX_STDERR).read_to_end(&mut kept);
                // Keep reading so a full pipe never blocks the browser.
                let _ = io::copy(&mut from_stderr, &mut io::sink());
                let _ = stderr_closed.send(String::from_utf8_lossy(&kept).into_owned());
            })?;

        let mut writer = to_chrome_w;
        std::thread::Builder::new()
            .name("cdp-writer".into())
            .spawn(move || {
                while let Some(bytes) = out_rx.blocking_recv() {
                    if writer.write_all(&bytes).is_err() {
                        break;
                    }
                }
            })?;

        let reader_pending = pending.clone();
        let weak_events = events.downgrade();
        let reader_events = events;
        let reader_routes = routes.clone();
        let reader_revisions = revisions.clone();
        let commands = Arc::new(Commands {
            next_id: AtomicU64::new(1),
            out,
            file_events: Mutex::new(Some(Vec::new())),
            held_pages: Mutex::default(),
            adopts: opts.adopt_popups,
            service_workers: Mutex::default(),
        });
        // Weak: the writer ends with the last sender.
        let reader_commands = Arc::downgrade(&commands);
        let failure = Arc::new(OnceLock::new());
        let reader_failure = failure.clone();
        std::thread::Builder::new()
            .name("cdp-reader".into())
            .spawn(move || {
                let mut reader = BufReader::new(from_chrome_r);
                if reader.fill_buf().is_ok_and(<[u8]>::is_empty) {
                    let stderr = stderr.recv_timeout(STDERR_WITHIN).unwrap_or_default();
                    let why = reader_failure.get_or_init(|| launch_failure(&stderr));
                    fail_pending(&reader_pending, why);
                }
                read_loop(
                    reader,
                    reader_pending,
                    reader_events,
                    reader_routes,
                    reader_revisions,
                    reader_commands,
                )
            })?;

        Ok(Self {
            child: Mutex::new(child),
            cdp: Arc::new(Cdp {
                commands,
                launch_failure: failure,
                timeout: opts.call_timeout,
                scale: opts.scale.unwrap_or(1.0),
                pending,
                events: weak_events,
                routes,
                revisions,
            }),
            profile: profile.to_path_buf(),
            saves: Arc::default(),
            _profile: temporary,
        })
    }

    pub fn pid(&self) -> u32 {
        lock(&self.child).id()
    }

    /// Asks the browser to quit, so it writes its profile out, and kills it
    /// if it is still running after `within`. Returns once it is gone.
    pub async fn close(&self, within: Duration) {
        let deadline = tokio::time::Instant::now() + within;
        let quit = self.cdp.call(None, "Browser.close", json!({}));
        let _ = tokio::time::timeout_at(deadline, quit).await;
        while matches!(lock(&self.child).try_wait(), Ok(None))
            && tokio::time::Instant::now() < deadline
        {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        let mut child = lock(&self.child);
        let _ = child.kill();
        let _ = child.wait();
    }
}

impl Drop for Browser {
    fn drop(&mut self) {
        let child = self.child.get_mut().unwrap_or_else(|e| e.into_inner());
        let _ = child.kill();
        let _ = child.wait();
    }
}

/// What a browser that exited while it started needs, from its `stderr`.
fn launch_failure(stderr: &str) -> String {
    const HELP: &str =
        "https://github.com/clast-dev/browser/blob/main/docs/releases.md#linux-prerequisites";
    if let Some((_, rest)) = stderr.split_once("error while loading shared libraries: ") {
        let library = rest.split(':').next().unwrap_or(rest);
        return format!(
            "Chromium cannot start without the system library {library}. \
             Install the packages listed at {HELP}"
        );
    }
    if stderr.contains("No usable sandbox") {
        return format!(
            "Chromium cannot start because this system blocks its sandbox. \
             Allow the sandbox as described at {HELP}"
        );
    }
    let mut lines = stderr.lines().filter(|l| !l.trim().is_empty());
    let reason = lines
        .clone()
        .find(|l| l.contains(":FATAL:"))
        .or_else(|| lines.next_back());
    match reason {
        Some(line) => {
            let line: String = line.trim().chars().take(300).collect();
            format!("browser exited while starting: {line}")
        }
        None => "browser exited while starting".into(),
    }
}

/// The id of a reply Chromium wrote, read from its leading `{"id":N` when
/// the message as a whole does not parse. Events start with `"method"`.
fn reply_id(json: &[u8]) -> Option<u64> {
    let digits = json.strip_prefix(b"{\"id\":")?;
    let end = digits.iter().position(|b| !b.is_ascii_digit())?;
    std::str::from_utf8(&digits[..end]).ok()?.parse().ok()
}

/// Hands reply `id`'s result to its waiter. Delivers under the lock (see
/// `Pending`); runs a late handler outside it, since it may send another
/// command.
fn deliver(pending: &Pending, id: u64, result: Reply) {
    let late = {
        let mut guard = lock(pending);
        let entry = guard.as_mut().and_then(|calls| calls.waiting.remove(&id));
        match entry.map(|e| e.waiter) {
            Some(Waiter::Caller(tx)) => {
                let _ = tx.send(result);
                None
            }
            Some(Waiter::Abandoned(on_late)) => result
                .ok()
                .map(|v| Box::new(move || on_late(v)) as Box<dyn FnOnce() + Send>),
            Some(Waiter::Refused(instead)) => result.is_err().then_some(instead),
            Some(Waiter::Answered(then)) => Some(then),
            None => None,
        }
    };
    if let Some(late) = late {
        late();
    }
}

fn read_loop(
    mut reader: impl BufRead,
    pending: Pending,
    events: broadcast::Sender<Event>,
    routes: Routes,
    revisions: Revisions,
    commands: Weak<Commands>,
) {
    let mut buf = Vec::new();
    let mut next_dialog = 0;
    let mut next_link = 0_u64;
    let mut workers = HashSet::new();
    loop {
        buf.clear();
        match reader.read_until(0, &mut buf) {
            Ok(0) | Err(_) => break,
            Ok(_) => {}
        }
        if buf.last() == Some(&0) {
            buf.pop();
        }
        let parsed = serde_json::from_slice::<Value>(&buf).or_else(|e| {
            if replace_lone_surrogates(&mut buf) {
                serde_json::from_slice(&buf)
            } else {
                Err(e)
            }
        });
        let mut msg = match parsed {
            Ok(msg) => msg,
            Err(e) => {
                // A reply that still does not parse fails its caller now
                // rather than at its deadline.
                if let Some(id) = reply_id(&buf) {
                    let err = CdpError::new(format!("unreadable browser reply: {e}"));
                    deliver(&pending, id, Err(err));
                }
                continue;
            }
        };
        if let Some(id) = msg.get("id").and_then(Value::as_u64) {
            let result = match msg.get_mut("error") {
                Some(err) => Err(CdpError::new(
                    err.get("message")
                        .and_then(Value::as_str)
                        .unwrap_or("unknown CDP error")
                        .to_owned(),
                )),
                None => Ok(msg
                    .get_mut("result")
                    .map(Value::take)
                    .unwrap_or(Value::Null)),
            };
            deliver(&pending, id, result);
        } else if let Some(method) = msg.get("method").and_then(Value::as_str) {
            let method = method.to_owned();
            let session = msg
                .get("sessionId")
                .and_then(Value::as_str)
                .map(str::to_owned);
            let mut params = msg
                .get_mut("params")
                .map(Value::take)
                .unwrap_or(Value::Null);
            if session.is_none() && worker_event(&mut workers, &revisions, &method, &params) {
                continue;
            }
            if session.is_none()
                && method == ATTACHED
                && params["targetInfo"]["type"] == "service_worker"
            {
                if let Some(commands) = commands.upgrade() {
                    let tracked = lock(&revisions);
                    start_service_worker(&revisions, &tracked, &pending, &commands, &params, None);
                }
                continue;
            }
            if session.is_none()
                && method == ATTACHED
                && params["waitingForDebugger"] == true
                && let Some(commands) = commands.upgrade()
            {
                let event = Event {
                    session: None,
                    method: method.clone(),
                    params: params.clone(),
                };
                if commands.held_page(&event) {
                    continue;
                }
            }
            if method == LINK_OPENS {
                let new = matches!(params["disposition"].as_str(), Some("newTab" | "newWindow"));
                let asks = session.as_ref().filter(|_| new).and_then(|session| {
                    let mut tracked = lock(&revisions);
                    let page = page_of(&mut tracked, session)?;
                    let behind = page.gesture.take(true);
                    Some(Event {
                        session: Some(page.session.clone()),
                        method: method.clone(),
                        params: json!({
                            "userGesture": behind.is_some(), "behind": behind, "link": next_link,
                        }),
                    })
                });
                if let (Some(asks), Some(commands)) = (asks, commands.upgrade()) {
                    if asks.params["userGesture"] == true {
                        params["link"] = json!(next_link);
                        commands.file_event(session.as_deref(), &method, &params);
                    }
                    commands.held_page(&asks);
                    next_link += 1;
                }
                continue;
            }
            if method == "Page.windowOpen"
                && params["userGesture"] == true
                && let Some(session) = &session
                // One of a frame with its own session is no tab.
                && let Some(page) = lock(&revisions).get_mut(session)
            {
                params["userGesture"] = json!(!page.gesture.is_linked());
                params["behind"] = json!(page.gesture.take(false));
            }
            // Recorded before any state below changes, so a caller that saw
            // the change finds the event in the tab's log.
            if let Some(session) = &session
                && !request_rules::is_probe(&params)
            {
                let tracked = lock(&revisions);
                let page = tracked.get(session).or_else(|| {
                    // A rule's answer to a worker's script, which the page
                    // asked for, reaches only the worker.
                    let mut pages = tracked.values();
                    (method == "Network.responseReceived")
                        .then(|| pages.find(|t| t.workers.contains_key(session)))?
                });
                if let Some(page) = page {
                    lock(&page.log).record(&method, &params);
                }
            }
            if method == "Target.detachedFromTarget"
                && session.is_none()
                && let Some(gone) = params.get("sessionId").and_then(Value::as_str)
            {
                // First, for a call that this fails may ask at once.
                let mut tracked = lock(&revisions);
                if let Some(page) = tracked.get_mut(gone) {
                    page.detached = true;
                }
                if let Some(commands) = commands.upgrade() {
                    lock(&commands.service_workers).gone(gone);
                    commands.settle_service_workers(&tracked);
                }
                drop(tracked);
                fail_session(&pending, gone);
                lock(&routes).remove(&(gone.to_owned(), PAUSED.to_owned()));
            }
            if let Some(session) = &session {
                match method.as_str() {
                    "Inspector.targetCrashed" => fail_crashed(&pending, session),
                    "Inspector.targetReloadedAfterCrash" => {
                        if let Some(calls) = lock(&pending).as_mut() {
                            calls.crashed.remove(session);
                        }
                    }
                    _ => {}
                }
            }
            if method == PAUSED
                && let Some(session) = &session
            {
                // Whoever took them ([`Cdp::take_requests`]) answers them.
                if let Some(params) = deliver_routed(&routes, session, &method, params) {
                    answer_paused(&revisions, &pending, &commands, session, &params);
                }
                continue;
            }
            if let (Some(session), Some(commands)) = (&session, commands.upgrade())
                && service_worker_event(&revisions, &pending, &commands, session, &method)
            {
                continue;
            }
            let handled_frame = session.as_ref().is_some_and(|page| {
                frame_event(&revisions, &pending, &commands, page, &method, &params)
            });
            if handled_frame
                && let ("Target.detachedFromTarget", Some(gone)) =
                    (method.as_str(), params["sessionId"].as_str())
            {
                fail_session(&pending, gone);
            }
            let file_only = matches!(
                method.as_str(),
                "Page.fileChooserOpened"
                    | "Page.downloadWillBegin"
                    | "Browser.downloadWillBegin"
                    | "Browser.downloadProgress"
            );
            let file_event = file_only
                || match method.as_str() {
                    "Page.frameNavigated"
                    | "Page.documentOpened"
                    | "Page.frameDetached"
                    | "Target.detachedFromTarget"
                    | "Inspector.detached"
                    | "Inspector.targetCrashed"
                    | "Target.targetCrashed"
                    | "Target.targetCreated"
                    | "Target.targetInfoChanged"
                    | "Target.targetDestroyed" => true,
                    "Target.attachedToTarget" => params["targetInfo"]["type"] == "iframe",
                    "Runtime.executionContextCreated" => {
                        params["context"]["auxData"]["isDefault"] == true
                    }
                    _ => false,
                };
            if file_event && let Some(commands) = commands.upgrade() {
                commands.file_event(session.as_deref(), &method, &params);
            }
            if handled_frame || file_only {
                continue;
            }
            if method == "Page.frameNavigated"
                && let Some(frame) = params.get("frame")
                && frame.get("parentId").is_none()
                && let Some(session) = &session
                && let Some(tracked) = lock(&revisions).get_mut(session)
            {
                tracked.revision.fetch_add(1, Ordering::Relaxed);
                if let Some(calls) = lock(&pending).as_mut() {
                    calls.stuck.remove(session);
                }
                // An earlier load that commits now ends no later one.
                let loader = frame.get("loaderId").and_then(Value::as_str);
                tracked
                    .opening
                    .send_if_modified(|now| now.end(|awaited| loader.is_none_or(|l| l == awaited)));
                // A dialog cannot outlive its document.
                tracked.dialog.send_replace(None);
                // Each time, as the renderer may die before it hears it, and
                // not when it starts: its first document would take that away.
                if tracked.show_late
                    && let Some(commands) = commands.upgrade()
                {
                    let (method, params) = show();
                    commands.send_and_forget(Some(session), method, params);
                }
                // Here, in the reader, so that they go before any input.
                if std::mem::take(&mut tracked.first_page)
                    && let Some(commands) = commands.upgrade()
                {
                    for (method, params) in crate::first_page_scripts() {
                        commands.send_and_forget(Some(session), method, params);
                    }
                }
            }
            // The session whose page is gone has no dialog either.
            let ended = match (method.as_str(), &session) {
                ("Target.detachedFromTarget", None) => {
                    params.get("sessionId").and_then(Value::as_str)
                }
                ("Inspector.detached" | "Inspector.targetCrashed", Some(s)) => Some(s.as_str()),
                _ => None,
            };
            if let Some(ended) = ended
                && let Some(tracked) = lock(&revisions).get(ended)
            {
                tracked.dialog.send_replace(None);
                tracked.opening.send_if_modified(|now| now.end(|_| true));
                tracked.loading.store(false, Ordering::Relaxed);
            }
            if let Some(session) = &session
                && let Some(tracked) = lock(&revisions).get(session)
            {
                let in_main = params["frameId"] == tracked.main.as_str();
                match method.as_str() {
                    "Page.frameStartedNavigating" if in_main => {
                        let kind = params["navigationType"].as_str();
                        if !matches!(kind, Some("sameDocument" | "historySameDocument")) {
                            let loader = params["loaderId"].as_str().unwrap_or_default();
                            tracked.opening.send_modify(|now| {
                                now.loader = Some(loader.to_owned());
                                now.url = params["url"].as_str().unwrap_or_default().to_owned();
                                now.begun += 1;
                            });
                        }
                    }
                    "Page.frameStartedLoading" if in_main => {
                        tracked.loading.store(true, Ordering::Relaxed);
                    }
                    // Stopped, or the answer was no page.
                    "Page.frameStoppedLoading" if in_main => {
                        tracked.opening.send_if_modified(|now| now.end(|_| true));
                        tracked.loading.store(false, Ordering::Relaxed);
                    }
                    // The awaited document's request ended without one: a
                    // 204, a download, a block. The frame stops loading only
                    // once the page before has, which may still stream.
                    "Network.loadingFailed" => {
                        let request = params["requestId"].as_str();
                        tracked
                            .opening
                            .send_if_modified(|now| now.end(|awaited| Some(awaited) == request));
                    }
                    "Page.javascriptDialogOpening" => {
                        next_dialog += 1;
                        let id = next_dialog;
                        tracked.dialog.send_replace(shown_of(id, &params));
                    }
                    "Page.javascriptDialogClosed" => {
                        tracked.dialog.send_replace(None);
                    }
                    _ => {}
                }
            }
            let params = match &session {
                Some(s) => deliver_routed(&routes, s, &method, params),
                None => Some(params),
            };
            if let Some(params) = params {
                let _ = events.send(Event {
                    session,
                    method,
                    params,
                });
            }
        }
    }
    fail_pending(&pending, "browser exited");
    if let Some(commands) = commands.upgrade() {
        *lock(&commands.file_events) = None;
    }
}

/// Shows a page that a freeze hid, as headless pages are shown before any.
pub(crate) fn show() -> (&'static str, Value) {
    (
        "Emulation.setFocusEmulationEnabled",
        json!({ "enabled": true }),
    )
}

/// Has the browser attach to every frame of a session's page that has a
/// renderer of its own, now and later. When `held`, each new one waits until
/// its requests are. Chromium then stops new workers and worklets too, also ones it
/// does not attach to, so it attaches to them for [`frame_event`] to start them;
/// their requests are held with the page's.
pub(crate) fn follow_frames(held: bool) -> (&'static str, Value) {
    match held {
        true => attach_to(&["iframe", "worker", "worklet"], true),
        false => attach_to(&["iframe"], false),
    }
}

/// [`follow_frames`] for a page that holds nothing. Its dedicated workers too:
/// only their sessions say that a script which came without the network ran.
pub(crate) fn follow_page() -> (&'static str, Value) {
    attach_to(&["iframe", "worker"], false)
}

/// Ends the wait of [`follow_frames`]. The browser hears of it before the page
/// does, so it stays attached to workers: one the page still stopped would
/// otherwise never start.
fn stop_holding() -> (&'static str, Value) {
    attach_to(&["iframe", "worker", "worklet"], false)
}

/// Has the browser's own session attach to every new page, for whoever adopts
/// it, and to every service worker, new ones held until they are let go.
pub(crate) fn attach_browser(pages: bool, service_workers: bool) -> (&'static str, Value) {
    let types = [(pages, "page"), (service_workers, "service_worker")];
    let types: Vec<_> = types.iter().filter(|of| of.0).map(|of| of.1).collect();
    let (method, mut params) = attach_to(&types, !types.is_empty());
    params["autoAttach"] = json!(!types.is_empty());
    (method, params)
}

fn attach_to(types: &[&str], held: bool) -> (&'static str, Value) {
    let filter = types.iter().map(|of| json!({ "type": of }));
    let params = json!({
        "autoAttach": true,
        // Otherwise the page never waits for this process.
        "waitForDebuggerOnStart": held,
        "flatten": true,
        "filter": filter.collect::<Vec<_>>(),
    });
    ("Target.setAutoAttach", params)
}

/// Has the browser hold the page's requests no longer, once it has no rule
/// and no request under way that a redirect could still take elsewhere with a
/// rule's body. Until then the reader lets every other one go on. A request
/// that outlives its session, a `keepalive` fetch or a beacon, is out of
/// reach, and no event marks such a fetch.
fn let_go(page: &mut Tracked, commands: &Commands) {
    let idle = page.replaced.is_empty() && lock(&page.rules).is_empty();
    if !page.holding || page.adding || !idle {
        return;
    }
    page.holding = false;
    // Other conditions than the computer's need the domain that `hold` ends.
    let reports = !page.conditions().is_online();
    let frames = page.frames.values().map(|frame| (frame, reports));
    for (session, own) in [(&page.session, true)].into_iter().chain(frames) {
        let hold = request_rules::hold(false, own).into_iter();
        for (method, params) in hold.chain([page.follow()]) {
            commands.send_and_forget(Some(session), method, params);
        }
    }
    for worker in page.workers.keys() {
        let (method, params) = page.follow();
        commands.send_and_forget(Some(worker), method, params);
    }
}

/// Answers a request the browser holds for the tab's rules, or one of a service
/// worker ([`ServiceWorkers`]). Here, in the reader: no lost event, closed tab
/// or slow caller can leave one held.
fn answer_paused(
    revisions: &Revisions,
    pending: &Pending,
    commands: &Weak<Commands>,
    session: &str,
    params: &Value,
) {
    let (Some(commands), Some(request)) = (commands.upgrade(), params["requestId"].as_str()) else {
        return;
    };
    if request_rules::is_probe(params) {
        let stop = json!({ "requestId": request, "errorReason": "BlockedByClient" });
        let probed = page_of(&mut lock(revisions), session).map(|page| page.probed.clone());
        // Only then: the target closes next, which lets go what is still held.
        let stopped = Waiter::Answered(Box::new(move || {
            if let Some(probed) = probed {
                probed.send_replace(true);
            }
        }));
        send_from_reader(
            pending,
            &commands,
            session,
            "Fetch.failRequest",
            stop,
            stopped,
        );
        return;
    }
    let changed = page_of(&mut lock(revisions), session).and_then(|page| {
        let mut rules = lock(&page.rules);
        request_rules::answer(&mut rules, &mut page.replaced, session, params)
    });
    let Some((method, mut answer)) = changed else {
        let go_on = json!({ "requestId": request });
        // Locked, so that no change ends the session between the two.
        let _changes = lock(revisions);
        // Chromium may let it go before the conditions it just got apply.
        if lock(&commands.service_workers).offline(session) {
            let fail = json!({ "requestId": request, "errorReason": "InternetDisconnected" });
            commands.send_and_forget(Some(session), "Fetch.failRequest", fail);
            // Without this one, which it refuses, it would fetch the context's
            // workers anew before each page load once the session ends: it
            // remembers whether the last answer changed anything.
        }
        commands.send_and_forget(Some(session), "Fetch.continueRequest", go_on);
        return;
    };
    answer["requestId"] = json!(request);
    // An answer the browser does not take leaves the request held. Going on
    // and failing have nothing in them it could refuse.
    let fail = json!({ "requestId": request, "errorReason": "Failed" });
    let (sender, owner) = (Arc::downgrade(&commands), session.to_owned());
    let instead = move || {
        if let Some(commands) = sender.upgrade() {
            commands.send_and_forget(Some(&owner), "Fetch.failRequest", fail);
        }
    };
    let instead = Waiter::Refused(Box::new(instead));
    send_from_reader(pending, &commands, session, method, answer, instead);
}

/// Sends a command from the reader, which cannot wait for its answer.
fn send_from_reader(
    pending: &Pending,
    commands: &Commands,
    session: &str,
    method: &str,
    params: Value,
    waiter: Waiter,
) {
    let id = commands.next_id.fetch_add(1, Ordering::Relaxed);
    if let Some(calls) = lock(pending).as_mut() {
        let entry = Entry {
            session: Some(session.to_owned()),
            in_renderer: needs_renderer(method),
            sizes: SIZES.contains(&method),
            waiter,
        };
        calls.waiting.insert(id, entry);
    }
    commands.send(id, Some(session), method, params);
}

fn end(coming: &Coming, which: impl Fn(&Navigation) -> bool) {
    coming.send_if_modified(|coming| {
        let before = coming.len();
        coming.retain(|navigation| !which(navigation));
        coming.len() != before
    });
}

/// The renderer of `session` shows the document of `frame`, as Chromium
/// describes one. Those it overtook never will. A new `page` ends those of the
/// last one's frames too.
fn shows(coming: &Coming, session: &str, page: bool, frame: &Value) {
    let (id, loader) = (frame["id"].as_str(), frame["loaderId"].as_str());
    coming.send_if_modified(|coming| {
        let of_frame = |n: &Navigation| Some(n.frame.as_str()) == id;
        let shown = |n: &Navigation| of_frame(n) && Some(n.loader.as_str()) == loader;
        let Some(at) = coming.iter().position(shown) else {
            return false;
        };
        coming[at].commits = true;
        coming[at].shown = Some(session.to_owned());
        let mut index = 0..;
        coming.retain(|n| index.next() >= Some(at) || !(page || of_frame(n)));
        true
    });
}

/// Has the browser hold the requests of a document that a frame with its own
/// renderer brought to `session`'s. Chromium gives such a document a way to the
/// network that no session holds. It can replace that only once it knows that
/// the document shows, so after the renderer's next answer
/// ([`crate::Shared::documents_arrive`]).
fn hold_returned(
    revisions: &Revisions,
    pending: &Pending,
    commands: &Weak<Commands>,
    session: &str,
) {
    let Some(commands) = commands.upgrade() else {
        return;
    };
    let (sender, page, owner) = (
        Arc::downgrade(&commands),
        Arc::downgrade(revisions),
        session.to_owned(),
    );
    let then = move || {
        let (Some(commands), Some(revisions)) = (sender.upgrade(), page.upgrade()) else {
            return;
        };
        let mut revisions = lock(&revisions);
        if page_of(&mut revisions, &owner).is_some_and(|page| page.holding) {
            let (method, params) = request_rules::hold_all();
            commands.send_and_forget(Some(&owner), method, params);
        }
    };
    let then = Waiter::Answered(Box::new(then));
    let ask = "Page.getFrameTree";
    send_from_reader(pending, &commands, session, ask, json!({}), then);
}

/// Keeps [`Tracked::coming`] by an event of the page's own session (`own`),
/// or of one of its frames.
fn follow_navigation(coming: &Coming, session: &str, own: bool, method: &str, params: &Value) {
    let text = |value: &Value| value.as_str().unwrap_or_default().to_owned();
    let is = |value: &Value, text: &str| value.as_str() == Some(text);
    match method {
        "Page.frameStartedNavigating" => {
            let kind = params["navigationType"].as_str();
            if matches!(kind, Some("sameDocument" | "historySameDocument")) {
                return;
            }
            let answers = params["url"]
                .as_str()
                .is_some_and(|u| u.starts_with("http"));
            let navigation = Navigation {
                frame: text(&params["frameId"]),
                loader: text(&params["loaderId"]),
                // A frame's session reports no requests before the first rule.
                commits: !(own && answers),
                returns: false,
                attaches: false,
                shown: None,
            };
            coming.send_modify(|coming| coming.push(navigation));
        }
        "Network.responseReceived" => {
            let request = params["requestId"].as_str();
            coming.send_if_modified(|coming| {
                let answered = coming
                    .iter_mut()
                    .find(|n| Some(n.loader.as_str()) == request);
                answered.is_some_and(|navigation| !std::mem::replace(&mut navigation.commits, true))
            });
        }
        // The browser gives a frame the address of its document only once it
        // shows it. The frame's own session may come too late to say so, and
        // a script may keep the frame from answering.
        "Target.attachedToTarget" if params["targetInfo"]["url"] == "" => {
            let frame = params["targetInfo"]["targetId"].as_str();
            coming.send_modify(|coming| {
                let of_frame = coming
                    .iter_mut()
                    .filter(|n| Some(n.frame.as_str()) == frame);
                of_frame.for_each(|navigation| navigation.attaches = true);
            });
        }
        // Chromium may take that session away and give another one then.
        "Target.attachedToTarget" | "Target.targetInfoChanged" => {
            if params["targetInfo"]["url"] == "" {
                return;
            }
            let frame = &params["targetInfo"]["targetId"];
            end(coming, |n| n.attaches && is(frame, &n.frame));
        }
        "Page.frameNavigated" => {
            let frame = &params["frame"];
            shows(coming, session, own && frame["parentId"].is_null(), frame);
        }
        "Network.loadingFailed" => end(coming, |n| is(&params["requestId"], &n.loader)),
        "Page.frameDetached" if params["reason"] != "swap" => {
            end(coming, |n| is(&params["frameId"], &n.frame));
        }
        // Chromium says so only once nothing is on its way to the frame, also
        // when a page kept its place (`beforeunload`).
        "Page.frameStoppedLoading" => end(coming, |n| is(&params["frameId"], &n.frame)),
        _ => {}
    }
}

/// Has the browser tell of every dedicated worker and, for a window, of every
/// page. A later call replaces the types of an earlier one, and they are also
/// what `Target.getTargets` lists without a filter of its own.
pub(crate) fn discover(pages: bool) -> (&'static str, Value) {
    let types: &[&str] = if pages {
        &["page", "worker"]
    } else {
        &["worker"]
    };
    let filter: Vec<_> = types.iter().map(|of| json!({ "type": of })).collect();
    let params = json!({ "discover": true, "filter": filter });
    ("Target.setDiscoverTargets", params)
}

/// Takes what the browser says about a dedicated worker ([`discover`]); true
/// for such an event. The page's session may never hear of one that ends in its
/// first moments, but the browser tells of each end.
fn worker_event(
    workers: &mut HashSet<String>,
    revisions: &Revisions,
    method: &str,
    params: &Value,
) -> bool {
    let info = &params["targetInfo"];
    match method {
        "Target.targetCreated" if info["type"] == "worker" => {
            workers.extend(info["targetId"].as_str().map(str::to_owned));
            true
        }
        "Target.targetInfoChanged" => info["type"] == "worker",
        "Target.targetDestroyed" => {
            let gone = params["targetId"].as_str();
            let Some(script) = gone.filter(|gone| workers.remove(*gone)) else {
                return false;
            };
            // A worker has the id of the request for its script.
            for page in lock(revisions).values() {
                lock(&page.log).worker_ended(script);
            }
            true
        }
        _ => false,
    }
}

/// Keeps [`Tracked::bound`] by an event of the page's own session (`own`), or
/// of one of its frames; whether that changed.
fn follow_bound(page: &mut Tracked, own: bool, method: &str, params: &Value) -> bool {
    let text = |value: &Value| value.as_str().unwrap_or_default().to_owned();
    let before = page.bound.len();
    match method {
        "Page.frameStartedNavigating" => {
            let kind = params["navigationType"].as_str();
            if matches!(kind, Some("sameDocument" | "historySameDocument")) {
                return false;
            }
            let frame = text(&params["frameId"]);
            let Some(site) = site_data::origin(&text(&params["url"])) else {
                return page.bound.remove(&frame).is_some();
            };
            let loader = text(&params["loaderId"]);
            page.bound.insert(frame, Bound { loader, site });
            return true;
        }
        // A worker's answer can send it on to another site, whose worker is
        // asked next.
        "Network.requestWillBeSent" if params["redirectResponse"].is_object() => {
            let to = site_data::origin(&text(&params["request"]["url"]));
            let mut bound = page.bound.values_mut();
            let on = bound.find(|to| params["requestId"] == to.loader.as_str());
            let (Some(on), Some(site)) = (on, to) else {
                return false;
            };
            on.site = site;
            return true;
        }
        "Network.loadingFailed" => {
            page.bound
                .retain(|_, to| params["requestId"] != to.loader.as_str());
        }
        "Page.frameStoppedLoading" => {
            page.bound.remove(&text(&params["frameId"]));
        }
        "Page.frameDetached" if params["reason"] != "swap" => {
            page.bound.remove(&text(&params["frameId"]));
        }
        // Its frames went with it. The page itself may still get there.
        "Inspector.targetCrashed" if own => {
            page.bound.retain(|frame, _| *frame == page.main);
        }
        _ => {}
    }
    page.bound.len() != before
}

/// Takes an event about a frame with a renderer of its own; true when nobody
/// else wants it. Such a frame gets the scripts that tell password fields as
/// soon as it is attached, as the page's session gives them to the others.
fn frame_event(
    revisions: &Revisions,
    pending: &Pending,
    commands: &Weak<Commands>,
    session: &str,
    method: &str,
    params: &Value,
) -> bool {
    let mut tracked = lock(revisions);
    let own = tracked.contains_key(session);
    let Some(page) = page_of(&mut tracked, session) else {
        return false;
    };
    if follow_bound(page, own, method, params)
        && let Some(commands) = commands.upgrade()
        && lock(&commands.service_workers).watched()
    {
        commands.settle_service_workers(&tracked);
    }
    let Some(page) = page_of(&mut tracked, session) else {
        return false;
    };
    if method == "Page.frameNavigated" && page.holding {
        let shown = params["frame"]["loaderId"].as_str();
        let returned = |n: &Navigation| n.returns && Some(n.loader.as_str()) == shown;
        if page.coming.borrow().iter().any(returned) {
            hold_returned(revisions, pending, commands, session);
        }
    }
    follow_navigation(&page.coming, session, own, method, params);
    if let Some(frame) = note_watch::changed_frame(method, params)
        && frame != page.main
    {
        page.notes.frame_changed(frame);
    }
    match method {
        "Target.attachedToTarget" => {
            let (Some(frame), Some(attached), Some(commands)) = (
                params["targetInfo"]["targetId"].as_str(),
                params["sessionId"].as_str(),
                commands.upgrade(),
            ) else {
                return true;
            };
            // It asks for nothing itself: its page loads its modules.
            if params["targetInfo"]["type"] == "worklet" {
                let go = "Runtime.runIfWaitingForDebugger";
                commands.send_and_forget(Some(attached), go, json!({}));
                return true;
            }
            if params["targetInfo"]["type"] == "service_worker" {
                let owner = page.session.clone();
                start_service_worker(
                    revisions,
                    &tracked,
                    pending,
                    &commands,
                    params,
                    Some(&owner),
                );
                return true;
            }
            let conditions = page.conditions();
            let online = conditions.is_online();
            let mut setup = Vec::new();
            if params["targetInfo"]["type"] == "worker" {
                // A worker has the id of the request for its script.
                page.workers.insert(attached.to_owned(), frame.to_owned());
                lock(&page.log).worker_started(frame);
                if page.holding || !online {
                    setup.extend([request_rules::report(), page.follow()]);
                } else if page.holds_parts() {
                    setup.push(page.follow());
                }
                setup.extend(lock(&page.setup).for_worker(false));
                if !online {
                    setup.push(network_conditions::requests(conditions));
                }
                if !lock(&page.rules).is_empty() {
                    setup.push(request_rules::bypass(true));
                }
            } else {
                page.frames.insert(frame.to_owned(), attached.to_owned());
                if page.holding {
                    setup.extend(request_rules::hold(true, false));
                }
                if !online {
                    setup.extend([
                        request_rules::report(),
                        network_conditions::requests(conditions),
                    ]);
                }
                if !lock(&page.rules).is_empty() {
                    setup.push(request_rules::bypass(true));
                }
                // The scripts reach later documents only with `Page` enabled, and
                // bindings report only with `Runtime`.
                let enable = ["Page.enable", "Runtime.enable"].map(|method| (method, json!({})));
                setup.extend(enable);
                setup.extend(crate::password_setup());
                if page.intercept_picker {
                    setup.push(crate::file_activity::intercept_picker());
                }
                setup.extend(lock(&page.setup).for_frame(false));
                setup.push(match online {
                    true => follow_frames(page.holds_parts()),
                    false => page.follow(),
                });
            }
            // Also when the event says that it does not wait: the browser leaves
            // the hold before the page does ([`stop_holding`]).
            setup.push(("Runtime.runIfWaitingForDebugger", json!({})));
            for (method, params) in setup {
                commands.send_and_forget(Some(attached), method, params);
            }
            true
        }
        "Target.detachedFromTarget" => {
            let gone = params["sessionId"].as_str();
            let left = page.frames.iter().find(|(_, s)| Some(s.as_str()) == gone);
            if let Some((frame, _)) = left {
                page.notes.frame_changed(frame);
                page.coming.send_modify(|coming| {
                    let of_frame = coming.iter_mut().filter(|n| n.frame == *frame);
                    of_frame.for_each(|navigation| navigation.returns = true);
                });
            }
            page.frames.retain(|_, frame| Some(frame.as_str()) != gone);
            if let Some(gone) = gone {
                page.workers.remove(gone);
            }
            page.replaced
                .retain(|_, r| Some(r.session.as_str()) != gone);
            if let Some(commands) = commands.upgrade() {
                let_go(page, &commands);
                if let Some(gone) = gone {
                    lock(&commands.service_workers).gone(gone);
                    commands.settle_service_workers(&tracked);
                }
            }
            true
        }
        "Inspector.workerScriptLoaded" => {
            if let Some(script) = page.workers.get(session) {
                lock(&page.log).worker_ran(script);
            }
            true
        }
        // The renderer that comes back for the same page has forgotten what
        // `navigator` said.
        "Inspector.targetReloadedAfterCrash"
            if own && (page.bypass_late || page.network_late || !page.conditions().is_online()) =>
        {
            // Every time: this renderer may die too before it hears it.
            if let Some(commands) = commands.upgrade() {
                let conditions = page.conditions();
                let bypass = page
                    .bypass_late
                    .then(|| request_rules::bypass(!lock(&page.rules).is_empty()));
                let network = (page.network_late || !conditions.is_online()).then(|| {
                    [
                        network_conditions::requests(conditions),
                        network_conditions::navigator(conditions),
                    ]
                });
                for (method, params) in bypass.into_iter().chain(network.into_iter().flatten()) {
                    commands.send_and_forget(Some(session), method, params);
                }
            }
            false
        }
        "Runtime.bindingCalled" if params["name"] == passwords::BINDING => {
            let report = params["payload"].as_str().unwrap_or_default();
            lock(&page.passwords).record(report);
            true
        }
        "Runtime.bindingCalled" if params["name"] == note_watch::BINDING => {
            page.notes.report();
            true
        }
        // Here, in the reader, so that a written item's script goes before
        // the page can ask for its next document.
        "Runtime.bindingCalled" if own && params["name"] == test_setup::BINDING => {
            let report = params["payload"].as_str().unwrap_or_default();
            let done = lock(&page.setup).hear(report);
            if let Some(commands) = commands.upgrade() {
                for script in done {
                    let script = json!({ "identifier": script });
                    commands.send_and_forget(Some(session), test_setup::REMOVE, script);
                }
            }
            true
        }
        "Network.loadingFinished" | "Network.loadingFailed" => {
            let request = params["requestId"].as_str().unwrap_or_default();
            if page.replaced.remove(request).is_some()
                && let Some(commands) = commands.upgrade()
            {
                let_go(page, &commands);
            }
            !own
        }
        // Nobody listens to a frame's own session.
        _ => !own,
    }
}

/// Has a service worker that a session just got attached to start, if it waits
/// for that, with the network that the pages leave it. `page` as in
/// [`ServiceWorkers::attached`].
fn start_service_worker(
    revisions: &Revisions,
    tracked: &HashMap<String, Tracked>,
    pending: &Pending,
    commands: &Arc<Commands>,
    params: &Value,
    page: Option<&str>,
) {
    let Some(session) = params["sessionId"].as_str() else {
        return;
    };
    let waits = params["waitingForDebugger"] == true;
    let target = &params["targetInfo"];
    let told = lock(&commands.service_workers).attached(session, target, page, waits);
    commands.send_all(told);
    commands.settle_service_workers(tracked);
    if page.is_some() {
        return;
    }
    let (sender, pages) = (Arc::downgrade(commands), Arc::downgrade(revisions));
    let (waiters, starts) = (pending.clone(), session.to_owned());
    let then = move || {
        if let (Some(commands), Some(revisions)) = (sender.upgrade(), pages.upgrade()) {
            connect_service_worker(&revisions, &waiters, &commands, &starts);
        }
    };
    // The worker itself answers this one, so it is connected then. Until it is,
    // Chromium drops what it is told.
    let (method, params) = request_rules::report();
    let then = Waiter::Answered(Box::new(then));
    send_from_reader(pending, commands, session, method, params, then);
}

/// Tells a service worker that takes it what the pages leave it, and has those
/// that left it attach again. No change of theirs comes between.
fn connect_service_worker(
    revisions: &Revisions,
    pending: &Pending,
    commands: &Arc<Commands>,
    session: &str,
) {
    let tracked = lock(revisions);
    let (told, left) = {
        let mut workers = lock(&commands.service_workers);
        (workers.connected(session), workers.left(session))
    };
    commands.send_all(told);
    commands.settle_service_workers(&tracked);
    for left in left {
        let owner = left.0.clone();
        let Some((method, params)) = tracked.get(&owner).map(Tracked::follow) else {
            continue;
        };
        let (sender, pages) = (Arc::downgrade(commands), Arc::downgrade(revisions));
        // Its answer comes after this worker, if the page uses it.
        let then = move || {
            if let (Some(commands), Some(revisions)) = (sender.upgrade(), pages.upgrade()) {
                let tracked = lock(&revisions);
                lock(&commands.service_workers).back(&left);
                commands.settle_service_workers(&tracked);
            }
        };
        let then = Waiter::Answered(Box::new(then));
        send_from_reader(pending, commands, &owner, method, params, then);
    }
}

/// Takes what the browser says about a service worker by a session attached to
/// it; whether that is one.
fn service_worker_event(
    revisions: &Revisions,
    pending: &Pending,
    commands: &Arc<Commands>,
    session: &str,
    method: &str,
) -> bool {
    {
        let mut workers = lock(&commands.service_workers);
        if !workers.has(session) {
            return false;
        }
        if method == "Inspector.targetCrashed" {
            workers.stopped(session);
        }
    }
    if method == "Inspector.targetReloadedAfterCrash" {
        connect_service_worker(revisions, pending, commands, session);
    }
    true
}

/// Browser gone: fail every in-flight call instead of hanging it.
fn fail_pending(pending: &Pending, why: &str) {
    let gone = lock(pending).take().unwrap_or_default();
    for (_, entry) in gone.waiting {
        if let Waiter::Caller(tx) = entry.waiter {
            let _ = tx.send(Err(CdpError::exited(why)));
        }
    }
}

/// The dialog a `Page.javascriptDialogOpening` event reports.
pub(crate) fn dialog_of(params: &Value) -> Option<Dialog> {
    let kind = match params.get("type").and_then(Value::as_str)? {
        "alert" => DialogKind::Alert,
        "confirm" => DialogKind::Confirm,
        "prompt" => DialogKind::Prompt,
        "beforeunload" => DialogKind::BeforeUnload,
        _ => return None,
    };
    let text = |key: &str| params.get(key).and_then(Value::as_str);
    Some(Dialog {
        kind,
        url: crate::evidence::bounded(text("url").unwrap_or_default()),
        message: crate::evidence::bounded(text("message").unwrap_or_default()),
        default_prompt: text("defaultPrompt")
            .filter(|p| !p.is_empty())
            .map(crate::evidence::bounded),
    })
}

/// The dialog a `Page.javascriptDialogOpening` event reports, numbered.
fn shown_of(id: u64, params: &Value) -> Option<Shown> {
    let default_answer = params
        .get("defaultPrompt")
        .and_then(Value::as_str)
        .filter(|p| !p.is_empty())
        .map(str::to_owned);
    Some(Shown {
        id,
        dialog: dialog_of(params)?,
        default_answer,
    })
}

/// Fails every call still waiting on `session`, which has detached: no
/// reply to it can come any more. A late handler is dropped with its call.
fn fail_session(pending: &Pending, session: &str) {
    if let Some(calls) = lock(pending).as_mut() {
        calls.crashed.remove(session);
        calls.stuck.remove(session);
        let error = CdpError {
            detached: true,
            ..CdpError::new("session detached before the reply")
        };
        calls.fail(&error, |e| e.session.as_deref() == Some(session));
    }
}

/// Fails every call on `session` that waits for its renderer, which died, and
/// those sent before a load starts another. A load goes on: it can have
/// started that one already.
fn fail_crashed(pending: &Pending, session: &str) {
    if let Some(calls) = lock(pending).as_mut() {
        calls.crashed.insert(session.to_owned());
        calls.stuck.remove(session);
        calls.fail(&CdpError::crashed(), |e| {
            (e.in_renderer || e.sizes) && e.session.as_deref() == Some(session)
        });
    }
}

/// A request the browser holds.
const PAUSED: &str = "Fetch.requestPaused";

/// Hands `params` to the route for (`session`, `method`), if one is live;
/// returns them when nobody routes them.
fn deliver_routed(routes: &Routes, session: &str, method: &str, params: Value) -> Option<Value> {
    match lock(routes).get(&(session.to_owned(), method.to_owned())) {
        Some(tx) => {
            let _ = tx.send(params);
            None
        }
        None => Some(params),
    }
}

fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use clast_browser_engine::NetworkState;
    use clast_browser_engine::request_rules::RuleChange;

    /// A `Cdp` with no browser behind it, and the event sender its reader
    /// would hold.
    pub(crate) fn detached_cdp(
        timeout: Duration,
    ) -> (
        Cdp,
        mpsc::UnboundedReceiver<Vec<u8>>,
        broadcast::Sender<Event>,
    ) {
        let (out, sent) = mpsc::unbounded_channel();
        let events = broadcast::channel(8).0;
        let cdp = Cdp {
            commands: Arc::new(Commands {
                next_id: AtomicU64::new(1),
                out,
                file_events: Mutex::new(Some(Vec::new())),
                held_pages: Mutex::default(),
                adopts: false,
                service_workers: Mutex::default(),
            }),
            launch_failure: Arc::default(),
            timeout,
            scale: 1.0,
            pending: Arc::new(Mutex::new(Some(Calls::default()))),
            events: events.downgrade(),
            routes: Arc::default(),
            revisions: Arc::default(),
        };
        (cdp, sent, events)
    }

    #[test]
    fn a_press_or_key_lets_a_page_open_one_tab() {
        let mouse = |kind: &str, button: &str, held: u8| {
            let params = json!({ "type": kind, "button": button, "modifiers": held });
            ("Input.dispatchMouseEvent", params)
        };
        let key = |kind: &str, held: u8| {
            let params = json!({ "type": kind, "modifiers": held });
            ("Input.dispatchKeyEvent", params)
        };
        let touch = |kind: &str, held: u8| {
            let at = (kind != "touchEnd").then_some([1., 1.]);
            (crate::touch::METHOD, crate::touch::event(kind, at, held))
        };
        let platform = if cfg!(target_os = "macos") {
            META
        } else {
            CONTROL
        };
        for (press, release, behind) in [
            (
                mouse("mousePressed", "left", 0),
                mouse("mouseReleased", "left", 0),
                false,
            ),
            // The keys at the release are the click's.
            (
                mouse("mousePressed", "left", 0),
                mouse("mouseReleased", "left", platform),
                true,
            ),
            (
                mouse("mousePressed", "middle", 0),
                mouse("mouseReleased", "middle", 0),
                true,
            ),
            (
                mouse("mousePressed", "middle", SHIFT),
                mouse("mouseReleased", "middle", SHIFT),
                false,
            ),
            (key("rawKeyDown", platform), key("char", platform), true),
        ] {
            let mut gesture = Gesture::default();
            gesture.sent(release.0, &release.1);
            assert_eq!(gesture.take(true), None, "a release alone is none");
            gesture.sent(press.0, &press.1);
            gesture.sent(release.0, &release.1);
            assert_eq!(gesture.take(true), Some(behind), "{press:?}");
            assert_eq!(gesture.take(true), None, "one tab");
            // The press opened one already.
            gesture.sent(press.0, &press.1);
            assert!(gesture.take(false).is_some());
            gesture.sent(release.0, &release.1);
            assert_eq!(gesture.take(true), None, "{release:?}");
        }
        let pressed = |at| Gesture {
            last: Pressed::Fresh(at, false),
            ..Gesture::default()
        };
        // Of a finger's touches only a tap is one, once it is over.
        for (kinds, opens) in [
            (&["touchStart", "touchEnd"][..], Some(true)),
            (&["touchStart"], None),
            (&["touchStart", "touchCancel"], None),
            (&["touchStart", "touchMove", "touchEnd"], None),
        ] {
            let mut gesture = pressed(Instant::now());
            for kind in kinds {
                let (method, params) = touch(kind, platform);
                gesture.sent(method, &params);
            }
            assert_eq!(gesture.take(true), opens, "{kinds:?}");
        }
        // A key beside the finger is a press by itself: it neither ends the
        // tap nor makes one of a finger that moved, before the key or after.
        let down = touch("touchStart", 0);
        let (moves, letter) = (touch("touchMove", 0), key("rawKeyDown", 0));
        let long_ago = Instant::now() - GESTURE_LASTS;
        for (beside, opens) in [
            (&[&letter][..], Some(true)),
            (&[&letter, &moves], None),
            (&[&moves, &letter], None),
        ] {
            let mut gesture = Gesture::default();
            for (method, params) in [&[&down], beside].concat() {
                gesture.sent(method, params);
            }
            assert!(matches!(gesture.last, Pressed::Fresh(..)), "the key's own");
            gesture.last = Pressed::Fresh(long_ago, false);
            let (method, params) = touch("touchEnd", platform);
            gesture.sent(method, &params);
            assert_eq!(gesture.take(true), opens, "{beside:?}");
        }
        let mut old = pressed(Instant::now() - GESTURE_LASTS);
        old.sent("Input.dispatchMouseEvent", &json!({ "type": "mouseMoved" }));
        assert_eq!(old.take(true), None);

        // The held key comes up, and another goes down, before the link asks.
        let click = mouse("mousePressed", "left", platform);
        let held = |kind: &str, name: &str| {
            let params = json!({ "type": kind, "key": name, "modifiers": 0 });
            ("Input.dispatchKeyEvent", params)
        };
        let mut gesture = Gesture::default();
        for (method, params) in [
            click,
            held("keyUp", "Control"),
            held("keyUp", "Meta"),
            held("rawKeyDown", "Shift"),
        ] {
            gesture.sent(method, &params);
        }
        assert_eq!(gesture.take(true), Some(true));
        assert!(gesture.is_linked());
        gesture.sent("Input.insertText", &json!({ "text": "a" }));
        assert!(!gesture.is_linked(), "typing allows a popup of its own");
    }

    /// #617: whatever becomes of its tab or its answer, a request the
    /// browser holds is let go.
    #[test]
    fn every_held_request_is_answered() {
        let (cdp, mut sent, events) = detached_cdp(Duration::from_secs(1));
        let tab = cdp.track_revision("S1", "F1", 1, Arc::default());
        let rule = json!({ "url": "http://a/x", "action": { "mock": { "status": 200 } } });
        let rule = RuleChange::Add(serde_json::from_value(rule).unwrap());
        tab.rules().change(rule).unwrap();
        let mut read = |message: Value| {
            let mut bytes = serde_json::to_vec(&message).unwrap();
            bytes.push(0);
            read_loop(
                BufReader::new(&bytes[..]),
                cdp.pending.clone(),
                events.clone(),
                cdp.routes.clone(),
                cdp.revisions.clone(),
                Arc::downgrade(&cdp.commands),
            );
            let sent = sent.try_recv().ok()?;
            let sent: Value = serde_json::from_slice(&sent[..sent.len() - 1]).unwrap();
            Some((sent["method"].as_str()?.to_owned(), sent))
        };
        let paused = |session: &str, url: &str| {
            let request = json!({ "url": url, "method": "GET", "headers": {} });
            let params = json!({ "requestId": "R1", "request": request });
            json!({ "method": "Fetch.requestPaused", "sessionId": session, "params": params })
        };
        let mut taken = cdp.take_requests("own");
        assert!(read(paused("own", "http://a/x")).is_none(), "let go");
        assert_eq!(taken.try_recv().unwrap()["requestId"], "R1");
        drop(taken);
        assert!(read(paused("own", "http://a/x")).is_none(), "let go");
        let gone = json!({ "sessionId": "own" });
        read(json!({ "method": "Target.detachedFromTarget", "params": gone }));
        assert!(lock(&cdp.routes).is_empty());
        for other in [paused("S1", "http://a/y"), paused("gone", "http://a/x")] {
            assert_eq!(read(other).unwrap().0, "Fetch.continueRequest");
        }
        // `read_loop` ends by dropping what waits; keep it for the reply.
        *lock(&cdp.pending) = Some(Calls::default());
        let message = paused("S1", "http://a/x");
        let (sender, commands) = (cdp.pending.clone(), Arc::downgrade(&cdp.commands));
        answer_paused(&cdp.revisions, &sender, &commands, "S1", &message["params"]);
        let answer: Value = {
            let sent = sent.try_recv().unwrap();
            serde_json::from_slice(&sent[..sent.len() - 1]).unwrap()
        };
        assert_eq!(answer["method"], "Fetch.fulfillRequest");
        let refused = CdpError::new("Invalid header");
        deliver(&cdp.pending, answer["id"].as_u64().unwrap(), Err(refused));
        let failed: Value = {
            let sent = sent.try_recv().unwrap();
            serde_json::from_slice(&sent[..sent.len() - 1]).unwrap()
        };
        assert_eq!(failed["method"], "Fetch.failRequest");
        assert_eq!(failed["params"]["requestId"], "R1");
    }

    /// #617: a frame that goes while the first rule is on its way does not
    /// end the hold that rule needs.
    #[test]
    fn the_hold_outlasts_a_first_rule_on_its_way() {
        let (cdp, mut sent, _events) = detached_cdp(Duration::from_secs(1));
        let tab = cdp.track_revision("S1", "F1", 1, Arc::default());
        let commands = Arc::downgrade(&cdp.commands);
        let gone = json!({ "sessionId": "S2" });
        let frame_goes = || {
            frame_event(
                &cdp.revisions,
                &cdp.pending,
                &commands,
                "S1",
                "Target.detachedFromTarget",
                &gone,
            );
        };
        tab.start_hold();
        frame_goes();
        assert!(sent.try_recv().is_err(), "still held");
        let rule = json!({ "url": "*", "action": "block" });
        let rule = RuleChange::Add(serde_json::from_value(rule).unwrap());
        tab.rules().change(rule).unwrap();
        cdp.settle_hold("S1");
        frame_goes();
        assert!(sent.try_recv().is_err(), "held for the rule");
        tab.rules().change(RuleChange::Remove(None)).unwrap();
        cdp.settle_hold("S1");
        let first = String::from_utf8(sent.try_recv().unwrap()).unwrap();
        assert!(first.contains("Fetch.disable"), "{first}");
    }

    /// #623: the page and all its parts are told at once, so nothing that
    /// happens before an answer, such as a dialog, leaves half a change. The
    /// end of the last rule leaves the domain on that the conditions need.
    #[test]
    fn a_change_of_network_is_sent_whole_and_outlasts_the_rules() {
        let (cdp, mut sent, _events) = detached_cdp(Duration::from_secs(1));
        let tab = cdp.track_revision("S1", "F1", 1, Arc::default());
        let commands = Arc::downgrade(&cdp.commands);
        let attach = |session: &str, kind: &str| {
            let info = json!({ "targetId": format!("T-{session}"), "type": kind });
            let attached = json!({ "sessionId": session, "targetInfo": info });
            let method = "Target.attachedToTarget";
            let (revisions, pending) = (&cdp.revisions, &cdp.pending);
            assert!(frame_event(
                revisions, pending, &commands, "S1", method, &attached
            ));
        };
        // The sessions that got `method` since the last look, with its params.
        let mut look = || {
            let mut got: Vec<(String, String, Value)> = Vec::new();
            while let Ok(bytes) = sent.try_recv() {
                let command: Value = serde_json::from_slice(&bytes[..bytes.len() - 1]).unwrap();
                let text = |key: &str| command[key].as_str().unwrap_or_default().to_owned();
                got.push((text("sessionId"), text("method"), command["params"].clone()));
            }
            move |method: &str| -> Vec<(String, Value)> {
                let of = got.iter().filter(|(_, m, _)| m == method);
                let mut of: Vec<_> = of.map(|(s, _, p)| (s.clone(), p.clone())).collect();
                of.sort_by(|a, b| a.0.cmp(&b.0));
                of
            }
        };
        let names = |got: Vec<(String, Value)>| got.into_iter().map(|(s, _)| s).collect::<Vec<_>>();
        let (requests, navigator) = (
            "Network.emulateNetworkConditionsByRule",
            "Network.overrideNetworkState",
        );
        let on = |state| NetworkConditions {
            state,
            ..Default::default()
        };
        attach("S2", "iframe");
        attach("S3", "worker");
        drop(look());

        drop(cdp.change_network("S1", on(NetworkState::Offline)).unwrap());
        let got = look();
        assert_eq!(names(got(requests)), ["S1", "S2", "S3"]);
        assert!(
            got(requests)
                .iter()
                .all(|(_, p)| { p["matchedNetworkConditions"][0]["offline"] == true })
        );
        // The page only once its workers have been told.
        assert!(got(navigator).is_empty());
        assert_eq!(names(got("Network.enable")), ["S2", "S3"]);
        // One that comes later is told before it runs.
        for (session, kind) in [("S5", "iframe"), ("S6", "worker")] {
            attach(session, kind);
            let got = look();
            assert_eq!(names(got(requests)), [session]);
            assert_eq!(names(got("Runtime.runIfWaitingForDebugger")), [session]);
        }

        tab.start_hold();
        cdp.settle_hold("S1");
        let got = look();
        assert_eq!(names(got("Fetch.disable")), ["S1", "S2", "S5"]);
        assert!(got("Network.disable").is_empty());
        let follows = got("Target.setAutoAttach");
        assert!(
            follows
                .iter()
                .all(|(_, p)| p["waitForDebuggerOnStart"] == true)
        );

        drop(cdp.change_network("S1", on(NetworkState::Online)).unwrap());
        let got = look();
        assert_eq!(names(got(requests)), ["S1", "S2", "S3", "S5", "S6"]);
        assert!(
            got(requests)
                .iter()
                .all(|(_, p)| p["matchedNetworkConditions"] == json!([]))
        );
        assert_eq!(names(got("Network.disable")), ["S2", "S5"]);
        let follows = got("Target.setAutoAttach");
        assert!(
            follows
                .iter()
                .all(|(_, p)| p["waitForDebuggerOnStart"] == false)
        );
    }

    /// #1146: also a worker that no session of the page is attached to yet, and
    /// only for as long as the page is there.
    #[test]
    fn an_offline_page_takes_the_workers_of_the_site_it_is_on_its_way_to() {
        let (cdp, mut sent, _events) = detached_cdp(Duration::from_secs(1));
        let tab = cdp.track_revision("S1", "F1", 1, Arc::default());
        tab.in_context("C1");
        // The sessions told of conditions since the last look, and whether they
        // were any, and whether the browser's own session was to follow workers.
        let mut look = || {
            let (mut told, mut follows) = (Vec::new(), None);
            while let Ok(bytes) = sent.try_recv() {
                let command: Value = serde_json::from_slice(&bytes[..bytes.len() - 1]).unwrap();
                let (session, params) = (command["sessionId"].as_str(), &command["params"]);
                match command["method"].as_str().unwrap() {
                    network_conditions::REQUESTS => {
                        let any = params["matchedNetworkConditions"] != json!([]);
                        told.push((session.unwrap().to_owned(), any));
                    }
                    "Target.setAutoAttach" if session.is_none() => {
                        let filter = params["filter"].as_array().unwrap();
                        follows = Some(filter.iter().any(|of| of["type"] == "service_worker"));
                    }
                    _ => {}
                }
            }
            told.sort();
            (told, follows)
        };
        let to = |session: &str, any: bool| (session.to_owned(), any);
        let start = |session: &str, context: &str, site: &str| {
            let target = json!({
                "targetId": session, "browserContextId": context,
                "type": "service_worker", "url": format!("{site}/worker.js"),
            });
            let params = json!({ "sessionId": session, "targetInfo": target });
            start_service_worker(
                &cdp.revisions,
                &lock(&cdp.revisions),
                &cdp.pending,
                &cdp.commands,
                &params,
                None,
            );
        };
        let offline = NetworkConditions {
            state: NetworkState::Offline,
            ..Default::default()
        };
        drop(cdp.change_network("S1", offline).unwrap());
        assert_eq!(look(), (vec![to("S1", true)], Some(true)));
        start("W1", "C1", "http://a.test");
        start("W2", "C2", "http://a.test");
        start("W3", "C1", "http://b.test");
        assert_eq!(look(), (vec![], None));

        let commands = Arc::downgrade(&cdp.commands);
        let event = |method: &str, params: Value| {
            let (revisions, pending) = (&cdp.revisions, &cdp.pending);
            frame_event(revisions, pending, &commands, "S1", method, &params);
        };
        let go = |site: &str| {
            let params = json!({
                "frameId": "F1", "loaderId": "L1", "url": format!("{site}/"),
                "navigationType": "differentDocument",
            });
            event("Page.frameStartedNavigating", params);
        };
        go("http://a.test");
        assert_eq!(look(), (vec![to("W1", true)], None));
        // Once it shows the site, by a session of its own that is told nothing.
        let target = json!({ "targetId": "W1", "browserContextId": "C1",
            "type": "service_worker", "url": "http://a.test/worker.js" });
        let params = json!({ "sessionId": "P1", "targetInfo": target });
        event("Target.attachedToTarget", params);
        event("Page.frameStoppedLoading", json!({ "frameId": "F1" }));
        assert_eq!(look(), (vec![], None));
        event("Target.detachedFromTarget", json!({ "sessionId": "P1" }));
        assert_eq!(look(), (vec![to("W1", false)], None));
        go("http://a.test");
        assert_eq!(look(), (vec![to("W1", true)], None));
        go("http://b.test");
        assert_eq!(look(), (vec![to("W1", false), to("W3", true)], None));
        event("Network.loadingFailed", json!({ "requestId": "L1" }));
        assert_eq!(look(), (vec![to("W3", false)], None));

        // A crash takes its frames, and it may still get there itself.
        go("http://a.test");
        let frame = json!({ "frameId": "F2", "loaderId": "L2", "url": "http://b.test/" });
        event("Page.frameStartedNavigating", frame);
        assert_eq!(look(), (vec![to("W1", true), to("W3", true)], None));
        event("Inspector.targetCrashed", json!({}));
        assert_eq!(look(), (vec![to("W3", false)], None));

        let ended = |is: bool| {
            let mut tracked = lock(&cdp.revisions);
            tracked.get_mut("S1").unwrap().detached = is;
            cdp.commands.settle_service_workers(&tracked);
        };
        ended(true);
        assert_eq!(look(), (vec![to("W1", false)], Some(false)));
        ended(false);
        start("W4", "C1", "http://a.test");
        assert_eq!(look(), (vec![to("W4", true)], Some(true)));
        // Before the browser says that it is gone.
        cdp.page_closes("F1");
        assert_eq!(look(), (vec![to("W4", false)], Some(false)));
    }

    /// #623: a page that crashes or gets stuck right before a change, or
    /// crashes in it, stays on what it was on, also if it is back at once.
    #[test]
    fn a_page_that_cannot_take_a_change_of_network_stays_as_it_was() {
        let (cdp, mut sent, _events) = detached_cdp(Duration::from_secs(1));
        let tab = cdp.track_revision("S1", "F1", 1, Arc::default());
        let commands = Arc::downgrade(&cdp.commands);
        let offline = NetworkConditions {
            state: NetworkState::Offline,
            ..Default::default()
        };
        // Whether the page that is back hears that it is online.
        let mut comes_back_online = || {
            while sent.try_recv().is_ok() {}
            let method = "Inspector.targetReloadedAfterCrash";
            let (revisions, pending) = (&cdp.revisions, &cdp.pending);
            frame_event(revisions, pending, &commands, "S1", method, &json!({}));
            let told = std::iter::from_fn(|| sent.try_recv().ok());
            let told: Vec<_> = told.map(|m| String::from_utf8(m).unwrap()).collect();
            told.len() == 2
                && told[0].contains(r#""matchedNetworkConditions":[]"#)
                && told[1].contains(r#""offline":false"#)
        };
        let gone = |stuck: bool, is: bool| {
            let mut pending = lock(&cdp.pending);
            let calls = pending.as_mut().unwrap();
            let sessions = match stuck {
                true => &mut calls.stuck,
                false => &mut calls.crashed,
            };
            match is {
                true => sessions.insert("S1".to_owned()),
                false => sessions.remove("S1"),
            };
        };
        for stuck in [true, false] {
            gone(stuck, true);
            assert!(cdp.change_network("S1", offline).is_err());
            assert!(tab.network().is_online(), "stuck: {stuck}");
            gone(stuck, false);
        }
        assert!(comes_back_online());

        lock(&cdp.revisions).get_mut("S1").unwrap().network_late = false;
        drop(cdp.change_network("S1", offline).unwrap());
        cdp.take_back_network("S1", NetworkConditions::default());
        assert!(tab.network().is_online());
        assert!(comes_back_online());
    }

    /// #617: a document gets its way to the network before it shows. The first
    /// rule waits for those that may have theirs, wherever they come to show.
    #[tokio::test]
    async fn a_first_rule_waits_for_documents_about_to_show() {
        let (cdp, mut sent, _events) = detached_cdp(Duration::from_secs(1));
        let tab = cdp.track_revision("S1", "F1", 1, Arc::default());
        let commands = Arc::downgrade(&cdp.commands);
        let event = |session: &str, method: &str, params: Value| {
            frame_event(
                &cdp.revisions,
                &cdp.pending,
                &commands,
                session,
                method,
                &params,
            );
        };
        let starts = |session: &str, frame: &str, loader: &str| {
            let params = json!({
                "frameId": frame, "loaderId": loader,
                "navigationType": "differentDocument", "url": "https://a.test/",
            });
            event(session, "Page.frameStartedNavigating", params);
        };
        let answered = |loader: &str| {
            event(
                "S1",
                "Network.responseReceived",
                json!({ "requestId": loader }),
            );
        };
        let shows = |session: &str, frame: &str, loader: &str| {
            let frame = json!({ "frame": { "id": frame, "loaderId": loader } });
            event(session, "Page.frameNavigated", frame);
        };
        // Whether a first rule waits for one that does not show.
        let waits = || {
            let coming = tab.coming();
            futures_poll(&mut Box::pin(tab.shown(&coming))).is_none()
        };
        assert!(!waits(), "nothing comes");
        // One without its answer yet gets its way with the hold in place.
        starts("S1", "F1", "L1");
        assert!(!waits());
        answered("L1");
        assert!(waits());
        // Overtaken, and then the next one shows.
        starts("S1", "F1", "L2");
        starts("S1", "F1", "L3");
        shows("S1", "F1", "L2");
        answered("L3");
        assert!(waits());
        event("S1", "Network.loadingFailed", json!({ "requestId": "L3" }));
        assert!(!waits(), "no document came");
        // The browser may know L2 only after the renderer.
        let coming = tab.coming();
        let shown = futures_poll(&mut Box::pin(tab.shown(&coming))).unwrap();
        assert_eq!(shown, [("L2".to_owned(), "S1".to_owned())]);
        assert!(futures_poll(&mut Box::pin(tab.is_known("L2"))).is_none());
        event("S1", "Page.frameStoppedLoading", json!({ "frameId": "F1" }));
        assert!(futures_poll(&mut Box::pin(tab.is_known("L2"))).is_some());
        assert!(tab.coming().is_empty());

        // The page's session starts it, that of the frame's renderer shows it.
        starts("S1", "F2", "L4");
        answered("L4");
        let frame = json!({
            "sessionId": "S2",
            "targetInfo": { "targetId": "F2", "type": "iframe" },
        });
        event("S1", "Target.attachedToTarget", frame.clone());
        event(
            "S1",
            "Page.frameDetached",
            json!({ "frameId": "F2", "reason": "swap" }),
        );
        assert!(waits());
        shows("S2", "F2", "L4");
        assert!(!waits());
        // That session tells of no answers.
        starts("S2", "F2", "L5");
        assert!(waits());
        event("S2", "Page.frameStoppedLoading", json!({ "frameId": "F2" }));
        assert!(!waits());
        starts("S2", "F2", "L6");
        event(
            "S1",
            "Page.frameDetached",
            json!({ "frameId": "F2", "reason": "remove" }),
        );
        assert!(!waits());

        // A page takes its frames along.
        starts("S2", "F2", "L7");
        starts("S1", "F1", "L8");
        shows("S1", "F1", "L8");
        assert!(!waits());

        // A frame's document that comes to the page's renderer is held once the
        // browser has shown it, unless the hold ended meanwhile.
        while sent.try_recv().is_ok() {}
        let mut returns = |loader: &str, held: bool| {
            tab.start_hold();
            event("S1", "Target.attachedToTarget", frame.clone());
            starts("S2", "F2", loader);
            event(
                "S1",
                "Target.detachedFromTarget",
                json!({ "sessionId": "S2" }),
            );
            while sent.try_recv().is_ok() {}
            shows("S1", "F2", loader);
            let mut next = || {
                let sent = sent.try_recv().ok()?;
                serde_json::from_slice::<Value>(&sent[..sent.len() - 1]).ok()
            };
            let asked = next().unwrap();
            assert_eq!(asked["method"], "Page.getFrameTree");
            assert!(next().is_none(), "too early");
            if !held {
                cdp.settle_hold("S1");
                while next().is_some() {}
            }
            deliver(&cdp.pending, asked["id"].as_u64().unwrap(), Ok(json!({})));
            assert_eq!(next().is_some_and(|c| c["method"] == "Fetch.enable"), held);
        };
        returns("L10", true);
        returns("L11", false);

        // A frame that hangs at once says nothing itself.
        let info = |url: &str| {
            json!({
                "sessionId": "S3",
                "targetInfo": { "targetId": "F3", "type": "iframe", "url": url },
            })
        };
        starts("S1", "F3", "L12");
        answered("L12");
        event("S1", "Target.attachedToTarget", info(""));
        event("S1", "Target.targetInfoChanged", info(""));
        assert!(waits());
        event("S1", "Target.targetInfoChanged", info("https://b.test/"));
        assert!(!waits());

        starts("S1", "F3", "L13");
        answered("L13");
        event("S1", "Target.attachedToTarget", info(""));
        event(
            "S1",
            "Target.detachedFromTarget",
            json!({ "sessionId": "S3" }),
        );
        assert!(waits());
        event("S1", "Target.attachedToTarget", info("https://b.test/"));
        assert!(!waits());

        // The page keeps its place: no request, no failure, only the stop.
        let blank = json!({
            "frameId": "F1", "loaderId": "L9",
            "navigationType": "differentDocument", "url": "about:blank",
        });
        event("S1", "Page.frameStartedNavigating", blank);
        let waited = tab.coming();
        let mut arrived = Box::pin(tab.shown(&waited));
        assert!(futures_poll(&mut arrived).is_none());
        event("S1", "Page.frameStoppedLoading", json!({ "frameId": "F1" }));
        assert!(futures_poll(&mut arrived).is_some());
    }

    /// #617: the probe reaches no server and shows nowhere.
    #[tokio::test]
    async fn a_probe_is_stopped_and_not_recorded() {
        for stopped in [false, true] {
            let (cdp, mut sent, events) = detached_cdp(Duration::from_secs(1));
            let log = Arc::<Mutex<Log>>::default();
            let tab = cdp.track_revision("S1", "F1", 1, log.clone());
            let ask = request_rules::probe().1["expression"].to_string();
            let url = ask.split("\\\"").nth(1).unwrap().to_owned();
            let request = json!({ "url": url, "method": "GET", "headers": {} });
            let made = json!({ "requestId": "N1", "type": "Fetch", "timestamp": 1.0,
                "wallTime": 1.0, "request": request });
            let held = json!({ "requestId": "R1", "networkId": "N1", "request": request });
            let event = |method: &str, params: Value| json!({ "sessionId": "S1", "method": method, "params": params });
            let mut wire = vec![
                event("Network.requestWillBeSent", made),
                event("Fetch.requestPaused", held),
            ];
            let id = cdp.commands.next_id.load(Ordering::Relaxed);
            if stopped {
                wire.push(json!({ "id": id, "result": {} }));
            }
            let wire: String = wire.iter().map(|message| format!("{message}\0")).collect();
            read_loop(
                std::io::Cursor::new(wire.into_bytes()),
                cdp.pending.clone(),
                events,
                cdp.routes.clone(),
                cdp.revisions.clone(),
                Arc::downgrade(&cdp.commands),
            );
            let answer = String::from_utf8(sent.try_recv().unwrap()).unwrap();
            assert!(answer.contains("Fetch.failRequest"), "{answer}");
            let probed = futures_poll(&mut Box::pin(tab.probed())).is_some();
            assert_eq!(probed, stopped, "only once the browser has stopped it");
            let traffic = lock(&log).traffic(None);
            assert!(!format!("{traffic:?}").contains(".invalid"), "{traffic:?}");
        }
    }

    /// #838: Chromium may never attach to a worker whose script fails in the
    /// cache. Only the browser then tells of its end, and nobody else is told.
    #[test]
    fn a_worker_that_was_never_attached_ends_its_scripts_request() {
        let (cdp, _sent, events) = detached_cdp(Duration::from_secs(1));
        let mut heard = events.subscribe();
        let log = Arc::new(Mutex::new(Log::default()));
        let _tab = cdp.track_revision("S1", "F1", 1, log.clone());
        let made = json!({ "requestId": "W1", "type": "Script", "loaderId": "",
            "request": { "url": "http://a/lost.js", "headers": {} } });
        let target = |of: &str, id: &str| json!({ "targetInfo": { "type": of, "targetId": id } });
        let wire = [
            json!({ "method": "Target.targetCreated", "params": target("worker", "W1") }),
            json!({ "method": "Network.requestWillBeSent", "sessionId": "S1", "params": made }),
            json!({ "method": "Target.targetDestroyed", "params": { "targetId": "W1" } }),
            json!({ "method": "Target.targetCreated", "params": target("page", "P1") }),
            json!({ "method": "Target.targetDestroyed", "params": { "targetId": "P1" } }),
        ];
        let wire: String = wire.iter().map(|message| format!("{message}\0")).collect();
        read_loop(
            std::io::Cursor::new(wire.into_bytes()),
            cdp.pending.clone(),
            events,
            cdp.routes.clone(),
            cdp.revisions.clone(),
            Arc::downgrade(&cdp.commands),
        );
        let entries = lock(&log).traffic(None).recorded.entries;
        assert!(entries[0].failure.is_some(), "{entries:?}");
        let heard: Vec<_> = std::iter::from_fn(|| heard.try_recv().ok()).collect();
        let targets = heard.iter().filter(|e| e.session.is_none());
        let targets: Vec<_> = targets.map(|e| e.method.as_str()).collect();
        assert_eq!(targets, ["Target.targetCreated", "Target.targetDestroyed"]);
    }

    #[test]
    fn a_failed_launch_names_what_chromium_needs() {
        let library = launch_failure(
            "/c/chrome-headless-shell: error while loading shared libraries: \
             libatk-1.0.so.0: cannot open shared object file: No such file or directory\n",
        );
        assert!(library.contains("library libatk-1.0.so.0."), "{library}");
        let sandbox = launch_failure(
            "[1:FATAL:zygote_host_impl_linux.cc:144] No usable sandbox! If you are running on\n",
        );
        assert!(sandbox.contains("blocks its sandbox"), "{sandbox}");
        let other = launch_failure("noise\n[1:FATAL:main.cc:1] Check failed\n#0 0x55\n\n");
        assert!(
            other.ends_with("[1:FATAL:main.cc:1] Check failed"),
            "{other}"
        );
        assert_eq!(launch_failure(""), "browser exited while starting");
    }

    /// `sh`, and on Windows this test program, rejects Chromium's arguments
    /// on stderr and exits.
    #[tokio::test]
    async fn a_browser_that_exits_while_starting_says_why() {
        let opts = crate::LaunchOptions::default();
        let program = if cfg!(windows) {
            std::env::current_exe().unwrap()
        } else {
            "/bin/sh".into()
        };
        let launched = crate::Chromium::launch(&program, &opts).await;
        let Err(clast_browser_engine::EngineError::Crashed(why)) = launched else {
            panic!("{} is no browser", program.display());
        };
        assert!(why.contains("option"), "{why}");
    }

    /// An event waiter learns of a closed pipe at once, not at its own
    /// deadline (Codex finding on #637).
    #[tokio::test]
    async fn a_closed_pipe_ends_every_event_wait() {
        let (cdp, _sent, events) = detached_cdp(Duration::from_secs(30));
        let mut waiting = cdp.subscribe();
        read_loop(
            std::io::Cursor::new(Vec::new()),
            cdp.pending.clone(),
            events,
            cdp.routes.clone(),
            cdp.revisions.clone(),
            Weak::new(),
        );
        assert!(matches!(
            waiting.recv().await,
            Err(broadcast::error::RecvError::Closed)
        ));
        assert!(matches!(
            cdp.subscribe().recv().await,
            Err(broadcast::error::RecvError::Closed)
        ));
        assert!(cdp.exited());
    }

    #[tokio::test]
    async fn a_reply_after_the_deadline_reaches_the_late_handler() {
        let (cdp, _sent, events) = detached_cdp(Duration::from_millis(20));
        let (got_tx, got_rx) = std::sync::mpsc::channel();
        let err = cdp
            .call_creating(
                None,
                "Target.createTarget",
                json!({}),
                Box::new(move |v| got_tx.send(v).unwrap()),
            )
            .await
            .unwrap_err();
        assert!(err.timed_out);

        // The browser answers late: id 1 with a target id.
        let late = b"{\"id\":1,\"result\":{\"targetId\":\"T1\"}}\0".to_vec();
        read_loop(
            std::io::Cursor::new(late),
            cdp.pending.clone(),
            events.clone(),
            cdp.routes.clone(),
            cdp.revisions.clone(),
            Weak::new(),
        );
        assert_eq!(got_rx.try_recv().unwrap()["targetId"], "T1");
    }

    /// A dropped call (its client disconnected) still hands a reply to the
    /// late handler, whether the reply comes after the drop or came just
    /// before it unread (Codex finding on #639).
    #[tokio::test]
    async fn a_dropped_call_hands_its_reply_to_the_late_handler() {
        for reply_first in [false, true] {
            let (cdp, _sent, events) = detached_cdp(Duration::from_secs(30));
            let (got_tx, got_rx) = std::sync::mpsc::channel();
            let call = cdp.call_creating(
                None,
                "Target.createTarget",
                json!({}),
                Box::new(move |v| got_tx.send(v).unwrap()),
            );
            let mut call = Box::pin(call);
            // Sent, then dropped while waiting.
            assert!(futures_poll(&mut call).is_none());
            let reply = || {
                read_loop(
                    std::io::Cursor::new(b"{\"id\":1,\"result\":{\"targetId\":\"T1\"}}\0".to_vec()),
                    cdp.pending.clone(),
                    events.clone(),
                    cdp.routes.clone(),
                    cdp.revisions.clone(),
                    Weak::new(),
                );
            };
            if reply_first {
                reply();
                drop(call);
            } else {
                drop(call);
                reply();
            }
            assert_eq!(
                got_rx.try_recv().unwrap()["targetId"],
                "T1",
                "{reply_first}"
            );
        }
    }

    /// A reply that does not parse, here nested past `serde_json`'s depth
    /// limit, fails its call at once instead of at the deadline.
    #[tokio::test]
    async fn an_unreadable_reply_fails_its_call_at_once() {
        let (cdp, _sent, events) = detached_cdp(Duration::from_secs(30));
        let mut call = Box::pin(cdp.call(None, "Page.getFrameTree", json!({})));
        assert!(futures_poll(&mut call).is_none());
        let deep = format!(
            "{{\"id\":1,\"result\":{}{}}}\0",
            "[".repeat(200),
            "]".repeat(200)
        );
        read_loop(
            std::io::Cursor::new(deep.into_bytes()),
            cdp.pending.clone(),
            events,
            cdp.routes.clone(),
            cdp.revisions.clone(),
            Weak::new(),
        );
        let err = futures_poll(&mut call).unwrap().unwrap_err();
        assert!(
            err.message.starts_with("unreadable browser reply"),
            "{err:?}"
        );
        assert!(!err.timed_out);
        assert_eq!(reply_id(b"{\"method\":\"Page.loadEventFired\"}"), None);
    }

    /// Polls once with a no-op waker.
    fn futures_poll<F: std::future::Future + Unpin>(f: &mut F) -> Option<F::Output> {
        let mut cx = std::task::Context::from_waker(std::task::Waker::noop());
        match std::pin::Pin::new(f).poll(&mut cx) {
            std::task::Poll::Ready(v) => Some(v),
            std::task::Poll::Pending => None,
        }
    }

    /// #705: a page that closes itself can take its reply with it; its
    /// calls fail when its session detaches, other sessions' calls wait on.
    /// A call that this wakes finds the session marked as ended.
    #[tokio::test]
    async fn a_detached_session_fails_its_calls_at_once() {
        struct Asks(Revision, AtomicBool);
        impl std::task::Wake for Asks {
            fn wake(self: Arc<Self>) {
                self.1.store(self.0.detached(), Ordering::Relaxed);
            }
        }
        let (cdp, _sent, events) = detached_cdp(Duration::from_secs(30));
        let tab = cdp.track_revision("S1", "T1", 1, Arc::default());
        assert!(!tab.detached());
        let asks = Arc::new(Asks(tab, AtomicBool::default()));
        let mut closing = Box::pin(cdp.call(Some("S1"), "Input.dispatchMouseEvent", json!({})));
        let mut other = Box::pin(cdp.call(Some("S2"), "Runtime.evaluate", json!({})));
        let waker = std::task::Waker::from(asks.clone());
        let mut woken = std::task::Context::from_waker(&waker);
        assert!(closing.as_mut().poll(&mut woken).is_pending());
        assert!(futures_poll(&mut other).is_none());
        let detach = json!({
            "method": "Target.detachedFromTarget",
            "params": { "sessionId": "S1", "targetId": "T1" },
        });
        let mut wire = detach.to_string().into_bytes();
        wire.push(0);
        read_loop(
            std::io::Cursor::new(wire),
            cdp.pending.clone(),
            events,
            cdp.routes.clone(),
            cdp.revisions.clone(),
            Weak::new(),
        );
        assert!(asks.1.load(Ordering::Relaxed), "woken before the mark");
        let err = closing.await.unwrap_err();
        assert!(err.detached && !err.timed_out && !err.exited, "{err:?}");
        assert!(err.message.starts_with("Input.dispatchMouseEvent: "));
        // S2 waited past the detach: only the reader's end failed it.
        let err = other.await.unwrap_err();
        assert!(err.exited && !err.detached, "{err:?}");
    }

    /// #660: a call that waits for the page's renderer fails when that dies,
    /// and so does the next one, unsent. A load goes on, and other sessions'
    /// calls wait on.
    #[tokio::test]
    async fn a_crash_fails_the_calls_only_the_page_can_answer() {
        let (cdp, mut sent, _events) = detached_cdp(Duration::from_secs(30));
        let mut click = Box::pin(cdp.call(Some("S1"), "Input.dispatchMouseEvent", json!({})));
        let mut load = Box::pin(cdp.call(Some("S1"), "Page.navigate", json!({})));
        let mut other = Box::pin(cdp.call(Some("S2"), "Runtime.evaluate", json!({})));
        assert!(futures_poll(&mut click).is_none());
        assert!(futures_poll(&mut load).is_none());
        assert!(futures_poll(&mut other).is_none());
        fail_crashed(&cdp.pending, "S1");
        assert!(cdp.crashed("S1") && !cdp.crashed("S2"));
        assert!(click.await.unwrap_err().crashed);
        assert!(futures_poll(&mut load).is_none());
        assert!(futures_poll(&mut other).is_none());
        while sent.try_recv().is_ok() {}
        let next = cdp.call(Some("S1"), "Runtime.evaluate", json!({}));
        assert!(next.await.unwrap_err().crashed);
        assert!(sent.try_recv().is_err(), "sent to a page that is gone");
    }

    /// #687: a page that is stuck while its next document waits takes no
    /// navigation either. A document that came meanwhile is not held.
    #[tokio::test]
    async fn a_stuck_page_fails_its_calls_until_another_document_comes() {
        let (cdp, mut sent, _events) = detached_cdp(Duration::from_secs(30));
        let mut waits = Box::pin(cdp.call(Some("S1"), "Page.getFrameTree", json!({})));
        assert!(futures_poll(&mut waits).is_none());
        cdp.hold_stuck("S1", || false);
        fail_crashed(&cdp.pending, "S2");
        cdp.hold_stuck("S2", || true);
        let mut loads = Box::pin(cdp.call(Some("S2"), "Page.navigate", json!({})));
        assert!(futures_poll(&mut loads).is_none(), "a crashed page loads");
        assert!(futures_poll(&mut waits).is_none());
        cdp.hold_stuck("S1", || true);
        assert!(waits.await.unwrap_err().stuck);
        while sent.try_recv().is_ok() {}
        for method in ["Runtime.evaluate", "Page.navigate"] {
            let next = cdp.call(Some("S1"), method, json!({}));
            assert!(next.await.unwrap_err().stuck, "{method}");
        }
        assert!(sent.try_recv().is_err(), "sent to a page that is stuck");
        // The browser answers this one.
        let mut history = Box::pin(cdp.call(Some("S1"), "Page.getNavigationHistory", json!({})));
        assert!(futures_poll(&mut history).is_none());
    }

    #[tokio::test]
    async fn a_dropped_plain_call_leaves_no_pending_entry() {
        let (cdp, _sent, _events) = detached_cdp(Duration::from_secs(30));
        let mut call = Box::pin(cdp.call(None, "X", json!({})));
        assert!(futures_poll(&mut call).is_none());
        drop(call);
        assert!(lock(&cdp.pending).as_ref().unwrap().waiting.is_empty());
    }

    #[tokio::test]
    async fn a_plain_call_drops_a_late_reply() {
        let (cdp, _sent, _events) = detached_cdp(Duration::from_millis(20));
        assert!(cdp.call(None, "X", json!({})).await.unwrap_err().timed_out);
        assert!(lock(&cdp.pending).as_ref().unwrap().waiting.is_empty());
    }

    #[test]
    fn file_events_keep_their_order_across_console_and_file_event_floods() {
        let (cdp, _sent, events) = detached_cdp(Duration::from_secs(1));
        let (_own, mut files) = cdp.subscribe_files();
        let mut shared = cdp.subscribe();
        let mut input = Vec::new();
        for node in 0..256 {
            for _ in 0..8 {
                input.extend_from_slice(b"{\"method\":\"Runtime.consoleAPICalled\"}\0");
            }
            let chooser = json!({
                "method": "Page.fileChooserOpened", "sessionId": "S1",
                "params": {"backendNodeId": node},
            });
            input.extend_from_slice(chooser.to_string().as_bytes());
            input.push(0);
        }
        let reader = std::thread::spawn(move || {
            read_loop(
                std::io::Cursor::new(input),
                cdp.pending.clone(),
                events,
                cdp.routes.clone(),
                cdp.revisions.clone(),
                Arc::downgrade(&cdp.commands),
            );
        });
        for node in 0..256 {
            let event = files.blocking_recv().unwrap();
            assert_eq!(event.method, "Page.fileChooserOpened");
            assert_eq!(event.params["backendNodeId"], node);
        }
        reader.join().unwrap();
        assert!(files.blocking_recv().is_none());
        assert!(matches!(
            shared.try_recv(),
            Err(broadcast::error::TryRecvError::Lagged(_))
        ));
        while let Ok(event) = shared.try_recv() {
            assert_eq!(event.method, "Runtime.consoleAPICalled");
        }
    }

    #[test]
    fn routed_events_skip_the_broadcast_until_the_route_is_dropped() {
        let (cdp, _sent, events) = detached_cdp(Duration::from_secs(1));
        let mut all = cdp.subscribe();
        let frame = |session: &str| {
            format!(
                "{{\"method\":\"Page.screencastFrame\",\"sessionId\":\"{session}\",\"params\":{{\"n\":1}}}}\0"
            )
        };
        let older = cdp.route("S1", "Page.screencastFrame");
        let mut routed = cdp.route("S1", "Page.screencastFrame");
        // Replaced: dropping the older route leaves the newer one in place.
        drop(older);
        let read = |input: String| {
            read_loop(
                std::io::Cursor::new(input.into_bytes()),
                cdp.pending.clone(),
                events.clone(),
                cdp.routes.clone(),
                cdp.revisions.clone(),
                Weak::new(),
            );
            // `read_loop` ends by failing pending calls; reopen for the next.
            *lock(&cdp.pending) = Some(Calls::default());
        };
        read(frame("S1") + &frame("S2"));
        assert_eq!(routed.rx.try_recv().unwrap()["n"], 1);
        // Another session's frame is broadcast as usual.
        let other = all.try_recv().unwrap();
        assert_eq!(other.session.as_deref(), Some("S2"));
        assert!(
            all.try_recv().is_err(),
            "the routed frame was not broadcast"
        );

        drop(routed);
        read(frame("S1"));
        assert_eq!(all.try_recv().unwrap().session.as_deref(), Some("S1"));
    }

    #[test]
    fn revisions_follow_main_frame_commits_even_when_a_loader_repeats() {
        let (cdp, _sent, events) = detached_cdp(Duration::from_secs(1));
        let tab = cdp.track_revision("S1", "T1", 1, Arc::default());
        let other = cdp.track_revision("S2", "T2", 1, Arc::default());
        let events_from_browser = [
            ("Page.frameNavigated", json!({"frame": {"loaderId": "A"}})),
            (
                "Page.navigatedWithinDocument",
                json!({"url": "http://a/#x"}),
            ),
            (
                "Page.frameNavigated",
                json!({"frame": {"parentId": "main"}}),
            ),
            ("Page.frameNavigated", json!({"frame": {"loaderId": "B"}})),
            (
                "Page.frameNavigated",
                json!({"frame": {"loaderId": "A"}, "type": "BackForwardCacheRestore"}),
            ),
        ];
        let mut wire = Vec::new();
        for (method, params) in events_from_browser {
            wire.extend(
                json!({"sessionId": "S1", "method": method, "params": params})
                    .to_string()
                    .bytes(),
            );
            wire.push(0);
        }
        read_loop(
            std::io::Cursor::new(wire),
            cdp.pending.clone(),
            events,
            cdp.routes.clone(),
            cdp.revisions.clone(),
            Weak::new(),
        );
        assert_eq!(tab.get(), 4);
        assert_eq!(other.get(), 1);
    }

    #[test]
    fn a_tab_opens_a_document_until_it_commits_or_stops() {
        let (cdp, _sent, events) = detached_cdp(Duration::from_secs(1));
        let tab = cdp.track_revision("S1", "T", 1, Arc::default());
        let after = |method: &str, params: Value| {
            let msg = json!({"sessionId": "S1", "method": method, "params": params});
            let mut wire = msg.to_string().into_bytes();
            wire.push(0);
            read_loop(
                std::io::Cursor::new(wire),
                cdp.pending.clone(),
                events.clone(),
                cdp.routes.clone(),
                cdp.revisions.clone(),
                Weak::new(),
            );
            tab.opening()
        };
        let start = |frame: &str, kind: &str| {
            after(
                "Page.frameStartedNavigating",
                json!({"frameId": frame, "navigationType": kind, "loaderId": "L2"}),
            )
        };
        let stop = |frame: &str| after("Page.frameStoppedLoading", json!({"frameId": frame}));
        assert!(!start("T", "sameDocument"));
        assert!(!start("T", "historySameDocument"));
        assert!(!start("child", "differentDocument"));
        let mut opened = Box::pin(tab.opened());
        assert!(futures_poll(&mut opened).is_none());
        for kind in ["differentDocument", "reload", "historyDifferentDocument"] {
            assert!(start("T", kind), "{kind}");
            assert!(stop("child"), "a subframe's stop says nothing");
            assert!(!stop("T"));
        }
        // It did not run while they started and stopped.
        assert!(futures_poll(&mut opened).is_some());
        let mut opened = Box::pin(tab.opened());
        assert!(futures_poll(&mut opened).is_none());
        start("T", "differentDocument");
        assert!(futures_poll(&mut opened).is_some());
        let child = json!({"frame": {"parentId": "T"}});
        assert!(after("Page.frameNavigated", child));
        // A reload sent just before commits after this load started.
        let earlier = json!({"frame": {"id": "T", "loaderId": "L1"}});
        assert!(after("Page.frameNavigated", earlier));
        let this = json!({"frame": {"id": "T", "loaderId": "L2"}});
        assert!(!after("Page.frameNavigated", this));
        start("T", "reload");
        assert!(!after("Inspector.targetCrashed", json!({})));

        // #496: a request for the awaited document that ends without one
        // (a 204) ends the wait while the page before still loads; another
        // request's end does not.
        let loading = |method: &str| {
            after(method, json!({"frameId": "T"}));
            tab.loading()
        };
        assert!(loading("Page.frameStartedLoading"));
        start("T", "differentDocument");
        assert!(after(
            "Network.loadingFailed",
            json!({"requestId": "other"})
        ));
        assert!(!after("Network.loadingFailed", json!({"requestId": "L2"})));
        assert!(tab.loading(), "the page before still loads");
        assert!(!loading("Page.frameStoppedLoading"));
    }

    /// #575: the reader records a response before it delivers the load
    /// that ends a wait, so the caller that waited lists its status.
    #[test]
    fn a_response_is_in_the_log_before_the_load_that_follows_it_is_delivered() {
        let (cdp, _sent, events) = detached_cdp(Duration::from_secs(1));
        let log = Arc::<Mutex<Log>>::default();
        let _tab = cdp.track_revision("S1", "T", 1, log.clone());
        let mut delivered = events.subscribe();
        let url = "http://a/";
        let mut wire = Vec::new();
        for (session, method, params) in [
            (
                "S1",
                "Network.requestWillBeSent",
                json!({"requestId": "R", "type": "Document", "request": {"url": url}}),
            ),
            (
                "S1",
                "Network.responseReceived",
                json!({"requestId": "R", "response": {"status": 200}}),
            ),
            (
                "S2",
                "Network.responseReceived",
                json!({"requestId": "R", "response": {"status": 500}}),
            ),
            ("S1", "Page.frameStoppedLoading", json!({"frameId": "T"})),
        ] {
            let msg = json!({"sessionId": session, "method": method, "params": params});
            wire.extend(msg.to_string().into_bytes());
            wire.push(0);
        }
        let reader = {
            let (pending, routes, revisions) = (
                cdp.pending.clone(),
                cdp.routes.clone(),
                cdp.revisions.clone(),
            );
            // The reader holds the only sender: if it ends early, the
            // receive below fails instead of waiting forever.
            std::thread::spawn(move || {
                read_loop(
                    std::io::Cursor::new(wire),
                    pending,
                    events,
                    routes,
                    revisions,
                    Weak::new(),
                )
            })
        };
        loop {
            let event = delivered.blocking_recv().unwrap();
            if event.method == "Page.frameStoppedLoading" {
                break;
            }
        }
        let status = lock(&log).latest_to(url).and_then(|r| r.status);
        assert_eq!(
            status,
            Some(200),
            "another session's response is not this tab's"
        );
        reader.join().unwrap();
    }

    /// The reader keeps each session's open dialog, so a subscriber that
    /// lags never loses it, and a new document ends it.
    #[test]
    fn a_dialog_is_open_from_its_opening_to_its_close_or_the_next_document() {
        let (cdp, _sent, events) = detached_cdp(Duration::from_secs(1));
        let tab = cdp.track_revision("S1", "T1", 1, Arc::default());
        let other = cdp.track_revision("S2", "T2", 1, Arc::default());
        let (shown, elsewhere) = (tab.dialog(), other.dialog());
        let read = |incoming: &[(&str, Value)]| {
            let mut wire = Vec::new();
            for (method, params) in incoming {
                let msg = json!({"sessionId": "S1", "method": method, "params": params});
                wire.extend(msg.to_string().bytes());
                wire.push(0);
            }
            read_loop(
                std::io::Cursor::new(wire),
                cdp.pending.clone(),
                events.clone(),
                cdp.routes.clone(),
                cdp.revisions.clone(),
                Weak::new(),
            );
        };
        let prompt = json!({"type": "prompt", "message": "Name?", "defaultPrompt": "anon"});
        read(&[("Page.javascriptDialogOpening", prompt)]);
        let open = shown.borrow().clone().expect("open");
        assert_eq!(open.dialog.kind, DialogKind::Prompt);
        assert_eq!(open.dialog.message, "Name?");
        assert_eq!(open.dialog.default_prompt.as_deref(), Some("anon"));
        assert!(elsewhere.borrow().is_none(), "another session's page");

        read(&[("Page.javascriptDialogClosed", json!({"result": true}))]);
        assert!(shown.borrow().is_none());
        // The same text again is another dialog: its number tells.
        let alert = json!({"type": "alert", "message": "Hi"});
        read(&[("Page.javascriptDialogOpening", alert)]);
        assert!(
            shown
                .borrow()
                .as_ref()
                .is_some_and(|d| d.dialog.default_prompt.is_none())
        );
        // A document the main frame commits ends it.
        let commit = json!({"frame": {"loaderId": "B"}});
        read(&[("Page.frameNavigated", commit)]);
        assert!(shown.borrow().is_none());
        // A kind Chromium may add is no dialog we can answer.
        read(&[("Page.javascriptDialogOpening", json!({"type": "other"}))]);
        assert!(shown.borrow().is_none());

        // A session that detaches or crashes has no dialog, and a close
        // event that never came is dropped by `forget_dialog`, but only for
        // the dialog it names.
        let alert = json!({"type": "alert", "message": "Hi", "url": "http://a/"});
        for ending in [
            ("Inspector.detached", json!({})),
            ("Inspector.targetCrashed", json!({})),
        ] {
            read(&[("Page.javascriptDialogOpening", alert.clone()), ending]);
            assert!(shown.borrow().is_none());
        }
        read(&[("Page.javascriptDialogOpening", alert.clone())]);
        let open = shown.borrow().clone().expect("open");
        assert_eq!(open.dialog.url, "http://a/");
        tab.forget_dialog(open.id + 1);
        assert!(shown.borrow().is_some(), "another dialog's number");
        tab.forget_dialog(open.id);
        assert!(shown.borrow().is_none());
        read(&[("Page.javascriptDialogOpening", alert)]);
        let detached = json!({"sessionId": "S1"});
        let mut wire = json!({"method": "Target.detachedFromTarget", "params": detached})
            .to_string()
            .into_bytes();
        wire.push(0);
        read_loop(
            std::io::Cursor::new(wire),
            cdp.pending.clone(),
            events.clone(),
            cdp.routes.clone(),
            cdp.revisions.clone(),
            Weak::new(),
        );
        assert!(shown.borrow().is_none());
    }
}
