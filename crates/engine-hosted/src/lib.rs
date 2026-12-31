//! The `hosted` engine backend (`docs/view-hosting.md`): a context whose tabs
//! live in an app that hosts their page views. Each [`Context`] call is
//! forwarded to the workspace's host as one [`HostOp`]; the host's answers
//! and [`HostEvent`]s come back through a [`HostSession`]. The crate does no
//! I/O of its own: whoever owns the host's connection (the service) moves
//! the session's calls out and the replies and events in.
//!
//! The context, not the host, keeps what must outlive the host: each tab's
//! id, URL, title and page revision. Revisions are the host's own numbers
//! plus a per-tab base that only grows (when a host reattaches and loads the
//! tabs again), so a tab's revision never goes back and every number a
//! client holds stays valid across a host loss.

use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::atomic::{AtomicU8, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock};
use std::time::{Duration, Instant};

use base64::Engine as _;
use clast_browser_engine::geometry::Frame;
use clast_browser_engine::{
    AnchorMatch, Area, BodyContent, Bounds, BriefRequest, BriefTraffic, Capability, Chord,
    CloseReason, ConsoleMessage, Context, Cookie, CookieCopy, CookieKey, Described, Dialog,
    DialogKind, DriveInput, Driven, EVENT_BUFFER, ElementShot, Engine, EngineError, HeldByApp,
    HeldKey, InspectOptions, InspectTarget, Inspected, Level, LoadState, Located, LoginBinding,
    LoginField, NetworkRequest, PageSnapshot, PickedRefs, PointFrame, Pointer, Press, Recorded,
    Refusal, RequestDetails, RequestStep, ResponseBody, Result, Screenshot, SelectedOption,
    SentBody, ShownText, StartCheck, TabEvent, TabEventKind, TabId, TabInfo, TabLifecycle,
    TabLifecycleEvent, TabObserver, TabStats, Traffic, TrafficPoint, UploadFile, Usage,
    from_page_json,
};
use clast_browser_protocol::{self as wire, SECRET_MARK};
use tokio::sync::{Notify, broadcast, mpsc, oneshot};

mod cookies;
mod drive;
mod files;
mod pointer;

use pointer::{Cleanup, Release};

pub use cookies::{key_of_wire, wire_key};

/// What a hosted workspace can do with a host that declares everything
/// ([`DECLARABLE`]). The context owns events, budgets, stats and takeover.
pub const CAPABILITIES: &[Capability] = &[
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
    Capability::FillLogin,
    Capability::SelectOption,
    Capability::Paste,
    Capability::Upload,
    Capability::Pointer,
    Capability::Dialogs,
    Capability::Screenshot,
    Capability::Console,
    Capability::Network,
    Capability::RequestDetails,
    Capability::ResponseBody,
    Capability::Traffic,
    Capability::Events,
    Capability::Pick,
    Capability::PickExtend,
    Capability::Markers,
    Capability::Overlay,
    Capability::Anchor,
    Capability::AnchorLookup,
    Capability::Locate,
    Capability::Describe,
    Capability::Inspect,
    Capability::SelectTab,
    Capability::SiteCookies,
    Capability::Drive,
    Capability::DrivePress,
    Capability::Downloads,
    Capability::FilePicker,
    Capability::Budget,
    Capability::Stats,
    Capability::Takeover,
];

/// The capability a host names in its hello, if it is one a host can
/// declare.
pub fn declared_capability(name: &str) -> Option<Capability> {
    DECLARABLE.iter().copied().find(|c| c.name() == name)
}

/// What a host can declare, by [`Capability::name`].
const DECLARABLE: &[Capability] = &[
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
    Capability::FillLogin,
    Capability::SelectOption,
    Capability::Paste,
    Capability::Upload,
    Capability::Pointer,
    Capability::Dialogs,
    Capability::Screenshot,
    Capability::Console,
    Capability::Network,
    Capability::RequestDetails,
    Capability::ResponseBody,
    Capability::Traffic,
    Capability::Pick,
    Capability::PickExtend,
    Capability::Markers,
    Capability::Overlay,
    Capability::Anchor,
    Capability::AnchorLookup,
    Capability::Locate,
    Capability::Describe,
    Capability::Inspect,
    Capability::SelectTab,
    Capability::SiteCookies,
    Capability::Drive,
    Capability::DrivePress,
    Capability::Downloads,
    Capability::FilePicker,
];

/// Bytes of a file per [`wire::HostOp::UploadChunk`], before base64: well
/// inside the host connection's 64 MiB message.
const UPLOAD_CHUNK: usize = 1 << 20;

/// How long a host gets to hide passwords in what a reply says. It asks no
/// page, so only one that hangs takes longer, and a list of tabs waits for it.
const HIDE_WITHIN: Duration = Duration::from_secs(2);

/// How many hidden texts a tab remembers, and the longest one.
const MAX_HIDDEN: usize = 8;
const MAX_HIDDEN_BYTES: usize = 8 << 10;

/// How long a host gets to answer a call, and how long a host that missed
/// a deadline may stay silent before it counts as gone.
#[derive(Debug, Clone, Copy)]
pub struct Timing {
    pub deadline: Duration,
    pub grace: Duration,
}

impl Default for Timing {
    fn default() -> Self {
        Self {
            deadline: Duration::from_secs(30),
            grace: Duration::from_secs(10),
        }
    }
}

/// The engine whose contexts are hosted. It runs no browser: its contexts
/// wait for a host.
pub struct HostedEngine(pub Timing);

impl Engine for HostedEngine {
    type Context = HostedContext;

    fn capabilities(&self) -> &'static [Capability] {
        CAPABILITIES
    }

    async fn create_context(&self) -> Result<HostedContext> {
        Ok(HostedContext::new(self.0))
    }
}

/// A workspace whose host already holds it.
#[derive(Debug)]
pub struct HostTaken;

/// One call for the host, ready to go on its connection.
pub struct OutgoingCall {
    pub id: u64,
    pub tab: String,
    pub revision: Option<u64>,
    /// The grant of the agent it runs for ([`clast_browser_engine::acting_for`]).
    pub grant: Option<String>,
    pub call: wire::HostOp,
    /// When the service stops waiting for the answer.
    expires: Instant,
    claim: Claim,
    shared: Arc<Shared>,
    generation: u64,
}

impl std::fmt::Debug for OutgoingCall {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("OutgoingCall")
            .field("id", &self.id)
            .field("tab", &self.tab)
            .field("call", &self.call)
            .finish()
    }
}

/// A call being written. While it lives the host counts as writing: one that
/// stays at it past the deadline and grace is not reading, and is dropped,
/// whatever else it sends.
pub struct Writing {
    shared: Arc<Shared>,
    generation: u64,
}

impl Drop for Writing {
    fn drop(&mut self) {
        let mut st = self.shared.lock();
        if let Some(h) = st.host.as_mut().filter(|h| h.generation == self.generation) {
            h.writing_since = None;
        }
    }
}

impl OutgoingCall {
    /// The time left to send with this call. Expired overlay cleanup, answers
    /// about files and the ends of grants still go to the host with zero time
    /// left. Other expired calls return `None`.
    pub fn remaining(&self) -> Option<Duration> {
        self.expires
            .checked_duration_since(Instant::now())
            .or_else(|| {
                let must_send = matches!(
                    self.call,
                    wire::HostOp::ClearOverlay { .. }
                        | wire::HostOp::AppsAttached { .. }
                        | wire::HostOp::AnswerAppRequest { .. }
                        | wire::HostOp::GrantEnded { .. }
                );
                must_send.then_some(Duration::ZERO)
            })
    }

    /// The call will not be written: its time ran out.
    pub fn skip(self) {
        self.shared.lock().forget_unheard(self.id);
    }

    /// The writer starts writing the call: from here it counts as sent, and
    /// its caller can no longer take it back. `None` when the caller gave
    /// up first or a takeover stopped it; the call must not be written. Keep
    /// the result until the write ends.
    pub fn begin(&self) -> Option<Writing> {
        self.shared.refuse_if_stopped(self.id);
        let mut st = self.shared.lock();
        let h = st
            .host
            .as_mut()
            .filter(|h| h.generation == self.generation)?;
        if !self.claim.begin() {
            return None;
        }
        h.writing_since = Some(Instant::now());
        if let Some(running) = h.running.as_mut().filter(|_| holds_its_tab(&self.call)) {
            running.insert(self.id, self.tab.clone());
        }
        if matches!(self.call, wire::HostOp::KeyDown { .. })
            && let Ok(t) = st.tab(&TabId(self.tab.clone()))
        {
            t.key_press = Some(self.id);
        }
        if let wire::HostOp::Mouse { event } = &self.call
            && let Ok(t) = st.tab(&TabId(self.tab.clone()))
        {
            let (wire::MouseEvent::Move { x, y, .. }
            | wire::MouseEvent::Down { x, y }
            | wire::MouseEvent::Up { x, y }
            | wire::MouseEvent::Wheel { x, y, .. }) = *event;
            t.pointer_at = Some([x, y]);
            if matches!(event, wire::MouseEvent::Down { .. }) {
                t.pointer_press = Some(self.id);
            }
        }
        Some(Writing {
            shared: self.shared.clone(),
            generation: self.generation,
        })
    }
}

/// Whether a host that declares `tab_order` runs the tab's next call only once
/// `call` is done. A picture of the viewport changes nothing and can take as
/// long as a frame of another site is busy, while the page around it takes
/// input. A watched tab always has one under way.
pub fn holds_its_tab(call: &wire::HostOp) -> bool {
    !matches!(
        call,
        wire::HostOp::Screenshot {
            area: wire::Area::Viewport
        }
    )
}

/// Whether `op` changes the tab's page in a way that a takeover stops until it
/// is on its way ([`clast_browser_engine::may_start`]).
fn starts(op: &wire::HostOp) -> bool {
    use wire::HostOp as H;
    matches!(
        op,
        // A change to a tab whose view was lost or sleeps loads its page first.
        H::OpenTab { .. }
            | H::Wake
            | H::CloseTab
            | H::Navigate { .. }
            | H::Back
            | H::Forward
            | H::Reload
            | H::Stop
            | H::SetViewport { .. }
    )
}

/// Whether a queued call has left for the host. The writer takes the claim
/// before it writes; a caller that gives up cancels it first, so a call
/// nobody waits for is never delivered late, and a caller can tell a call
/// that never left from one that may have run.
#[derive(Clone, Default)]
struct Claim {
    state: Arc<AtomicU8>,
    /// For a call that [`starts`] a change: whether it still may. A takeover
    /// refuses it for as long as it is not written.
    start: Option<StartCheck>,
}

const QUEUED: u8 = 0;
const WRITTEN: u8 = 1;
const CANCELLED: u8 = 2;

impl Claim {
    fn of(op: &wire::HostOp) -> Self {
        Self {
            start: starts(op).then(StartCheck::current),
            ..Self::default()
        }
    }

    /// Fails once a takeover stopped the call. Takes the service's own locks,
    /// so never called with the state's.
    fn may_start(&self) -> Result<()> {
        self.start.as_ref().map_or(Ok(()), StartCheck::run)
    }

    /// The writer may send the call.
    fn begin(&self) -> bool {
        self.state
            .compare_exchange(QUEUED, WRITTEN, Ordering::SeqCst, Ordering::SeqCst)
            .is_ok()
    }

    fn cancelled(&self) -> bool {
        self.state.load(Ordering::SeqCst) == CANCELLED
    }

    fn written(&self) -> bool {
        self.state.load(Ordering::SeqCst) == WRITTEN
    }

    /// The call will never be sent; false when it already was.
    fn cancel(&self) -> bool {
        self.state
            .compare_exchange(QUEUED, CANCELLED, Ordering::SeqCst, Ordering::SeqCst)
            .is_ok()
    }
}

/// The host's answer as the caller needs it: the tab's service revision it
/// reports (translated with the base of the host that answered), the ref
/// epoch when the call was queued, and the result.
struct Answer {
    revision: u64,
    epoch: u64,
    result: wire::HostResult,
}

/// Scope even a host's reused ref numbers to the document that issued them.
fn ref_suffix(epoch: u64, revision: u64) -> String {
    format!("~{epoch}.{revision}")
}

fn resolve_ref(r: &str, suffix: &str) -> Result<String> {
    if let Some(own) = r.strip_suffix(suffix) {
        return Ok(own.to_owned());
    }
    if let Some((_, scope)) = r.rsplit_once('~')
        && let Some((epoch, revision)) = scope.split_once('.')
        && epoch.parse::<u64>().is_ok()
        && revision.parse::<u64>().is_ok()
    {
        return Err(EngineError::StaleRef(r.to_owned()));
    }
    Err(EngineError::UnknownRef(r.to_owned()))
}

/// `text`, a snapshot, with each `[ref=..]` attribute scoped. Quoted page text
/// is left alone, as the snapshot's own readers do.
fn scope_snapshot(text: &str, suffix: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for line in text.split_inclusive('\n') {
        let (mut quoted, mut escaped, mut last) = (false, false, 0);
        for (i, c) in line.char_indices() {
            if quoted {
                match (escaped, c) {
                    (true, _) => escaped = false,
                    (false, '\\') => escaped = true,
                    (false, '"') => quoted = false,
                    _ => {}
                }
                continue;
            }
            match c {
                '"' => quoted = true,
                ':' if line[i..].starts_with(": ") => break,
                '[' if line[..i].ends_with(' ') && line[i..].starts_with("[ref=") => {
                    if let Some(end) = line[i..].find(']') {
                        out.push_str(&line[last..i + end]);
                        out.push_str(suffix);
                        last = i + end;
                    }
                }
                _ => {}
            }
        }
        out.push_str(&line[last..]);
    }
    out
}

struct Tab {
    url: String,
    title: String,
    /// Service revision: `base` plus the host's revision of the document.
    revision: u64,
    base: u64,
    host_revision: u64,
    ref_epoch: u64,
    /// Only a recording can reuse this node after control changes hands.
    /// Ordinary interaction refs still expire on every hand back.
    recording: Option<(String, u64, String)>,
    can_go_back: bool,
    can_go_forward: bool,
    /// The host tore the view down; the next call that needs the page
    /// wakes it.
    asleep: bool,
    /// The host could not load the tab again, so it has no view of it
    /// ([`HostedContext::restore`]): the next call that needs the page opens
    /// it again. Also `asleep`.
    unopened: bool,
    /// A reattached host was told to load the tab again: the next call that
    /// needs the page reports it as reloaded.
    reload_owed: bool,
    picking: bool,
    picked: PickedRefs,
    /// The dialog the host reported open ([`wire::HostEvent::DialogOpened`]).
    dialog: Option<Dialog>,
    /// The latest dialog to open, answered or not.
    latest_dialog: Option<Dialog>,
    /// The host's number for it, which an answer names. Kept once it closed:
    /// an answer sent then is not for a dialog the host is yet to report.
    latest_dialog_id: Option<u64>,
    /// How many dialogs the host has reported open: a call that finds it
    /// higher on a `dialog_open` answer opened one.
    dialogs_opened: u64,
    /// The view loads another document that has not replaced its page yet.
    opening: bool,
    /// The host said that the page has not finished loading.
    unfinished: bool,
    /// The host said that the page crashed, and it has loaded none since.
    crashed: bool,
    /// The host epoch and revision a running pointer gesture placed
    /// its points in: its mouse events go to that document only.
    gesture_document: Option<(u64, u64)>,
    /// Where the last mouse event the host began writing put the pointer:
    /// a gesture dropped part way releases there, not at a move that never left.
    pointer_at: Option<[f64; 2]>,
    /// A successful pointer down whose hold continues across calls.
    pointer_held: bool,
    /// A gesture stopped at a dialog it opened: the button is released once
    /// the dialog is gone, when the page can see it.
    release_owed: bool,
    /// A press that may have reached the native view, until a later release
    /// is confirmed. Preserved across host loss.
    pointer_press: Option<u64>,
    /// The last `key_down` that may have reached the native view, until a
    /// later release of all keys is confirmed. Preserved across host loss.
    key_press: Option<u64>,
    /// The tab whose page opened this one, as the host named it (#534).
    opener: Option<TabId>,
    /// The last addresses and titles in which an app hid something, with what
    /// it left, and the number of its connection. The next app does not know what
    /// to hide in them.
    hidden: VecDeque<(String, String, u64)>,
    /// An app has shown a page in it, not only a saved address.
    shown: bool,
}

impl Tab {
    fn new(url: &str, ref_epoch: u64) -> Self {
        Self {
            url: url.to_owned(),
            title: String::new(),
            revision: 0,
            base: 0,
            host_revision: 0,
            ref_epoch,
            recording: None,
            can_go_back: false,
            can_go_forward: false,
            asleep: false,
            unopened: false,
            reload_owed: false,
            picking: false,
            picked: PickedRefs::default(),
            dialog: None,
            latest_dialog: None,
            latest_dialog_id: None,
            dialogs_opened: 0,
            opening: false,
            unfinished: false,
            crashed: false,
            gesture_document: None,
            pointer_at: None,
            pointer_held: false,
            release_owed: false,
            pointer_press: None,
            key_press: None,
            opener: None,
            hidden: VecDeque::new(),
            shown: false,
        }
    }

    fn info(&self) -> TabInfo {
        TabInfo {
            url: self.url.clone(),
            title: self.title.clone(),
            revision: self.revision,
            can_go_back: self.can_go_back,
            can_go_forward: self.can_go_forward,
            opener: self.opener.clone(),
        }
    }

    /// `texts` as an app last left them, or as `other` has them.
    fn as_hidden(&self, texts: &[ShownText], other: fn(&ShownText) -> String) -> Vec<String> {
        let shown = |text| self.was_hidden(text).unwrap_or_else(|| other(text));
        texts.iter().map(shown).collect()
    }

    fn was_hidden(&self, text: &ShownText) -> Option<String> {
        let mut earlier = self.hidden.iter();
        let earlier = earlier.find(|(read, ..)| read == text.text())?;
        Some(earlier.1.clone())
    }

    /// What of `text` to show, of which the app of connection `generation` left
    /// `left`. Another app before it may have known of other passwords.
    fn join_hidden(&mut self, text: &ShownText, left: String, generation: u64) -> String {
        let at = self
            .hidden
            .iter()
            .position(|(read, ..)| read == text.text());
        let (left, generation) = match at.and_then(|at| self.hidden.remove(at)) {
            Some((_, earlier, of)) if left == text.text() || left == earlier => (earlier, of),
            // Each knows of what the other left, also in the site.
            Some((_, earlier, of)) if of != generation => {
                let site = |left: &str| match text {
                    ShownText::Address(_) => unread(&ShownText::Address(left.to_owned())),
                    _ => SECRET_MARK.to_owned(),
                };
                let (one, other) = (site(&earlier), site(&left));
                let shown = if one == other {
                    one
                } else {
                    SECRET_MARK.to_owned()
                };
                (shown, of)
            }
            _ => (left, generation),
        };
        let kept = matches!(text, ShownText::Address(_) | ShownText::Title(_));
        if kept && left != text.text() && text.text().len() <= MAX_HIDDEN_BYTES {
            self.hidden.truncate(MAX_HIDDEN - 1);
            let read = text.text().to_owned();
            self.hidden.push_front((read, left.clone(), generation));
        }
        left
    }

    /// Takes in the host's revision; revisions only go forward.
    fn adopt(&mut self, host_revision: u64) {
        if host_revision > 0 {
            self.host_revision = self.host_revision.max(host_revision);
            self.revision = self.revision.max(self.base + host_revision);
        }
    }
}

enum Waiter {
    Caller(oneshot::Sender<Answered>),
    /// An overlay clear, or the close of a tab whose open was cut off, that
    /// is sent though no caller waits.
    Cleanup,
    /// A reattach's `open_tab`: nobody waits, the reply sets the tab up.
    Reopen,
    /// An attach's delete of these cookies, ahead of its reopens.
    Forget(Vec<CookieKey>),
}

/// A host's answer as the waiting call gets it: the revision and ref epoch
/// it maps to, the outcome, and for a `dialog_open` error the engine error,
/// decided when the answer arrived, from the dialog then on the tab.
type Answered = (u64, u64, wire::HostOutcome, Option<EngineError>);

struct Pending {
    generation: u64,
    ref_epoch: u64,
    tab: TabId,
    waiter: Waiter,
    claim: Claim,
    /// The call opens a new tab for a caller; the tab exists only if the
    /// call is (or may have been) sent.
    opens: bool,
    /// The call closes the tab; an answer removes it at once.
    closes: bool,
    /// A successful start needs a picker result unless it already arrived.
    awaits_pick: bool,
    releases_pointer: bool,
    releases_keys: bool,
    /// The tab's count of reported dialogs when the call was queued.
    dialogs_opened: u64,
    /// The call while it waits to be written. Held here, not in the queue, so
    /// a caller that gives up (or a host that goes) frees its payload at once.
    outgoing: Option<OutgoingCall>,
}

struct Host {
    generation: u64,
    ref_epoch: u64,
    pointer_hold: bool,
    grant_ended: bool,
    /// The host puts the pages of idle tabs to rest by itself.
    freeze: bool,
    /// A `close_tab` ends the load or open of the tab that still runs.
    close_ends_load: bool,
    /// Woken when the host is dropped, so its connection can end.
    gone: Arc<Notify>,
    /// Ids of calls waiting in `pending`, in order.
    calls: mpsc::UnboundedSender<u64>,
    capabilities: Vec<Capability>,
    heard: Instant,
    /// Since when the writer has been on its current line.
    writing_since: Option<Instant>,
    /// For a host that declares `tab_order` (it runs the calls of a tab one at
    /// a time, in the order they come): the calls it was sent and has not
    /// answered, with their tabs, also those whose caller gave up.
    running: Option<HashMap<u64, String>>,
    /// Woken by each answer.
    answered: Arc<Notify>,
}

#[derive(Default)]
struct State {
    tabs: Vec<(TabId, Tab)>,
    /// The last host declared `hide_held`: it keeps what password fields held.
    hides_held: bool,
    /// A tab a new host cannot load stays, to be tried again.
    keeps_tabs: bool,
    next_tab: u64,
    next_call: u64,
    next_generation: u64,
    next_ref_epoch: u64,
    engine: Option<String>,
    host: Option<Host>,
    pending: HashMap<u64, Pending>,
    /// Cookies to delete from the workspace's store that no host confirmed
    /// gone yet.
    doomed: Vec<CookieKey>,
}

impl State {
    fn tab(&mut self, id: &TabId) -> Result<&mut Tab> {
        self.tabs
            .iter_mut()
            .find(|(t, _)| t == id)
            .map(|(_, t)| t)
            .ok_or_else(|| EngineError::UnknownTab(id.0.clone()))
    }

    /// Forgets a call that is not sent and that nobody waits for, who would
    /// have forgotten it.
    fn forget_unheard(&mut self, id: u64) {
        let unheard = |p: &Pending| matches!(&p.waiter, Waiter::Caller(tx) if tx.is_closed());
        if self.pending.get(&id).is_some_and(unheard) {
            self.pending.remove(&id);
        }
    }

    /// Sends the call just queued as `id` without waiting for the tab's calls
    /// before it, also when a person takes the tab.
    fn send_at_once(&mut self, id: u64) -> &mut Pending {
        let pending = self.pending.get_mut(&id).expect("just queued");
        pending.claim.start = None;
        if let Some(call) = &mut pending.outgoing {
            call.claim.start = None;
        }
        pending
    }
}

struct Shared {
    state: Mutex<State>,
    events: broadcast::Sender<TabEvent>,
    lifecycle: TabLifecycle,
    timing: Timing,
    /// Woken when an attach's cookie delete ended, or its host went.
    forgot: Notify,
}

impl Shared {
    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn emit(&self, tab: &TabId, kind: TabEventKind) {
        let _ = self.events.send(TabEvent {
            tab: tab.clone(),
            kind,
        });
    }

    /// Forgets a tab the host does not have, and says it closed. Whether it
    /// was there.
    fn remove_tab(&self, st: &mut State, tab: &TabId, reason: CloseReason) -> bool {
        let before = st.tabs.len();
        st.tabs.retain(|(t, _)| t != tab);
        let removed = st.tabs.len() != before;
        if removed {
            // A close whose caller gave up, and that the host did not answer.
            st.pending.retain(|_, p| {
                let unheard = matches!(&p.waiter, Waiter::Caller(tx) if tx.is_closed());
                !(p.closes && unheard && p.tab == *tab)
            });
            // An open still queued for it is taken back with it, so a host
            // is never told to open a tab that no longer exists.
            let opens = |_: &u64, p: &mut Pending| {
                let reopens = matches!(p.waiter, Waiter::Reopen);
                p.tab == *tab && (reopens || p.opens) && (p.claim.cancel() || reopens)
            };
            for (_, p) in st.pending.extract_if(opens) {
                if let Waiter::Caller(tx) = p.waiter {
                    let gone = EngineError::UnknownTab(tab.0.clone());
                    let error = wire::ErrorBody {
                        code: wire::ErrorCode::UnknownTab,
                        message: gone.to_string(),
                    };
                    let outcome = wire::HostOutcome::Error(error);
                    let _ = tx.send((0, p.ref_epoch, outcome, Some(gone)));
                }
            }
            self.lifecycle.emit(tab, TabLifecycleEvent::Closed(reason));
            self.emit(tab, TabEventKind::Closed);
        }
        removed
    }

    /// The host of `generation` went away: its calls will never be answered.
    /// A tab opened for a caller by a call that never left is removed here,
    /// under the lock, before any replacement host can be told to reopen it;
    /// one whose open may have run stays, and the next host opens it.
    fn drop_host(&self, st: &mut State, generation: u64) {
        if !st.host.as_ref().is_some_and(|h| h.generation == generation) {
            return;
        }
        if let Some(host) = st.host.take() {
            host.gone.notify_one();
        }
        let dropped: Vec<Pending> = {
            let ids: Vec<u64> = st
                .pending
                .iter()
                .filter(|(_, p)| p.generation == generation)
                .map(|(id, _)| *id)
                .collect();
            ids.into_iter()
                .filter_map(|id| st.pending.remove(&id))
                .collect()
        };
        self.forgot.notify_waiters();
        for p in dropped {
            // An open that never left has no view behind it, whether this
            // cancelled it or its caller already had.
            p.claim.cancel();
            let retried = st.tab(&p.tab).is_ok_and(|t| t.unopened);
            if p.opens && !p.claim.written() && !retried {
                self.remove_tab(st, &p.tab, CloseReason::Unknown);
            }
        }
        for (id, tab) in &mut st.tabs {
            tab.crashed = false;
            tab.picked.clear();
            if std::mem::take(&mut tab.picking) {
                self.emit(id, TabEventKind::PickCancelled);
            }
            // The next host numbers its own.
            tab.latest_dialog_id = None;
            // The host's dialog went with its view.
            if tab.dialog.take().is_some() {
                self.emit(id, TabEventKind::DialogClosed);
            }
        }
    }
}

/// A workspace's tabs, held for a host that may come and go.
pub struct HostedContext {
    shared: Arc<Shared>,
    /// Held while a sleeping view is woken, so concurrent calls wake it once.
    waking: tokio::sync::Mutex<()>,
}

impl HostedContext {
    pub fn new(timing: Timing) -> Self {
        Self {
            shared: Arc::new(Shared {
                state: Mutex::default(),
                events: broadcast::channel(EVENT_BUFFER).0,
                lifecycle: TabLifecycle::default(),
                timing,
                forgot: Notify::new(),
            }),
            waking: tokio::sync::Mutex::default(),
        }
    }

    /// Lists `tabs` (URL and title) as a context an earlier process had
    /// them, before any host attaches: the first one opens each by its URL.
    /// From then on a tab a new host cannot load (its site is down, the Mac
    /// is offline) stays listed with its URL, and the next call that needs
    /// its page tries again.
    pub fn restore(&self, tabs: impl IntoIterator<Item = (String, String)>) {
        let mut st = self.shared.lock();
        st.keeps_tabs = true;
        for (url, title) in tabs {
            st.next_tab += 1;
            let id = TabId(format!("t{}", st.next_tab));
            let tab = Tab {
                title,
                ..Tab::new(&url, st.next_ref_epoch)
            };
            st.tabs.push((id.clone(), tab));
            self.shared.lifecycle.emit(&id, TabLifecycleEvent::Opened);
            self.shared.emit(&id, TabEventKind::Opened);
        }
    }

    /// Keeps every tab awake at a host that puts idle ones to rest, for a
    /// session whose pages run without calls. To be repeated before a tab was
    /// idle that long.
    pub fn keep_awake(&self) {
        let mut st = self.shared.lock();
        // A call under way keeps its tab awake too.
        let in_use: HashSet<TabId> = st.pending.values().map(|p| p.tab.clone()).collect();
        let tabs: Vec<TabId> = (st.tabs.iter())
            .filter(|(id, tab)| !tab.asleep && !in_use.contains(id))
            .map(|(id, _)| id.clone())
            .collect();
        for tab in tabs {
            self.shared.wake_soon(&mut st, &tab);
        }
    }

    /// The abilities the live host declared, or `None` while no host is
    /// connected.
    pub fn capabilities(&self) -> Option<Vec<Capability>> {
        let st = self.shared.lock();
        st.host.as_ref().map(|h| h.capabilities.clone())
    }

    pub fn engine(&self) -> Option<String> {
        self.shared.lock().engine.clone()
    }

    /// Makes the caller the workspace's host. Every tab is opened again in
    /// the new host by its URL; nothing a client asked before is replayed.
    /// Fails while another host is live.
    pub fn attach(
        &self,
        engine: &str,
        declared: &[String],
    ) -> std::result::Result<HostSession, HostTaken> {
        let mut st = self.shared.lock();
        if st.host.is_some() {
            return Err(HostTaken);
        }
        st.engine = Some(engine.to_owned());
        st.next_generation += 1;
        let generation = st.next_generation;
        let ref_epoch = st.next_ref_epoch;
        st.next_ref_epoch += 1;
        let (calls, queue) = mpsc::unbounded_channel();
        let mut capabilities: Vec<Capability> = declared
            .iter()
            .filter_map(|name| declared_capability(name))
            .collect();
        capabilities.extend([Capability::Events, Capability::Budget, Capability::Takeover]);
        capabilities.dedup();
        let pointer_hold = declared.iter().any(|n| n == "pointer_hold");
        let freeze = declared.iter().any(|n| n == "freeze");
        let tab_order = declared.iter().any(|n| n == "tab_order");
        st.hides_held = declared.iter().any(|n| n == "hide_held");
        let gone = Arc::new(Notify::new());
        let answered = Arc::new(Notify::new());
        st.host = Some(Host {
            generation,
            ref_epoch,
            pointer_hold,
            grant_ended: declared.iter().any(|n| n == wire::GRANT_ENDED),
            freeze,
            close_ends_load: declared.iter().any(|n| n == "close_ends_load"),
            gone: gone.clone(),
            calls: calls.clone(),
            capabilities,
            heard: Instant::now(),
            writing_since: None,
            running: tab_order.then(HashMap::new),
            answered: answered.clone(),
        });
        let expires = Instant::now() + self.shared.timing.deadline;
        let mut reopen = Vec::new();
        for (id, tab) in &mut st.tabs {
            tab.base = tab.revision;
            tab.host_revision = 0;
            tab.ref_epoch = ref_epoch;
            tab.recording = None;
            tab.asleep = false;
            tab.unopened = false;
            tab.can_go_back = false;
            tab.can_go_forward = false;
            // Owed from now, not from the host's reply: a call queued behind
            // the reopen must already report it.
            tab.reload_owed = true;
            // A dialog of the host before has no page here.
            tab.dialog = None;
            (tab.opening, tab.unfinished) = (false, false);
            tab.pointer_held &= pointer_hold;
            // `pointer_press` has it released below.
            tab.release_owed = false;
            reopen.push((
                id.clone(),
                tab.url.clone(),
                tab.pointer_press.is_some(),
                tab.key_press.is_some(),
            ));
        }
        // First of all: no page loads with a cookie that was to be gone.
        let forgets = self.forget_first(&mut st);
        let owes_answers = !st.doomed.is_empty() || !reopen.is_empty();
        // Cleanup is safe before the replacement has opened any tabs. It
        // must precede even the reopens, which can execute page handlers.
        if pointer_hold {
            for (tab, _, pressed, _) in &reopen {
                if *pressed {
                    let _ = self.enqueue(&mut st, tab, wire::HostOp::ReleasePointer);
                }
            }
        }
        // A host without `key_hold` refuses this, and holds no key.
        for (tab, _, _, pressed) in &reopen {
            if *pressed {
                let _ = self.enqueue(&mut st, tab, wire::HostOp::ReleaseKeys);
            }
        }
        for (tab, url, _, _) in reopen {
            st.next_call += 1;
            let id = st.next_call;
            let claim = Claim::default();
            let call = wire::HostOp::OpenTab { url: Some(url) };
            let outgoing = OutgoingCall {
                id,
                tab: tab.0.clone(),
                revision: None,
                grant: None,
                call,
                expires,
                claim: claim.clone(),
                shared: self.shared.clone(),
                generation,
            };
            st.pending.insert(
                id,
                Pending {
                    generation,
                    ref_epoch,
                    tab,
                    waiter: Waiter::Reopen,
                    claim,
                    opens: false,
                    closes: false,
                    awaits_pick: false,
                    releases_pointer: false,
                    releases_keys: false,
                    dialogs_opened: 0,
                    outgoing: Some(outgoing),
                },
            );
            let _ = calls.send(id);
        }
        // An older app that cannot delete them gets no tab either.
        if forgets.is_err() {
            self.shared.drop_host(&mut st, generation);
        }
        // A host that stays on one line past the deadline and the grace period
        // is not reading: it is dropped, whatever else it sends.
        let shared = self.shared.clone();
        tokio::spawn(async move {
            let limit = shared.timing.deadline + shared.timing.grace;
            let tick =
                (shared.timing.grace / 4).clamp(Duration::from_millis(10), Duration::from_secs(1));
            loop {
                tokio::time::sleep(tick).await;
                let mut st = shared.lock();
                match st.host.as_ref() {
                    Some(h) if h.generation == generation => {
                        if h.writing_since.is_some_and(|t| t.elapsed() >= limit) {
                            shared.drop_host(&mut st, generation);
                            return;
                        }
                    }
                    _ => return,
                }
            }
        });
        if owes_answers {
            // A host that has not answered its cookie delete and reopens by the
            // deadline and the grace period after it is dropped, whatever else
            // it says: its tabs are not known to be open there.
            let shared = self.shared.clone();
            tokio::spawn(async move {
                tokio::time::sleep(shared.timing.deadline + shared.timing.grace).await;
                let mut st = shared.lock();
                let unanswered = st.pending.values().any(|p| {
                    p.generation == generation
                        && matches!(p.waiter, Waiter::Reopen | Waiter::Forget(_))
                });
                if unanswered {
                    shared.drop_host(&mut st, generation);
                }
            });
        }
        Ok(HostSession {
            shared: self.shared.clone(),
            generation,
            queue: Some(Queue {
                ids: queue,
                waiting: VecDeque::new(),
                answered,
            }),
            gone,
            files: OnceLock::new(),
        })
    }

    /// Queues `op` for the host, under the caller's lock so that nothing
    /// (a reattach, say) comes between what the caller decided and the call.
    fn enqueue(&self, st: &mut State, tab: &TabId, op: wire::HostOp) -> Result<Queued> {
        self.shared.enqueue(st, tab, op)
    }
}

impl Shared {
    /// `tab`'s dialog is gone: sends the release a gesture still owes the
    /// page, ahead of any later input.
    fn dialog_gone(self: &Arc<Self>, st: &mut State, tab: &TabId) {
        if st
            .tab(tab)
            .is_ok_and(|t| std::mem::take(&mut t.release_owed))
        {
            // Its answer goes nowhere; the host's reply clears the call.
            let _ = self.enqueue(st, tab, wire::HostOp::ReleasePointer);
        }
    }

    /// Has the host close `tab`, whose open was sent and lost its caller, so
    /// that nobody knows its id or whether it has its view back. Whether the tab can go: only a host that runs
    /// a tab's calls in their order, or ends the open for the close, is sure to
    /// keep no view, and a host that is gone took it along.
    fn close_unheard(self: &Arc<Self>, st: &mut State, tab: &TabId) -> bool {
        match &st.host {
            None => return true,
            Some(host) if host.running.is_none() && !host.close_ends_load => return false,
            Some(_) => {}
        }
        let Ok(close) = self.enqueue(st, tab, wire::HostOp::CloseTab) else {
            return false;
        };
        // Sent beside the open it ends, and whoever holds the tab.
        let close = st.send_at_once(close.id);
        close.waiter = Waiter::Cleanup;
        // Never too late for the host: nobody asks again, and its loss takes
        // the view along.
        if let Some(call) = &mut close.outgoing {
            call.expires += Duration::from_secs(24 * 60 * 60);
        }
        true
    }

    /// Has a host that puts idle tabs to rest run the page of `tab`. Nobody
    /// waits for the answer, which comes after the tab's calls before it: a
    /// person takes a tab over also while its page hangs in one.
    fn wake_soon(self: &Arc<Self>, st: &mut State, tab: &TabId) {
        if st.host.as_ref().is_some_and(|host| host.freeze)
            && let Ok(queued) = self.enqueue(st, tab, wire::HostOp::Wake)
        {
            st.send_at_once(queued.id);
        }
    }

    /// [`HostedContext::enqueue`].
    fn enqueue(
        self: &Arc<Self>,
        st: &mut State,
        tab: &TabId,
        mut op: wire::HostOp,
    ) -> Result<Queued> {
        // The host could open it after the close.
        let closing =
            |p: &Pending| p.closes && p.tab == *tab && matches!(p.waiter, Waiter::Caller(_));
        if matches!(op, wire::HostOp::OpenTab { .. }) && st.pending.values().any(closing) {
            return Err(EngineError::Busy("the tab is closing".into()));
        }
        let mutates = op.mutates();
        let state = st.tab(tab)?;
        let (host_revision, epoch) = (state.host_revision, state.ref_epoch);
        let gesture_document = state.gesture_document;
        if let wire::HostOp::AnswerDialog { dialog, .. } = &mut op {
            *dialog = state.latest_dialog_id;
        }
        let dialogs_opened = state.dialogs_opened;
        let suffix = ref_suffix(epoch, state.revision);
        let Some(host) = &st.host else {
            return Err(unavailable("no host is connected to this workspace"));
        };
        if matches!(op, wire::HostOp::ReleasePointer) && !host.pointer_hold {
            return Err(EngineError::Unsupported(Capability::Pointer));
        }
        let capability = needed(&op);
        // Checked again against the host the call goes to: the one checked
        // before a wake may have been replaced meanwhile. A host without
        // roots would ignore one and send the whole page.
        let declared = matches!(
            capability,
            Capability::Anchor
                | Capability::AnchorLookup
                | Capability::Overlay
                | Capability::Describe
                | Capability::Inspect
                | Capability::Locate
                | Capability::Press
                | Capability::KeyHold
                | Capability::Fill
                | Capability::FillLogin
                | Capability::SelectOption
                | Capability::Paste
                | Capability::Upload
                | Capability::Dialogs
                | Capability::SelectTab
                | Capability::SetViewport
                | Capability::SnapshotRoot
                | Capability::RequestDetails
                | Capability::ResponseBody
                | Capability::Traffic
                | Capability::Drive
        ) || matches!(op, wire::HostOp::Place { .. } | wire::HostOp::Mouse { .. });
        if declared && !host.capabilities.contains(&capability) {
            return Err(EngineError::Unsupported(capability));
        }
        let generation = host.generation;
        let calls = host.calls.clone();
        // A ref names an element of the host that issued it.
        let reference = match &mut op {
            wire::HostOp::Screenshot {
                area: wire::Area::Recording(r),
            } => {
                let state = st.tab(tab)?;
                let own = match &state.recording {
                    Some((pinned, rev, own)) if pinned == r && *rev == state.revision => {
                        own.clone()
                    }
                    _ => {
                        let own = resolve_ref(r, &suffix).map_err(|e| unrun(e, capability))?;
                        state.recording = Some((r.clone(), state.revision, own.clone()));
                        own
                    }
                };
                Some(std::mem::replace(r, own))
            }
            wire::HostOp::SetMarkers { markers } => {
                markers.retain_mut(|marker| {
                    let Ok(r) = resolve_ref(&marker.r#ref, &suffix) else {
                        return false;
                    };
                    marker.r#ref = r;
                    true
                });
                None
            }
            wire::HostOp::Click { r#ref }
            | wire::HostOp::IsVisible { r#ref }
            | wire::HostOp::Describe { r#ref }
            | wire::HostOp::Inspect {
                target: wire::Target::Ref(r#ref),
                ..
            }
            | wire::HostOp::Type { r#ref, .. }
            | wire::HostOp::Fill { r#ref, .. }
            | wire::HostOp::BindLogin { r#ref }
            | wire::HostOp::SelectOption { r#ref, .. }
            | wire::HostOp::UploadChunk { r#ref, .. }
            | wire::HostOp::Upload { r#ref, .. }
            | wire::HostOp::Place { r#ref, .. }
            | wire::HostOp::Press {
                r#ref: Some(r#ref), ..
            }
            | wire::HostOp::Paste {
                r#ref: Some(r#ref), ..
            }
            | wire::HostOp::Snapshot {
                root: Some(r#ref), ..
            }
            | wire::HostOp::Screenshot {
                area: wire::Area::Element(r#ref),
            } => {
                let own = resolve_ref(r#ref, &suffix).map_err(|e| unrun(e, capability))?;
                Some(std::mem::replace(r#ref, own))
            }
            _ => None,
        };
        // The page the caller's refs belong to is the one the service last
        // saw; the host refuses to act on another.
        let uses_refs = reference.is_some()
            || matches!(&op, wire::HostOp::SetMarkers { markers } if !markers.is_empty())
            || matches!(&op, wire::HostOp::SetOverlay { .. })
            // A mouse event goes to the page the points were placed in; only
            // a release goes to whatever page is there, so a button never
            // stays down.
            || matches!(&op, wire::HostOp::Mouse { event }
                if !matches!(event, wire::MouseEvent::Up { .. }));
        let revision = (host_revision > 0 && uses_refs).then_some(host_revision);
        // A gesture's press and moves go to the document its points were
        // placed in, even when a newer one was reported since.
        let revision = match &op {
            wire::HostOp::Mouse { event } if !matches!(event, wire::MouseEvent::Up { .. }) => {
                match gesture_document {
                    Some((document_epoch, _)) if document_epoch != epoch => {
                        return Err(pointer::reattached());
                    }
                    Some((_, document_revision)) if document_revision > 0 => {
                        Some(document_revision)
                    }
                    _ => revision,
                }
            }
            _ => revision,
        };
        st.next_call += 1;
        let id = st.next_call;
        let claim = Claim::of(&op);
        let opens = matches!(op, wire::HostOp::OpenTab { .. });
        let closes = matches!(op, wire::HostOp::CloseTab);
        let awaits_pick = matches!(op, wire::HostOp::PickStart { .. });
        let releases_pointer = matches!(
            op,
            wire::HostOp::ReleasePointer
                | wire::HostOp::Mouse {
                    event: wire::MouseEvent::Up { .. }
                }
        );
        let releases_keys = matches!(op, wire::HostOp::ReleaseKeys);
        let must_send = matches!(op, wire::HostOp::ClearOverlay { .. });
        let call = OutgoingCall {
            id,
            tab: tab.0.clone(),
            revision,
            grant: clast_browser_engine::acting_grant(),
            call: op,
            expires: Instant::now() + self.timing.deadline,
            claim: claim.clone(),
            shared: self.clone(),
            generation,
        };
        let (tx, answer) = oneshot::channel();
        st.pending.insert(
            id,
            Pending {
                generation,
                ref_epoch: epoch,
                tab: tab.clone(),
                waiter: Waiter::Caller(tx),
                claim: claim.clone(),
                opens,
                closes,
                awaits_pick,
                releases_pointer,
                releases_keys,
                dialogs_opened,
                outgoing: Some(call),
            },
        );
        if calls.send(id).is_err() {
            st.pending.remove(&id);
            return Err(unavailable("the host connection is closing"));
        }
        Ok(Queued {
            answer,
            generation,
            id,
            claim,
            mutates,
            must_send,
            tab: tab.clone(),
            reference,
            capability,
        })
    }
}

impl HostedContext {
    /// Tells the host that `grant` ended ([`wire::HostOp::GrantEnded`]). One
    /// that attaches later never drew anything for it.
    pub fn grant_ended(&self, grant: String) {
        let mut st = self.shared.lock();
        if st.host.as_ref().is_some_and(|host| host.grant_ended) {
            let op = wire::HostOp::GrantEnded { grant };
            let _ = (self.shared).enqueue_tabless(&mut st, op, Waiter::Cleanup);
        }
    }

    /// Waits for the answer to a queued call. A change that left for the host
    /// and got no answer is [`EngineError::OutcomeUnknown`], as is a clear
    /// that will still be sent. A read or a call taken back is
    /// [`EngineError::HostUnavailable`].
    /// `opens` is the tab the call opens, if it does.
    async fn wait(&self, queued: Queued, opens: Option<TabId>) -> Result<Answer> {
        let Queued {
            answer,
            generation,
            id,
            claim,
            mutates,
            must_send,
            tab,
            reference,
            capability,
        } = queued;
        let opening = opens.is_some();
        let mut forget = Forget {
            shared: &self.shared,
            id,
            claim: claim.clone(),
            must_send,
            opens,
            keep: None,
        };
        let lost = |why: &str, will_send: bool| {
            // Taken back if it had not left; whatever left may have run.
            if !must_send {
                claim.cancel();
            }
            // The writer may not have come to it since the tab was taken.
            if !claim.written()
                && let Err(refused) = claim.may_start()
            {
                return (false, refused);
            }
            if mutates && (claim.written() || will_send) {
                (
                    true,
                    EngineError::OutcomeUnknown(format!("{why}; the call may have run")),
                )
            } else {
                (false, unavailable(why))
            }
        };
        let (keep, result) = match tokio::time::timeout(self.shared.timing.deadline, answer).await {
            Ok(Ok((revision, epoch, wire::HostOutcome::Result(result), _))) => (
                true,
                Ok(Answer {
                    revision,
                    epoch,
                    result,
                }),
            ),
            // A host that says the outcome is unknown may have opened the view.
            Ok(Ok((_, _, wire::HostOutcome::Error(e), dialog))) => {
                // A host's open that ended in a dialog opened the tab.
                let keep = e.code == wire::ErrorCode::OutcomeUnknown
                    || (opening && e.code == wire::ErrorCode::DialogOpen);
                let error = dialog
                    .unwrap_or_else(|| host_error(e, &tab.0, reference.as_deref(), capability));
                (keep, Err(error))
            }
            Ok(Err(_)) => {
                let (keep, e) = lost("the host disconnected", false);
                (keep, Err(e))
            }
            Err(_) => {
                self.drop_if_silent(generation);
                let (keep, e) = lost("the host did not answer in time", must_send);
                (keep, Err(e))
            }
        };
        // An unknown outcome keeps the tab a call opened: the view may exist,
        // and a host that attaches later opens it.
        forget.keep = Some(keep);
        result
    }

    async fn call(&self, tab: &TabId, op: wire::HostOp) -> Result<Answer> {
        if starts(&op) {
            clast_browser_engine::may_start()?;
        }
        let queued = self.enqueue(&mut self.shared.lock(), tab, op)?;
        self.wait(queued, None).await
    }

    /// A host that missed a deadline and then says nothing for the grace
    /// period counts as gone: its connection is closed.
    fn drop_if_silent(&self, generation: u64) {
        tokio::spawn(silent_host(self.shared.clone(), generation));
    }

    async fn snapshot_of(
        &self,
        tab: &TabId,
        root: Option<String>,
        show_revealed_passwords: Option<bool>,
    ) -> Result<PageSnapshot> {
        // Checked again in `enqueue` against the host the call goes to.
        if root.is_some()
            && !self
                .shared
                .lock()
                .host
                .as_ref()
                .is_some_and(|host| host.capabilities.contains(&Capability::SnapshotRoot))
        {
            return Err(EngineError::Unsupported(Capability::SnapshotRoot));
        }
        let answer = self
            .page_call(
                tab,
                wire::HostOp::Snapshot {
                    root,
                    show_revealed_passwords,
                },
            )
            .await?;
        match answer.result {
            wire::HostResult::Snapshot { url, content, held } => Ok(PageSnapshot {
                held: held.map(|held| HeldByApp {
                    token: held.token,
                    url: held.url,
                }),
                url,
                text: scope_snapshot(&content, &ref_suffix(answer.epoch, answer.revision)),
                revision: answer.revision,
            }),
            other => Err(unexpected(&other)),
        }
    }

    /// For a call that needs the page: wakes a sleeping view, and reports a
    /// tab a reattached host loaded again as reloaded.
    async fn page_call(&self, tab: &TabId, op: wire::HostOp) -> Result<Answer> {
        // One wake at a time: a call that waited behind another's wake finds
        // the view awake and does not reload it again.
        let wake_turn = if self.shared.lock().tab(tab)?.asleep {
            Some(self.waking.lock().await)
        } else {
            None
        };
        if wake_turn.is_some() && self.shared.lock().tab(tab)?.asleep {
            let unopened = {
                let mut st = self.shared.lock();
                let t = st.tab(tab)?;
                t.unopened.then(|| t.url.clone())
            };
            if let Some(url) = unopened {
                // A navigation opens its own page instead of the lost one.
                let (url, opens) = match &op {
                    wire::HostOp::Navigate { url } => (url.clone(), true),
                    _ => (url, false),
                };
                let open = wire::HostOp::OpenTab { url: Some(url) };
                // The answer marks the tab as opened.
                let opened = self.call(tab, open).await?;
                if opens {
                    self.shared.lock().tab(tab)?.reload_owed = false;
                    return Ok(opened);
                }
            } else {
                let woke = self.call(tab, wire::HostOp::Wake).await?;
                if let wire::HostResult::Reloaded { url } = woke.result {
                    clast_browser_engine::report_reload(url);
                }
                self.shared.lock().tab(tab)?.asleep = false;
            }
        }
        self.reported_call(tab, op).await
    }

    /// Reports a tab a reattached host loaded again as reloaded, then sends
    /// the call.
    async fn reported_call(&self, tab: &TabId, op: wire::HostOp) -> Result<Answer> {
        let reload = {
            let mut st = self.shared.lock();
            let t = st.tab(tab)?;
            std::mem::take(&mut t.reload_owed).then(|| t.url.clone())
        };
        if let Some(url) = reload {
            clast_browser_engine::report_reload(url);
        }
        self.call(tab, op).await
    }

    /// Fails with `unsupported` when the live host did not declare
    /// `capability`, before a sleeping view is woken for nothing. Without a
    /// host the call goes on, to answer `host_unavailable`.
    fn lacks(&self, capability: Capability) -> Result<()> {
        let st = self.shared.lock();
        match &st.host {
            Some(host) if !host.capabilities.contains(&capability) => {
                Err(EngineError::Unsupported(capability))
            }
            _ => Ok(()),
        }
    }

    fn require_host_capability(&self, capability: Capability) -> Result<()> {
        let state = self.shared.lock();
        match &state.host {
            Some(host) if host.capabilities.contains(&capability) => Ok(()),
            _ => Err(EngineError::Unsupported(capability)),
        }
    }

    /// For input: a host that shows tabs (`select_tab`) needs the view on
    /// screen, and a sleeping view is not, so the call fails instead of
    /// waking it, and never takes the waking path: a view that falls asleep
    /// after this check gets the input and refuses it itself. Other hosts
    /// wake it as for any page call.
    async fn input_call(&self, tab: &TabId, op: wire::HostOp) -> Result<Answer> {
        let shows = {
            let mut st = self.shared.lock();
            let shows = st
                .host
                .as_ref()
                .is_some_and(|host| host.capabilities.contains(&Capability::SelectTab));
            if shows && st.tab(tab)?.asleep {
                return Err(EngineError::ViewNotMounted(tab.0.clone()));
            }
            shows
        };
        if shows {
            self.reported_call(tab, op).await
        } else {
            self.page_call(tab, op).await
        }
    }

    async fn drive_call(
        &self,
        tab: &TabId,
        input: &DriveInput,
        mut press: Press,
        popups: bool,
        undo: bool,
    ) -> Result<Driven> {
        let mut input = drive::wire_input(input);
        let declares = |capability| {
            let st = self.shared.lock();
            st.host
                .as_ref()
                .is_some_and(|host| host.capabilities.contains(&capability))
        };
        if let wire::DriveInput::Click { extend, .. } = &mut input {
            *extend &= declares(Capability::PickExtend);
        }
        if press != Press::default() && !declares(Capability::DrivePress) {
            if press.middle {
                return Err(EngineError::Unsupported(Capability::DrivePress));
            }
            press = Press::default();
        }
        let op = wire::HostOp::Drive {
            input,
            popups,
            undo,
            press: wire::Press {
                middle: press.middle,
                platform: press.platform,
                shift: press.shift,
                key: press.key,
            },
        };
        match self.page_call(tab, op).await?.result {
            wire::HostResult::Done => Ok(Driven::Done),
            wire::HostResult::Text { text } => Ok(Driven::Text(text)),
            wire::HostResult::Popup { popup } => Ok(Driven::Popup(drive::engine_popup(popup))),
            other => Err(unexpected(&other)),
        }
    }

    async fn done(&self, tab: &TabId, op: wire::HostOp) -> Result<()> {
        self.call(tab, op).await.map(|_| ())
    }

    /// Queues cleanup after a failed or cancelled call, ahead of later
    /// input. On host loss, reattachment queues its own pointer release.
    /// A page blocked by a dialog would not see the button go up, so that
    /// release waits for the dialog to go ([`Shared::dialog_gone`]).
    fn release_soon(&self, tab: &TabId, up: wire::HostOp) {
        let mut st = self.shared.lock();
        if matches!(up, wire::HostOp::ReleasePointer)
            && let Ok(t) = st.tab(tab)
            && t.dialog.is_some()
        {
            t.release_owed = true;
            return;
        }
        // Its answer goes nowhere; the host's reply clears the call.
        let _ = self.enqueue(&mut st, tab, up);
    }
}

/// `enqueue` names the dialog.
fn answer_op(accept: bool, text: Option<&str>) -> wire::HostOp {
    wire::HostOp::AnswerDialog {
        accept,
        text: text.map(str::to_owned),
        dialog: None,
    }
}

/// A call in the host's queue and what its caller needs to wait for it.
struct Queued {
    answer: oneshot::Receiver<Answered>,
    generation: u64,
    id: u64,
    claim: Claim,
    mutates: bool,
    must_send: bool,
    tab: TabId,
    reference: Option<String>,
    /// What the call needs, named when the host answers `unsupported`.
    capability: Capability,
}

/// Releases a call when its caller stops waiting. Overlay cleanup stays
/// queued for the host. An abandoned open loses its tab, but one that may
/// have run only at a host that can close it ([`Shared::close_unheard`]). A
/// reattach sees both the call and tab changes under one lock.
struct Forget<'a> {
    shared: &'a Arc<Shared>,
    id: u64,
    claim: Claim,
    must_send: bool,
    /// The tab the call opens for its caller.
    opens: Option<TabId>,
    /// Whether the opened tab stays; unset while the caller is still waiting,
    /// so it tells a caller that was dropped from one that got an answer.
    keep: Option<bool>,
}

impl Drop for Forget<'_> {
    fn drop(&mut self) {
        // Cancelled under the lock: a host dropping meanwhile sees either the
        // whole cleanup or none of it.
        let mut st = self.shared.lock();
        if self.must_send {
            if let Some(pending) = st.pending.get_mut(&self.id)
                && pending.outgoing.is_some()
            {
                pending.waiter = Waiter::Cleanup;
                return;
            }
        } else {
            self.claim.cancel();
        }
        // A tab that the host was told to close goes with its answer.
        let closes = |p: &Pending| p.closes && p.claim.written();
        if st.pending.get(&self.id).is_some_and(closes)
            && let Ok(runtime) = tokio::runtime::Handle::try_current()
        {
            runtime.spawn(forget_late(self.shared.clone(), self.id));
            return;
        }
        let unanswered = st.pending.remove(&self.id);
        let Some(tab) = &self.opens else {
            // The tab has no view yet, and the next call opens another one.
            if let Some(reopen) = unanswered.filter(|p| p.opens && p.claim.written()) {
                self.shared.close_unheard(&mut st, &reopen.tab);
            }
            return;
        };
        let keep = self
            .keep
            .unwrap_or_else(|| self.claim.written() && !self.shared.close_unheard(&mut st, tab));
        if !keep {
            self.shared.remove_tab(&mut st, tab, CloseReason::Unknown);
        }
    }
}

/// Forgets call `id`, whose caller gave up, if the host never answers it.
async fn forget_late(shared: Arc<Shared>, id: u64) {
    tokio::time::sleep(shared.timing.deadline).await;
    shared.lock().pending.remove(&id);
}

/// After a missed deadline: the host gets the grace period to say anything,
/// and counts as gone if it does not.
async fn silent_host(shared: Arc<Shared>, generation: u64) {
    let missed = Instant::now();
    tokio::time::sleep(shared.timing.grace).await;
    let mut st = shared.lock();
    let silent = st
        .host
        .as_ref()
        .is_some_and(|h| h.generation == generation && h.heard < missed);
    if silent {
        shared.drop_host(&mut st, generation);
    }
}

fn as_read(text: &ShownText) -> String {
    text.text().to_owned()
}

/// `text` where the app cannot say what of it to hide: only the site of an
/// address, also of one without a scheme, as a browser names a page that has no
/// title.
fn unread(text: &ShownText) -> String {
    let ShownText::Address(url) = text else {
        return SECRET_MARK.to_owned();
    };
    if url == "about:blank" {
        return url.clone();
    }
    // Only a scheme goes before it: a `data:` address can have one inside.
    let scheme = |at: &usize| {
        url[..*at]
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-')
    };
    let start = url.find("://").filter(scheme).map_or(0, |at| at + 3);
    let end = url[start..].find(['/', '?', '#']);
    let end = end.map_or(url.len(), |at| start + at);
    let login = url[start..end]
        .rfind('@')
        .map_or(start, |at| start + at + 1);
    // One such as `data:` has no site, only a port can follow a `:`.
    let port = |(_, port): (&str, &str)| port.bytes().all(|b| b.is_ascii_digit());
    if start == 0 && !url[..end].split_once(':').is_none_or(port) {
        return SECRET_MARK.to_owned();
    }
    let site = format!("{}{}", &url[..start], &url[login..end]);
    match &url[end..] {
        path @ ("" | "/") => format!("{site}{path}"),
        _ => format!("{site}/{SECRET_MARK}"),
    }
}

/// The dialog the host reported, opened in the document at `url`.
fn dialog_of(d: wire::HostDialog, url: &str) -> Dialog {
    Dialog {
        // The frame that opened it, which a host may name, not always the tab.
        url: d.url.unwrap_or_else(|| url.to_owned()),
        kind: match d.kind {
            wire::DialogKind::Alert => DialogKind::Alert,
            wire::DialogKind::Confirm => DialogKind::Confirm,
            wire::DialogKind::Prompt => DialogKind::Prompt,
            wire::DialogKind::BeforeUnload => DialogKind::BeforeUnload,
        },
        message: d.message,
        default_prompt: d.default_prompt,
    }
}

fn unavailable(why: &str) -> EngineError {
    EngineError::HostUnavailable(why.to_owned())
}

/// The capability a host call needs.
fn needed(op: &wire::HostOp) -> Capability {
    use wire::HostOp as O;
    match op {
        O::OpenTab { .. } | O::CloseTab | O::Wake | O::HideHeld { .. } => Capability::Open,
        O::Navigate { .. } => Capability::Navigate,
        O::SetViewport { .. } => Capability::SetViewport,
        O::Back | O::Forward | O::Reload | O::Stop => Capability::History,
        O::Snapshot { root: None, .. } => Capability::Snapshot,
        O::Snapshot { root: Some(_), .. } => Capability::SnapshotRoot,
        O::Click { .. } | O::Type { .. } => Capability::Input,
        O::Press { .. } => Capability::Press,
        O::KeyDown { .. } | O::KeyUp { .. } | O::ReleaseKeys => Capability::KeyHold,
        O::Fill { .. } => Capability::Fill,
        O::BindLogin { .. } | O::FillLogin { .. } => Capability::FillLogin,
        O::SelectOption { .. } => Capability::SelectOption,
        O::Paste { .. } => Capability::Paste,
        O::UploadChunk { .. } | O::Upload { .. } | O::UploadDiscard { .. } => Capability::Upload,
        O::AnswerDialog { .. } => Capability::Dialogs,
        O::Screenshot { .. } => Capability::Screenshot,
        O::Console => Capability::Console,
        O::Network => Capability::Network,
        O::RequestDetails { .. } => Capability::RequestDetails,
        O::ResponseBody { .. } => Capability::ResponseBody,
        O::TrafficPoint | O::TrafficSince { .. } | O::BriefTraffic => Capability::Traffic,
        O::PickStart { .. } | O::PickCancel => Capability::Pick,
        O::SetMarkers { .. } => Capability::Markers,
        O::SetOverlay { .. } | O::ClearOverlay { .. } => Capability::Overlay,
        O::FindAnchor { .. } => Capability::Anchor,
        O::LookupAnchor { .. } => Capability::AnchorLookup,
        O::Locate { .. } | O::IsVisible { .. } => Capability::Locate,
        O::Describe { .. } => Capability::Describe,
        O::Inspect { .. } => Capability::Inspect,
        O::SelectTab => Capability::SelectTab,
        O::Place { .. } | O::Mouse { .. } | O::ReleasePointer | O::GrantEnded { .. } => {
            Capability::Pointer
        }
        O::CopyCookies { .. } | O::DeleteCookies { .. } => Capability::SiteCookies,
        O::Drive { .. } | O::Viewport => Capability::Drive,
        O::AppsAttached { .. } | O::AnswerAppRequest { .. } => Capability::Downloads,
    }
}

/// `e`, for a call the host did not run. One of these calls is a whole
/// input; a pointer gesture is several, and knows itself which came first.
fn unrun(e: EngineError, capability: Capability) -> EngineError {
    match capability {
        Capability::Input
        | Capability::Press
        | Capability::KeyHold
        | Capability::Fill
        | Capability::SelectOption
        | Capability::Paste
        | Capability::Drive
        | Capability::Upload => e.before_input(),
        _ => e,
    }
}

/// A host's failure as the engine error the service maps back to the same
/// code. `subject` is the ref or tab the call named; `capability` is what
/// the call needed, for a host that cannot do it.
fn host_error(
    e: wire::ErrorBody,
    tab: &str,
    reference: Option<&str>,
    capability: Capability,
) -> EngineError {
    use wire::ErrorCode as C;
    let subject = reference.unwrap_or(tab).to_owned();
    match e.code {
        // The host declared screenshots, so it refused this one.
        C::Unsupported if capability == Capability::Screenshot => {
            let why = e.message.strip_prefix("cannot take this screenshot: ");
            EngineError::CannotCapture(match why.unwrap_or(&e.message) {
                // An older host gives no reason.
                "this engine does not support Screenshot" => {
                    "the area does not fit inside the view, or the page is zoomed".into()
                }
                why => why.to_owned(),
            })
        }
        C::Unsupported => EngineError::Unsupported(capability),
        C::UnknownTab => EngineError::UnknownTab(tab.to_owned()),
        C::StaleRef => EngineError::StaleRef(subject),
        C::UnknownRef => EngineError::UnknownRef(subject),
        C::NotInteractable => EngineError::NotInteractable(subject, e.message),
        C::NavigationFailed => {
            // The host's text has the prefix that this error adds.
            let why = e.message.strip_prefix("navigation failed: ");
            EngineError::NavigationFailed(why.unwrap_or(&e.message).to_owned())
        }
        C::Timeout => EngineError::Timeout(e.message),
        C::Busy => EngineError::Busy(e.message),
        C::UnderHumanControl => EngineError::UnderHumanControl(e.message),
        C::UnknownRequest => EngineError::UnknownRequest(e.message),
        C::UnknownCursor => EngineError::UnknownCursor,
        C::StaleRevision if reference.is_some() => {
            unrun(EngineError::StaleRef(subject), capability)
        }
        C::StaleRevision => EngineError::StaleRevision(e.message),
        // Only a selector the page could not parse; the service answers its
        // client with the same code.
        C::BadRequest => EngineError::InvalidSelector(e.message),
        C::HostUnavailable => EngineError::HostUnavailable(e.message),
        C::OutcomeUnknown => EngineError::OutcomeUnknown(e.message),
        C::BrowserCrashed => EngineError::Crashed(e.message),
        C::PageCrashed => EngineError::PageCrashed,
        C::ViewNotMounted => EngineError::ViewNotMounted(tab.to_owned()),
        C::NoDialog => EngineError::NoDialog(tab.to_owned()),
        C::Interrupted => EngineError::Interrupted(e.message),
        C::OutsideBox => EngineError::PointRefused(subject, Refusal::OutsideBox, e.message),
        C::Covered => EngineError::PointRefused(subject, Refusal::Covered, e.message),
        C::Transformed => EngineError::PointRefused(subject, Refusal::Transformed, e.message),
        C::InFrame => EngineError::PointRefused(subject, Refusal::InFrame, e.message),
        C::GeometryChanged => {
            EngineError::PointRefused(subject, Refusal::GeometryChanged, e.message)
        }
        // An older host's message has the prefix already.
        _ => {
            let message = e.message.strip_prefix("engine: ").unwrap_or(&e.message);
            EngineError::Engine(message.to_owned())
        }
    }
}

/// The host's end of a workspace: calls to send it, its replies and events
/// to hand back. Dropping it is the host's loss.
pub struct HostSession {
    shared: Arc<Shared>,
    generation: u64,
    queue: Option<Queue>,
    gone: Arc<Notify>,
    /// Asks the workspace's apps for its pages ([`HostSession::ask_apps`]).
    files: OnceLock<files::Files>,
}

/// The ids of the calls to write.
struct Queue {
    ids: mpsc::UnboundedReceiver<u64>,
    /// Those that came, in order, until each is written.
    waiting: VecDeque<u64>,
    /// [`Host::answered`].
    answered: Arc<Notify>,
}

/// How often the calls that wait to be written are checked for a takeover.
const START_CHECK: Duration = Duration::from_millis(100);

/// The calls for a host, apart from its replies and events: a connection
/// reads one and writes the other at the same time, so neither waits on the
/// other.
pub struct HostCalls {
    queue: Queue,
    shared: Arc<Shared>,
    generation: u64,
}

impl HostCalls {
    /// See [`HostSession::next_call`].
    pub async fn next_call(&mut self) -> Option<OutgoingCall> {
        next_live(&mut self.queue, &self.shared, self.generation).await
    }
}

/// The next call still worth writing, including overlay cleanup past its deadline.
async fn next_live(queue: &mut Queue, shared: &Shared, generation: u64) -> Option<OutgoingCall> {
    loop {
        cookies::first_delete_done(shared, generation).await;
        for id in &queue.waiting {
            shared.refuse_if_stopped(*id);
        }
        while let Some(call) = shared.take_due(&mut queue.waiting, generation) {
            if !call.claim.cancelled() && call.remaining().is_some() {
                return Some(call);
            }
            call.skip();
        }
        tokio::select! {
            id = queue.ids.recv() => queue.waiting.push_back(id?),
            () = queue.answered.notified() => {}
            () = tokio::time::sleep(START_CHECK), if !queue.waiting.is_empty() => {}
        }
    }
}

impl Shared {
    /// Answers call `id`, which is not written yet, if a takeover stopped it.
    fn refuse_if_stopped(&self, id: u64) {
        let claim = self.lock().pending.get(&id).map(|p| p.claim.clone());
        let Some(Err(refused)) = claim.map(|claim| claim.may_start()) else {
            return;
        };
        let stopped = self.lock().pending.remove(&id);
        if let Some(p) = stopped
            && p.claim.cancel()
            && let Waiter::Caller(tx) = p.waiter
        {
            let error = wire::ErrorBody {
                code: wire::ErrorCode::UnderHumanControl,
                message: refused.to_string(),
            };
            let outcome = wire::HostOutcome::Error(error);
            let _ = tx.send((0, p.ref_epoch, outcome, Some(refused)));
        }
    }

    /// Takes the first call in `waiting` that can be written now. The host
    /// cannot give back a call it was sent, so one that a takeover may still
    /// stop waits here until the host is done with the tab's earlier calls,
    /// and the tab's later calls wait behind it. The close of an open that was
    /// cut off, or that gives a tab its lost view, waits for nothing: it ends
    /// the call the others wait for. So does each close at a host that ends
    /// loads for it.
    fn take_due(&self, waiting: &mut VecDeque<u64>, generation: u64) -> Option<OutgoingCall> {
        let mut st = self.lock();
        let st = &mut *st;
        let host = st.host.as_ref().filter(|h| h.generation == generation)?;
        let mut busy: HashSet<&str> = HashSet::new();
        let mut due = None;
        waiting.retain(|id| {
            if due.is_some() {
                return true;
            }
            let pending = st.pending.get(id).filter(|p| p.generation == generation);
            let Some(call) = pending.and_then(|p| p.outgoing.as_ref()) else {
                return false;
            };
            let unopened = || (st.tabs.iter()).any(|(id, tab)| id.0 == call.tab && tab.unopened);
            let ends_open = matches!(call.call, wire::HostOp::CloseTab)
                && (host.close_ends_load
                    || pending.is_some_and(|p| matches!(p.waiter, Waiter::Cleanup))
                    || unopened());
            if let Some(running) = &host.running
                && !ends_open
                && (busy.contains(&*call.tab)
                    || call.claim.start.is_some() && running.values().any(|tab| *tab == call.tab))
            {
                busy.insert(&call.tab);
                return true;
            }
            due = Some(*id);
            false
        });
        let due = due?;
        let pending = st.pending.get_mut(&due)?;
        let call = pending.outgoing.take();
        if matches!(pending.waiter, Waiter::Cleanup) {
            st.pending.remove(&due);
        }
        call
    }
}

impl HostSession {
    /// Moves the calls out, for a task that only writes them. After this,
    /// [`HostSession::next_call`] has none.
    pub fn take_calls(&mut self) -> HostCalls {
        let closed = Queue {
            ids: mpsc::unbounded_channel().1,
            waiting: VecDeque::new(),
            answered: Arc::default(),
        };
        HostCalls {
            queue: self.queue.take().unwrap_or(closed),
            shared: self.shared.clone(),
            generation: self.generation,
        }
    }

    /// The next call for the host; `None` once the host counts as gone. A
    /// call whose caller gave up or whose time ran out is skipped, except
    /// overlay cleanup. The writer must [`OutgoingCall::begin`] it first.
    pub async fn next_call(&mut self) -> Option<OutgoingCall> {
        next_live(self.queue.as_mut()?, &self.shared, self.generation).await
    }

    /// Notified once the host counts as gone (it missed a deadline and then
    /// stayed silent), so its connection can end even while a write blocks.
    pub fn gone(&self) -> Arc<Notify> {
        self.gone.clone()
    }

    /// The host answered call `id` with the tab's `revision`. The revision
    /// is taken in before the caller wakes, so it is ordered before any
    /// later result.
    pub fn reply(&self, id: u64, revision: u64, outcome: wire::HostOutcome) {
        self.answer(id, revision, false, outcome);
    }

    /// [`Self::reply`], with the host's word that a dialog `refused` the
    /// call. Hosts from before it never say so.
    pub fn answer(&self, id: u64, revision: u64, refused: bool, outcome: wire::HostOutcome) {
        let mut st = self.shared.lock();
        let Some(h) = st.host.as_mut().filter(|h| h.generation == self.generation) else {
            return;
        };
        h.heard = Instant::now();
        if h.running.as_mut().is_some_and(|r| r.remove(&id).is_some()) {
            h.answered.notify_one();
        }
        let Some(p) = st
            .pending
            .get(&id)
            .filter(|p| p.generation == self.generation)
        else {
            return;
        };
        let tab = p.tab.clone();
        let p = st.pending.remove(&id).expect("just found");
        // Translated here, with the base of the host that answered: a later
        // reattach cannot change what this answer's revision means.
        let mut mapped = 0;
        if let Ok(t) = st.tab(&tab) {
            if p.releases_pointer
                && matches!(&outcome, wire::HostOutcome::Result(wire::HostResult::Done))
                && t.pointer_press.is_some_and(|press| press < id)
            {
                t.pointer_press = None;
            }
            if p.releases_keys
                && matches!(&outcome, wire::HostOutcome::Result(wire::HostResult::Done))
                && t.key_press.is_some_and(|press| press < id)
            {
                t.key_press = None;
            }
            if p.awaits_pick && matches!(outcome, wire::HostOutcome::Result(_)) {
                t.picking = true;
            }
            t.adopt(revision);
            mapped = if revision > 0 {
                t.base + revision
            } else {
                t.revision
            };
        }
        // `dialog_open` is the call's own dialog only if the host reported
        // one open while the call ran; a dialog that was open before it
        // refused the call, and so did one the host says did. Decided here,
        // under the lock, from the dialogs the host reported before this
        // answer.
        let dialog = match &outcome {
            wire::HostOutcome::Error(e) if e.code == wire::ErrorCode::DialogOpen => {
                st.tab(&tab).ok().and_then(|t| {
                    let newer = t.dialogs_opened > p.dialogs_opened;
                    let closed = t.latest_dialog.as_ref().filter(|_| newer);
                    let dialog = t.dialog.as_ref().or(closed)?.clone();
                    Some(if newer && !refused {
                        EngineError::DialogOpened(dialog)
                    } else {
                        EngineError::DialogOpen(dialog)
                    })
                })
            }
            _ => None,
        };
        // A kept tab the host could not open again has no view: it is tried
        // again instead of closed, whatever the host says of it meanwhile.
        // A dialog the page opened while loading is on a view.
        let (keeps, reopened) = (st.keeps_tabs, matches!(p.waiter, Waiter::Reopen));
        let retried = st.tab(&tab).is_ok_and(|t| {
            let viewed = match &outcome {
                wire::HostOutcome::Result(_) => true,
                wire::HostOutcome::Error(e) => match e.code {
                    wire::ErrorCode::DialogOpen => dialog.is_some(),
                    code => code == wire::ErrorCode::OutcomeUnknown,
                },
            };
            if viewed && p.opens && t.unopened {
                (t.asleep, t.unopened) = (false, false);
            } else if !viewed && reopened && keeps {
                (t.asleep, t.unopened) = (true, true);
            }
            t.unopened
        });
        // A tab the host cannot open, or says it does not have, is not a tab:
        // it closes, instead of staying listed to answer `unknown_tab`.
        // A caller's open that failed outright goes too, under this lock,
        // before a replacement host could be told to reopen it. So does a
        // tab the host closed.
        let missing = match (&p.waiter, &outcome) {
            (_, wire::HostOutcome::Error(_)) if retried && !p.closes => false,
            (_, wire::HostOutcome::Result(_)) => p.closes,
            // Any open, a caller's or a reopen: only an unknown outcome
            // keeps it, and a dialog the page opened while loading: the
            // view is there, with the dialog on it.
            (waiter, wire::HostOutcome::Error(e))
                if p.opens || matches!(waiter, Waiter::Reopen) =>
            {
                e.code != wire::ErrorCode::OutcomeUnknown && dialog.is_none()
            }
            (_, wire::HostOutcome::Error(e)) => e.code == wire::ErrorCode::UnknownTab,
        };
        if missing {
            let reason = if p.closes && matches!(outcome, wire::HostOutcome::Result(_)) {
                CloseReason::Client
            } else {
                CloseReason::Unknown
            };
            self.shared.remove_tab(&mut st, &tab, reason);
        }
        let closed = missing.then(|| tab.clone());
        // A host with no dialog open makes the one cached when the call was
        // queued stale. One the host reported after that is newer: it stays.
        if let wire::HostOutcome::Error(e) = &outcome
            && e.code == wire::ErrorCode::NoDialog
            && let Ok(t) = st.tab(&tab)
            && t.dialogs_opened == p.dialogs_opened
            && t.dialog.take().is_some()
        {
            // Sent under the lock, so events keep the order the state changed in.
            self.shared.emit(&tab, TabEventKind::DialogClosed);
            self.shared.dialog_gone(&mut st, &tab);
        }
        if let Waiter::Forget(keys) = &p.waiter {
            if matches!(outcome, wire::HostOutcome::Result(wire::HostResult::Done)) {
                st.doomed.retain(|key| !keys.contains(key));
            } else {
                // Its tabs would load with them.
                self.shared.drop_host(&mut st, self.generation);
            }
            self.shared.forgot.notify_waiters();
        }
        drop(st);
        if let (Some(tab), Some(files)) = (closed, self.files.get()) {
            files.document_gone(&tab);
        }
        if let Waiter::Caller(tx) = p.waiter {
            let _ = tx.send((mapped, p.ref_epoch, outcome, dialog));
        }
    }

    /// Something happened in `tab`'s view; unknown tabs are ignored.
    pub fn event(&self, tab: &str, event: wire::HostEvent) {
        use wire::HostEvent as H;
        let id = TabId(tab.to_owned());
        let mut st = self.shared.lock();
        // Only the live host's view of the world counts.
        let Some(h) = st.host.as_mut().filter(|h| h.generation == self.generation) else {
            return;
        };
        h.heard = Instant::now();
        if let H::AppRequested { .. } | H::AppRequestWithdrawn { .. } | H::FileActivity { .. } =
            event
        {
            let known = st.tab(&id).is_ok();
            drop(st);
            if let Some(files) = self.files.get() {
                files.event(id, known, event);
            }
            return;
        }
        if let H::Opened { opener } = event {
            // A tab the host opened unasked, under the id it chose.
            let ref_epoch = h.ref_epoch;
            let own_id = tab
                .strip_prefix('t')
                .is_some_and(|n| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()));
            // `@` ends a browser epoch in the service's ids: a host id with one
            // could not be addressed.
            if tab.is_empty()
                || tab.len() > 64
                || tab.contains('@')
                || own_id
                || st.tab(&id).is_ok()
            {
                return;
            }
            // Only a tab the service has can be named as the opener.
            let opener = opener.map(TabId).filter(|opener| st.tab(opener).is_ok());
            let mut new = Tab::new("about:blank", ref_epoch);
            new.opener = opener;
            st.tabs.push((id.clone(), new));
            self.shared.lifecycle.emit(&id, TabLifecycleEvent::Opened);
            self.shared.emit(&id, TabEventKind::Opened);
            return;
        }
        let Ok(t) = st.tab(&id) else { return };
        let completes_pick = matches!(&event, H::Picked { .. } | H::PickCancelled);
        let early_pick_result = completes_pick && !std::mem::take(&mut t.picking);
        let document_gone = matches!(&event, H::Committed { .. } | H::Closed | H::Crashed);
        let kind = match event {
            H::Committed {
                url,
                revision_hint,
                can_go_back,
                can_go_forward,
                initiator,
            } => {
                t.url = url.clone();
                t.shown = true;
                t.adopt(revision_hint);
                // A dialog cannot outlive its document.
                t.dialog = None;
                (t.opening, t.unfinished, t.crashed) = (false, false, false);
                t.can_go_back = can_go_back;
                t.can_go_forward = can_go_forward;
                let person = initiator == Some(wire::Initiator::Person);
                Some(TabEventKind::NavigationCommitted { url, person })
            }
            H::NavigationStarted { url } => {
                t.opening = true;
                Some(TabEventKind::NavigationStarted { url })
            }
            H::NavigationFailed { url } => {
                t.opening = false;
                Some(TabEventKind::NavigationFailed { url })
            }
            H::UrlChanged {
                url,
                can_go_back,
                can_go_forward,
            } => {
                t.url = url.clone();
                t.can_go_back = can_go_back.unwrap_or(t.can_go_back);
                t.can_go_forward = can_go_forward.unwrap_or(t.can_go_forward);
                Some(TabEventKind::UrlChanged { url })
            }
            H::Title { url, title } => {
                t.title = title.clone();
                t.shown = true;
                Some(TabEventKind::TitleChanged { url, title })
            }
            H::LoadState { state } => {
                t.unfinished = state != wire::LoadState::Complete;
                Some(TabEventKind::Load(match state {
                    wire::LoadState::Loading => LoadState::Loading,
                    wire::LoadState::Interactive => LoadState::Interactive,
                    wire::LoadState::Complete => LoadState::Complete,
                }))
            }
            H::View { state } => {
                t.asleep = state == wire::ViewState::Asleep;
                None
            }
            H::Opened { .. }
            | H::AppRequested { .. }
            | H::AppRequestWithdrawn { .. }
            | H::FileActivity { .. } => None,
            H::Closed => {
                self.shared.remove_tab(&mut st, &id, CloseReason::Person);
                None
            }
            H::Picked {
                r#ref,
                bounds: b,
                revision,
                anchor,
                extend,
                in_row,
            } => {
                let revision = t.base + revision;
                let r#ref = format!("{ref}{}", ref_suffix(t.ref_epoch, revision));
                let anchor = anchor.filter(|a| a.len() <= clast_browser_engine::MAX_ANCHOR);
                t.picked.record(revision, r#ref.clone(), anchor.clone());
                Some(TabEventKind::Picked {
                    r#ref,
                    bounds: Bounds {
                        x: b.x,
                        y: b.y,
                        width: b.width,
                        height: b.height,
                    },
                    revision,
                    anchor,
                    extend,
                    in_row,
                })
            }
            H::PickCancelled => Some(TabEventKind::PickCancelled),
            H::NoteAnchorLost => Some(TabEventKind::NoteAnchorLost),
            H::PopupRefused => Some(TabEventKind::PopupRefused),
            H::DialogOpened { dialog } => {
                t.latest_dialog_id = dialog.id;
                let dialog = dialog_of(dialog, &t.url);
                t.dialog = Some(dialog.clone());
                t.latest_dialog = Some(dialog.clone());
                t.dialogs_opened += 1;
                Some(TabEventKind::DialogOpened(dialog, None))
            }
            H::DialogClosed => t.dialog.take().map(|_| TabEventKind::DialogClosed),
            H::Crashed => {
                t.crashed = true;
                None
            }
        };
        if early_pick_result
            && let Some((_, start)) = st
                .pending
                .iter_mut()
                .filter(|(_, call)| call.tab == id && call.awaits_pick && call.claim.written())
                .min_by_key(|(call_id, _)| **call_id)
        {
            // A host can send the result before replying to its start. The
            // earliest written start for this tab already has its result.
            start.awaits_pick = false;
        }
        // Sent under the lock, so events keep the order the state changed in.
        if let Some(kind) = kind {
            self.shared.emit(&id, kind);
        }
        if st.tab(&id).is_ok_and(|t| t.dialog.is_none()) {
            self.shared.dialog_gone(&mut st, &id);
        }
        drop(st);
        if let Some(files) = self.files.get().filter(|_| document_gone) {
            files.document_gone(&id);
        }
    }
}

impl Drop for HostSession {
    fn drop(&mut self) {
        // Before another host can take its place.
        drop(self.files.take());
        let mut st = self.shared.lock();
        self.shared.drop_host(&mut st, self.generation);
    }
}

impl Context for HostedContext {
    fn observe_tabs(&self, observer: TabObserver) {
        self.shared.lifecycle.observe(observer);
    }

    async fn open_tab(&self, url: Option<&str>) -> Result<TabId> {
        let open = wire::HostOp::OpenTab {
            url: url.map(str::to_owned),
        };
        // Registered and queued under one lock: a reattach cannot slip in
        // between and open the tab a second time.
        let (id, queued) = {
            let mut st = self.shared.lock();
            let Some(ref_epoch) = st.host.as_ref().map(|host| host.ref_epoch) else {
                return Err(unavailable("no host is connected to this workspace"));
            };
            st.next_tab += 1;
            let id = TabId(format!("t{}", st.next_tab));
            let tab = Tab::new(url.unwrap_or("about:blank"), ref_epoch);
            st.tabs.push((id.clone(), tab));
            let queued = match self.enqueue(&mut st, &id, open) {
                Ok(q) => q,
                Err(e) => {
                    st.tabs.pop();
                    return Err(e);
                }
            };
            // Known before the host can say anything about it.
            self.shared.lifecycle.emit(&id, TabLifecycleEvent::Opened);
            self.shared.emit(&id, TabEventKind::Opened);
            (id, queued)
        };
        // Taken back, with its call, when the open did not happen, also if
        // this future is dropped first.
        match self.wait(queued, Some(id.clone())).await {
            // The page opened a dialog while it loaded: the tab is open.
            Ok(_) | Err(EngineError::DialogOpened(_) | EngineError::DialogOpen(_)) => Ok(id),
            // The caller never got its id. In Chromium's words.
            Err(EngineError::UnknownTab(_)) => {
                Err(EngineError::Engine("the tab closed during the load".into()))
            }
            Err(e) => Err(e),
        }
    }

    async fn tab_info(&self, tab: &TabId) -> Result<TabInfo> {
        Ok(self.shared.lock().tab(tab)?.info())
    }

    async fn list_tabs(&self) -> Result<Vec<(TabId, TabInfo)>> {
        let st = self.shared.lock();
        Ok(st
            .tabs
            .iter()
            .map(|(id, t)| (id.clone(), t.info()))
            .collect())
    }

    async fn close_tab(&self, tab: &TabId) -> Result<()> {
        clast_browser_engine::may_start()?;
        {
            // The host has no view of it to close, unless it is opening one.
            let mut st = self.shared.lock();
            let opening = |p: &Pending| p.opens && p.tab == *tab && p.claim.written();
            if st.tab(tab)?.unopened && !st.pending.values().any(opening) {
                self.shared.remove_tab(&mut st, tab, CloseReason::Client);
                return Ok(());
            }
        }
        // The answer removes the tab under the reply's lock, before another
        // host could attach and be told to reopen it.
        self.done(tab, wire::HostOp::CloseTab).await
    }

    async fn navigate(&self, tab: &TabId, url: &str) -> Result<()> {
        let op = wire::HostOp::Navigate {
            url: url.to_owned(),
        };
        self.page_call(tab, op).await.map(|_| ())
    }

    async fn set_viewport(&self, tab: &TabId, viewport: Option<wire::Viewport>) -> Result<()> {
        self.lacks(Capability::SetViewport)?;
        clast_browser_engine::may_start()?;
        self.page_call(tab, wire::HostOp::SetViewport { viewport })
            .await
            .map(drop)
    }

    async fn back(&self, tab: &TabId) -> Result<()> {
        self.done(tab, wire::HostOp::Back).await
    }

    async fn forward(&self, tab: &TabId) -> Result<()> {
        self.done(tab, wire::HostOp::Forward).await
    }

    async fn reload(&self, tab: &TabId) -> Result<()> {
        self.page_call(tab, wire::HostOp::Reload).await.map(|_| ())
    }

    async fn stop(&self, tab: &TabId) -> Result<()> {
        self.done(tab, wire::HostOp::Stop).await
    }

    async fn forget_refs(&self, tab: &TabId) -> Result<()> {
        let mut st = self.shared.lock();
        let epoch = st.next_ref_epoch;
        let tab = st.tab(tab)?;
        tab.ref_epoch = epoch;
        tab.picked.clear();
        st.next_ref_epoch += 1;
        Ok(())
    }

    async fn snapshot(&self, tab: &TabId) -> Result<PageSnapshot> {
        self.snapshot_of(tab, None, None).await
    }

    async fn snapshot_root(&self, tab: &TabId, r: &str) -> Result<PageSnapshot> {
        self.snapshot_of(tab, Some(r.to_owned()), None).await
    }

    async fn snapshot_with_revealed_passwords(
        &self,
        tab: &TabId,
        root: Option<&str>,
    ) -> Result<PageSnapshot> {
        self.snapshot_of(tab, root.map(str::to_owned), Some(true))
            .await
    }

    async fn locate(&self, tab: &TabId, selector: &str) -> Result<Option<Located>> {
        self.lacks(Capability::Locate)?;
        let op = wire::HostOp::Locate {
            selector: selector.to_owned(),
        };
        // As on Chromium, a page that changed mid-lookup is an engine
        // error saying "navigated", which a workflow wait treats as "not
        // yet".
        let answer = match self.page_call(tab, op).await {
            Err(EngineError::InvalidSelector(_)) => {
                return Err(EngineError::InvalidSelector(selector.to_owned()));
            }
            Err(EngineError::StaleRevision(_)) => {
                return Err(EngineError::Engine(
                    "page navigated while locating; retry".into(),
                ));
            }
            answer => answer?,
        };
        match answer.result {
            wire::HostResult::Found { r#ref, more } => Ok(r#ref.map(|r| Located {
                r#ref: format!("{r}{}", ref_suffix(answer.epoch, answer.revision)),
                more,
            })),
            other => Err(unexpected(&other)),
        }
    }

    async fn is_visible(&self, tab: &TabId, r: &str) -> Result<bool> {
        self.lacks(Capability::Locate)?;
        let op = wire::HostOp::IsVisible {
            r#ref: r.to_owned(),
        };
        match self.page_call(tab, op).await?.result {
            wire::HostResult::Visible { visible } => Ok(visible),
            other => Err(unexpected(&other)),
        }
    }

    /// Never wakes a sleeping view: describing is optional, and the input
    /// it precedes decides for itself whether to wake ([`Self::input_call`]).
    async fn describe(&self, tab: &TabId, r: &str) -> Result<Described> {
        self.lacks(Capability::Describe)?;
        if self.shared.lock().tab(tab)?.asleep {
            return Err(EngineError::ViewNotMounted(tab.0.clone()));
        }
        let op = wire::HostOp::Describe {
            r#ref: r.to_owned(),
        };
        match self.reported_call(tab, op).await?.result {
            wire::HostResult::Described {
                label,
                text,
                test_id,
            } => Ok(Described {
                label,
                text,
                test_id,
            }),
            other => Err(unexpected(&other)),
        }
    }

    async fn inspect(
        &self,
        tab: &TabId,
        target: &InspectTarget,
        options: &InspectOptions,
    ) -> Result<Option<Inspected>> {
        self.lacks(Capability::Inspect)?;
        let op = wire::HostOp::Inspect {
            target: match target {
                InspectTarget::Ref(r) => wire::Target::Ref(r.clone()),
                InspectTarget::Selector(s) => wire::Target::Selector(s.clone()),
            },
            depth: options.depth,
            name: options.name.clone(),
        };
        let answer = match (self.page_call(tab, op).await, target) {
            (Err(EngineError::InvalidSelector(_)), InspectTarget::Selector(s)) => {
                return Err(EngineError::InvalidSelector(s.clone()));
            }
            (answer, _) => answer?,
        };
        match answer.result {
            wire::HostResult::Inspected { inspected } => inspected
                .map(|json| from_page_json(&json))
                .transpose()
                .map_err(|e| EngineError::Engine(format!("invalid inspect result: {e}"))),
            other => Err(unexpected(&other)),
        }
    }

    async fn click(&self, tab: &TabId, r: &str) -> Result<()> {
        let op = wire::HostOp::Click {
            r#ref: r.to_owned(),
        };
        self.input_call(tab, op).await.map(|_| ())
    }

    async fn type_text(&self, tab: &TabId, r: &str, text: &str) -> Result<()> {
        let op = wire::HostOp::Type {
            r#ref: r.to_owned(),
            text: text.to_owned(),
        };
        self.input_call(tab, op).await.map(|_| ())
    }

    async fn press(&self, tab: &TabId, r: Option<&str>, key: &Chord) -> Result<()> {
        self.lacks(Capability::Press)?;
        let op = wire::HostOp::Press {
            r#ref: r.map(str::to_owned),
            key: key.to_string(),
        };
        self.input_call(tab, op).await.map(|_| ())
    }

    async fn key_down(&self, tab: &TabId, key: &HeldKey) -> Result<()> {
        self.lacks(Capability::KeyHold)?;
        let name = key.name().to_owned();
        // A call that failed or was given up may still have left it down.
        let release = Release::new(self, tab, Cleanup::Key(name.clone()));
        self.input_call(tab, wire::HostOp::KeyDown { key: name })
            .await?;
        release.disarm();
        Ok(())
    }

    async fn key_up(&self, tab: &TabId, key: &HeldKey) -> Result<()> {
        self.lacks(Capability::KeyHold)?;
        let key = key.name().to_owned();
        self.input_call(tab, wire::HostOp::KeyUp { key })
            .await
            .map(|_| ())
    }

    async fn fill(&self, tab: &TabId, r: &str, text: &str) -> Result<String> {
        self.lacks(Capability::Fill)?;
        let op = wire::HostOp::Fill {
            r#ref: r.to_owned(),
            text: text.to_owned(),
        };
        match self.input_call(tab, op).await?.result {
            wire::HostResult::Filled { value } => Ok(value),
            other => Err(unexpected(&other)),
        }
    }

    async fn bind_login(&self, tab: &TabId, r: &str) -> Result<LoginBinding> {
        self.lacks(Capability::FillLogin)?;
        let op = wire::HostOp::BindLogin {
            r#ref: r.to_owned(),
        };
        match self.input_call(tab, op).await?.result {
            wire::HostResult::LoginBound {
                binding,
                origin,
                site,
                usernames,
                field,
            } => Ok(LoginBinding {
                binding,
                origin,
                site,
                usernames,
                field: match field {
                    wire::LoginField::Password => LoginField::Password,
                    wire::LoginField::Username => LoginField::Username,
                },
            }),
            other => Err(unexpected(&other)),
        }
    }

    async fn fill_login(&self, tab: &TabId, binding: &str, username: &str) -> Result<()> {
        self.lacks(Capability::FillLogin)?;
        let op = wire::HostOp::FillLogin {
            binding: binding.to_owned(),
            username: username.to_owned(),
        };
        self.input_call(tab, op).await.map(|_| ())
    }

    async fn select_option(&self, tab: &TabId, r: &str, option: &str) -> Result<SelectedOption> {
        self.lacks(Capability::SelectOption)?;
        let op = wire::HostOp::SelectOption {
            r#ref: r.to_owned(),
            option: option.to_owned(),
        };
        match self.input_call(tab, op).await?.result {
            wire::HostResult::Selected { value, label } => Ok(SelectedOption { value, label }),
            other => Err(unexpected(&other)),
        }
    }

    async fn paste(&self, tab: &TabId, r: Option<&str>, text: &str) -> Result<()> {
        self.lacks(Capability::Paste)?;
        let op = wire::HostOp::Paste {
            r#ref: r.map(str::to_owned),
            text: text.to_owned(),
        };
        self.input_call(tab, op).await.map(|_| ())
    }

    async fn upload(&self, tab: &TabId, r: &str, files: &[UploadFile]) -> Result<()> {
        /// Frees the host's chunks unless the commit succeeded, also when
        /// the caller goes away: then no commit follows either.
        struct Discard<'a>(&'a HostedContext, &'a TabId, u64);
        impl Drop for Discard<'_> {
            fn drop(&mut self) {
                let op = wire::HostOp::UploadDiscard { upload: self.2 };
                self.0.release_soon(self.1, op);
            }
        }
        self.lacks(Capability::Upload)?;
        static UPLOADS: AtomicU64 = AtomicU64::new(0);
        let upload = UPLOADS.fetch_add(1, Ordering::Relaxed);
        let discard = Discard(self, tab, upload);
        for (i, file) in files.iter().enumerate() {
            for chunk in file.bytes.chunks(UPLOAD_CHUNK) {
                let op = wire::HostOp::UploadChunk {
                    r#ref: r.to_owned(),
                    upload,
                    count: files.len(),
                    file: i,
                    data: base64::engine::general_purpose::STANDARD.encode(chunk),
                };
                self.input_call(tab, op).await.map_err(|e| match e {
                    // The page's own dialog: the upload did not run.
                    EngineError::DialogOpened(dialog) => EngineError::DialogOpen(dialog),
                    e => e,
                })?;
            }
        }
        let op = wire::HostOp::Upload {
            r#ref: r.to_owned(),
            upload,
            files: files
                .iter()
                .map(|f| wire::HostFile {
                    name: f.name.clone(),
                    mime: f.mime.clone(),
                    size: f.bytes.len() as u64,
                })
                .collect(),
        };
        self.input_call(tab, op).await?;
        std::mem::forget(discard);
        Ok(())
    }

    fn input_path(&self) -> &'static str {
        pointer::INPUT
    }

    async fn pointer(
        &self,
        tab: &TabId,
        r: &str,
        pointer: &Pointer,
        frame: PointFrame,
    ) -> Result<()> {
        let pointed = self.point(tab, r, pointer, frame).await;
        if matches!(pointer, Pointer::Up(_)) && matches!(pointed, Err(EngineError::DialogOpened(_)))
        {
            self.finish_up(tab);
        }
        pointed
    }

    async fn release_keys(&self, tab: &TabId) -> Result<()> {
        // Queued together, the button first: it comes up with the modifiers
        // still held.
        let (button, keys) = {
            let mut st = self.shared.lock();
            let Ok(state) = st.tab(tab) else {
                return Ok(());
            };
            let button = std::mem::take(&mut state.pointer_held);
            let keys = state.key_press.is_some();
            let button = button.then(|| self.enqueue(&mut st, tab, wire::HostOp::ReleasePointer));
            let keys = keys.then(|| self.enqueue(&mut st, tab, wire::HostOp::ReleaseKeys));
            (button, keys)
        };
        let button = match button {
            Some(queued) => self.wait_for_release(tab, queued?, Cleanup::Hold).await,
            None => Ok(()),
        };
        let keys = match keys {
            Some(queued) => self.wait_for_release(tab, queued?, Cleanup::Keys).await,
            None => Ok(()),
        };
        button.and(keys)
    }

    async fn dialog(&self, tab: &TabId) -> Result<Option<Dialog>> {
        Ok(self.shared.lock().tab(tab)?.dialog.clone())
    }

    async fn opening(&self, tab: &TabId) -> Result<bool> {
        Ok(self.shared.lock().tab(tab)?.opening)
    }

    async fn loading(&self, tab: &TabId) -> Result<bool> {
        let mut st = self.shared.lock();
        let t = st.tab(tab)?;
        Ok(t.opening || t.unfinished)
    }

    async fn crashed(&self, tab: &TabId) -> Result<bool> {
        Ok(self.shared.lock().tab(tab)?.crashed)
    }

    /// Numbered by the dialogs the host has reported.
    async fn identified_dialog(&self, tab: &TabId) -> Result<Option<(u64, Dialog)>> {
        let mut st = self.shared.lock();
        let t = st.tab(tab)?;
        Ok(t.dialog.clone().map(|dialog| (t.dialogs_opened, dialog)))
    }

    async fn answer_identified_dialog(
        &self,
        tab: &TabId,
        id: u64,
        accept: bool,
        text: Option<&str>,
    ) -> Result<()> {
        self.lacks(Capability::Dialogs)?;
        let queued = {
            // One lock, so that the answer names the dialog checked here.
            let mut st = self.shared.lock();
            let t = st.tab(tab)?;
            if t.dialog.is_none() || t.dialogs_opened != id {
                return Err(EngineError::NoDialog(tab.0.clone()));
            }
            self.enqueue(&mut st, tab, answer_op(accept, text))?
        };
        self.wait(queued, None).await.map(drop)
    }

    /// A sleeping view has no dialog, so it is not woken for one.
    async fn answer_dialog(&self, tab: &TabId, accept: bool, text: Option<&str>) -> Result<()> {
        self.lacks(Capability::Dialogs)?;
        // A `no_dialog` answer clears the stale cached dialog in `reply`.
        self.done(tab, answer_op(accept, text)).await
    }

    async fn drive(&self, tab: &TabId, input: &DriveInput) -> Result<Driven> {
        self.drive_press(tab, input, Press::default(), false).await
    }

    async fn undo(&self, tab: &TabId, input: &DriveInput) -> Result<Driven> {
        self.drive_call(tab, input, Press::default(), false, true)
            .await
    }

    async fn drive_popups(&self, tab: &TabId, input: &DriveInput) -> Result<Driven> {
        self.drive_press(tab, input, Press::default(), true).await
    }

    async fn drive_press(
        &self,
        tab: &TabId,
        input: &DriveInput,
        press: Press,
        popups: bool,
    ) -> Result<Driven> {
        self.drive_call(tab, input, press, popups, false).await
    }

    async fn viewport(&self, tab: &TabId) -> Result<[f64; 2]> {
        match self.page_call(tab, wire::HostOp::Viewport).await?.result {
            wire::HostResult::Viewport { width, height } => Ok([width, height]),
            other => Err(unexpected(&other)),
        }
    }

    /// Wakes a sleeping view first, so the host has one to mount.
    async fn select_tab(&self, tab: &TabId) -> Result<()> {
        self.lacks(Capability::SelectTab)?;
        self.page_call(tab, wire::HostOp::SelectTab)
            .await
            .map(|_| ())
    }

    async fn screenshot(&self, tab: &TabId, area: &Area) -> Result<Screenshot> {
        let host_area = match area {
            Area::Viewport => wire::Area::Viewport,
            Area::FullPage => wire::Area::FullPage,
            Area::Element(r) => wire::Area::Element(r.clone()),
            Area::Recording(r) => wire::Area::Recording(r.clone()),
        };
        let answer = self
            .page_call(tab, wire::HostOp::Screenshot { area: host_area })
            .await?;
        match answer.result {
            wire::HostResult::Screenshot {
                png_base64,
                element,
                geometry,
            } => {
                let png = base64::engine::general_purpose::STANDARD
                    .decode(png_base64)
                    .map_err(|e| EngineError::Engine(format!("host screenshot: {e}")))?;
                let element = match (area, element) {
                    (Area::Element(r) | Area::Recording(r), Some(shot)) => Some(ElementShot {
                        pointer: shot.pointer,
                        scale: 1.0,
                        content: shot.content,
                        observation: Frame {
                            rect: shot.rect,
                            style: shot.style,
                        }
                        .observation(&tab.0, r, answer.revision),
                    }),
                    _ => None,
                };
                Ok(Screenshot {
                    png,
                    revision: answer.revision,
                    element,
                    geometry: geometry.map(|geometry| clast_browser_engine::CaptureGeometry {
                        viewport: geometry.viewport,
                        crop: geometry.crop,
                        scale: geometry.scale,
                    }),
                })
            }
            other => Err(unexpected(&other)),
        }
    }

    async fn console(&self, tab: &TabId) -> Result<Recorded<ConsoleMessage>> {
        match self.call(tab, wire::HostOp::Console).await?.result {
            wire::HostResult::Console {
                messages,
                missed_events,
            } => Ok(Recorded {
                entries: messages
                    .into_iter()
                    .map(|m| ConsoleMessage {
                        level: match m.level {
                            wire::Level::Debug => Level::Debug,
                            wire::Level::Info => Level::Info,
                            wire::Level::Warning => Level::Warning,
                            wire::Level::Error => Level::Error,
                        },
                        text: m.text,
                        url: m.url,
                    })
                    .collect(),
                missed_events,
            }),
            other => Err(unexpected(&other)),
        }
    }

    async fn network(&self, tab: &TabId) -> Result<Recorded<NetworkRequest>> {
        match self.call(tab, wire::HostOp::Network).await?.result {
            wire::HostResult::Network {
                requests,
                missed_events,
            } => Ok(Recorded {
                entries: requests.into_iter().map(request_from_wire).collect(),
                missed_events,
            }),
            other => Err(unexpected(&other)),
        }
    }

    async fn response_body(
        &self,
        tab: &TabId,
        request: &str,
        max_bytes: usize,
    ) -> Result<ResponseBody> {
        let op = wire::HostOp::ResponseBody {
            request: request.into(),
            max_bytes: u64::try_from(max_bytes).unwrap_or(u64::MAX),
        };
        match self.call(tab, op).await?.result {
            wire::HostResult::ResponseBody { body } => {
                let body = *body;
                let content = match (body.text, body.base64) {
                    (Some(text), _) => BodyContent::Text(text),
                    (None, Some(base64)) => BodyContent::Binary(
                        base64::engine::general_purpose::STANDARD
                            .decode(base64)
                            .map_err(|e| EngineError::Engine(format!("response body: {e}")))?,
                    ),
                    (None, None) => BodyContent::Text(String::new()),
                };
                Ok(ResponseBody {
                    url: body.url,
                    content,
                    truncated: body.truncated,
                })
            }
            other => Err(unexpected(&other)),
        }
    }

    async fn request_details(&self, tab: &TabId, request: &str) -> Result<RequestDetails> {
        let op = wire::HostOp::RequestDetails {
            request: request.into(),
        };
        match self.call(tab, op).await?.result {
            wire::HostResult::RequestDetails { details } => {
                let steps = details
                    .steps
                    .into_iter()
                    .map(|step| {
                        let body = step
                            .body
                            .map(|body| {
                                let bytes = body
                                    .base64
                                    .map(|text| {
                                        base64::engine::general_purpose::STANDARD
                                            .decode(text)
                                            .map_err(|_| {
                                                EngineError::Engine(
                                                    "host sent invalid request body bytes".into(),
                                                )
                                            })
                                    })
                                    .transpose()?;
                                Ok(SentBody {
                                    bytes,
                                    size: body.size,
                                    truncated: body.truncated,
                                })
                            })
                            .transpose()?;
                        Ok(RequestStep {
                            method: step.method,
                            url: step.url,
                            request_headers: step.request_headers,
                            response_headers: step.response_headers,
                            body,
                            status: step.status,
                        })
                    })
                    .collect::<Result<Vec<_>>>()?;
                Ok(RequestDetails {
                    steps,
                    resource_type: details.resource_type,
                    mime_type: details.mime_type,
                    failure: details.failure,
                    script: None,
                    started_at_ms: details.started_at_ms,
                    response_ms: details.response_ms,
                    finished_ms: details.finished_ms,
                    missed_events: details.missed_events,
                })
            }
            other => Err(unexpected(&other)),
        }
    }

    async fn hidden_by_app(&self, tab: &TabId, texts: &[ShownText]) -> Result<Option<Vec<String>>> {
        {
            let mut st = self.shared.lock();
            if !st.hides_held {
                return Ok(None);
            }
            let gone = st.host.is_none();
            let tab = st.tab(tab)?;
            // No app has had the page, or the one that had it is gone. The tab
            // is listed all the same.
            if tab.unopened || gone {
                let other = if tab.shown { unread } else { as_read };
                return Ok(Some(tab.as_hidden(texts, other)));
            }
        }
        let op = wire::HostOp::HideHeld {
            texts: texts.to_vec(),
        };
        let answer = tokio::time::timeout(HIDE_WITHIN, self.call(tab, op)).await;
        let mut st = self.shared.lock();
        let generation = st.host.as_ref().map_or(0, |host| host.generation);
        let tab = st.tab(tab)?;
        match answer {
            Ok(Ok(answer)) => match answer.result {
                wire::HostResult::Hidden { texts: hidden } if hidden.len() == texts.len() => {
                    let shown = texts.iter().zip(hidden);
                    let shown = shown.map(|(text, left)| tab.join_hidden(text, left, generation));
                    Ok(Some(shown.collect()))
                }
                other => Err(unexpected(&other)),
            },
            _ => Ok(Some(tab.as_hidden(texts, unread))),
        }
    }

    async fn traffic_point(&self, tab: &TabId) -> Result<TrafficPoint> {
        match self.call(tab, wire::HostOp::TrafficPoint).await?.result {
            wire::HostResult::TrafficPoint { point } => Ok(point_from_wire(point)),
            other => Err(unexpected(&other)),
        }
    }

    async fn network_since(&self, tab: &TabId, since: Option<TrafficPoint>) -> Result<Traffic> {
        if since.is_none() && self.lacks(Capability::Traffic).is_err() {
            return Ok(Traffic {
                recorded: self.network(tab).await?,
                now: None,
                dropped: 0,
                navigated: false,
            });
        }
        let since = since.map(|p| wire::HostTrafficPoint {
            log: p.log,
            documents: p.documents,
            requests: p.requests,
            messages: p.messages,
        });
        match self
            .call(tab, wire::HostOp::TrafficSince { since })
            .await?
            .result
        {
            wire::HostResult::TrafficSince {
                requests,
                now,
                dropped,
                navigated,
                missed_events,
            } => Ok(Traffic {
                recorded: Recorded {
                    entries: requests.into_iter().map(request_from_wire).collect(),
                    missed_events,
                },
                now: Some(point_from_wire(now)),
                dropped,
                navigated,
            }),
            other => Err(unexpected(&other)),
        }
    }

    async fn brief_traffic(
        &self,
        tab: &TabId,
        credential_header: fn(&str) -> bool,
    ) -> Result<BriefTraffic> {
        match self.call(tab, wire::HostOp::BriefTraffic).await?.result {
            wire::HostResult::BriefTraffic {
                entries,
                credential_headers,
                now,
                dropped,
                missed_events,
            } => Ok(BriefTraffic {
                entries: entries
                    .into_iter()
                    .map(|entry| BriefRequest {
                        request: request_from_wire(entry.request),
                        number: entry.number,
                        document_url: entry.document_url.map(|url| url.0),
                        main_frame: entry.main_frame,
                    })
                    .collect(),
                credential_headers: credential_headers
                    .into_iter()
                    .filter_map(|(id, headers)| {
                        let matched: Vec<_> = headers
                            .into_iter()
                            .filter(|(name, _)| credential_header(name))
                            .map(|(name, value)| (name, value.0))
                            .collect();
                        (!matched.is_empty()).then_some((id, matched))
                    })
                    .collect(),
                now: point_from_wire(now),
                dropped,
                missed_events,
            }),
            other => Err(unexpected(&other)),
        }
    }

    fn events(&self) -> Result<broadcast::Receiver<TabEvent>> {
        Ok(self.shared.events.subscribe())
    }

    async fn pick_start(&self, tab: &TabId) -> Result<()> {
        let op = wire::HostOp::PickStart {
            show_revealed_passwords: None,
        };
        self.page_call(tab, op).await.map(|_| ())
    }

    async fn pick_start_with_revealed_passwords(&self, tab: &TabId) -> Result<()> {
        let op = wire::HostOp::PickStart {
            show_revealed_passwords: Some(true),
        };
        self.page_call(tab, op).await.map(|_| ())
    }

    async fn pick_cancel(&self, tab: &TabId) -> Result<()> {
        self.done(tab, wire::HostOp::PickCancel).await
    }

    async fn picking(&self, tab: &TabId) -> Result<bool> {
        Ok(self.shared.lock().tab(tab)?.picking)
    }

    async fn has_picked_ref(&self, tab: &TabId, reference: &str, revision: u64) -> Result<bool> {
        let mut st = self.shared.lock();
        let tab = st.tab(tab)?;
        if let Err(e @ EngineError::StaleRef(_)) =
            resolve_ref(reference, &ref_suffix(tab.ref_epoch, tab.revision))
        {
            return Err(e);
        }
        Ok(tab.revision == revision && tab.picked.contains(revision, reference))
    }

    async fn picked_anchor(
        &self,
        tab: &TabId,
        reference: &str,
        revision: u64,
    ) -> Result<Option<String>> {
        let mut st = self.shared.lock();
        let tab = st.tab(tab)?;
        if tab.revision != revision {
            return Ok(None);
        }
        Ok(tab.picked.anchor(revision, reference))
    }

    async fn find_anchor(&self, tab: &TabId, anchor: &str) -> Result<Option<String>> {
        self.require_host_capability(Capability::Anchor)?;
        let op = wire::HostOp::FindAnchor {
            anchor: anchor.to_owned(),
        };
        let answer = self.page_call(tab, op).await?;
        match answer.result {
            wire::HostResult::Found { r#ref, .. } => {
                Ok(r#ref.map(|r| format!("{r}{}", ref_suffix(answer.epoch, answer.revision))))
            }
            other => Err(unexpected(&other)),
        }
    }

    async fn lookup_anchor(&self, tab: &TabId, anchor: &str) -> Result<AnchorMatch> {
        self.require_host_capability(Capability::AnchorLookup)?;
        let op = wire::HostOp::LookupAnchor {
            anchor: anchor.to_owned(),
        };
        let answer = match self.page_call(tab, op).await {
            Err(EngineError::InvalidSelector(_)) => return Err(EngineError::InvalidAnchor),
            answer => answer?,
        };
        match answer.result {
            wire::HostResult::AnchorMatch { mut outcome } => {
                if let AnchorMatch::Found { r#ref } = &mut outcome {
                    r#ref.push_str(&ref_suffix(answer.epoch, answer.revision));
                }
                Ok(outcome)
            }
            other => Err(unexpected(&other)),
        }
    }

    async fn set_overlay(
        &self,
        tab: &TabId,
        layer: &str,
        revision: u64,
        items: &[wire::OverlayItem],
    ) -> Result<wire::OverlayPlacement> {
        if items.is_empty() {
            self.clear_overlay(tab, layer).await?;
            return Ok(Default::default());
        }
        let mut missing = Vec::new();
        let (queued, suffix, epoch) = {
            let mut st = self.shared.lock();
            let state = st.tab(tab)?;
            if revision != state.revision || state.asleep {
                return Err(EngineError::StaleRevision("the page changed".into()));
            }
            let epoch = state.ref_epoch;
            let suffix = ref_suffix(epoch, revision);
            let items = items
                .iter()
                .filter_map(|item| match resolve_ref(&item.r#ref, &suffix) {
                    Ok(r#ref) => Some(wire::OverlayItem {
                        r#ref,
                        ..item.clone()
                    }),
                    Err(_) => {
                        missing.push(item.r#ref.clone());
                        None
                    }
                })
                .collect();
            let op = wire::HostOp::SetOverlay {
                layer: layer.to_owned(),
                items,
            };
            (self.enqueue(&mut st, tab, op)?, suffix, epoch)
        };
        let answer = self.wait(queued, None).await?;
        if answer.revision != revision || answer.epoch != epoch {
            return Err(EngineError::StaleRevision("the page changed".into()));
        }
        match answer.result {
            wire::HostResult::OverlayPlacement(mut placement) => {
                for reference in placement
                    .drawn
                    .iter_mut()
                    .chain(&mut placement.hidden)
                    .chain(&mut placement.missing)
                {
                    reference.push_str(&suffix);
                }
                placement.missing.extend(missing);
                Ok(placement)
            }
            other => Err(unexpected(&other)),
        }
    }

    async fn clear_overlay(&self, tab: &TabId, layer: &str) -> Result<()> {
        self.require_host_capability(Capability::Overlay)?;
        let queued = {
            let mut st = self.shared.lock();
            if st.tab(tab)?.asleep {
                return Ok(());
            }
            self.enqueue(
                &mut st,
                tab,
                wire::HostOp::ClearOverlay {
                    layer: layer.to_owned(),
                },
            )?
        };
        match self.wait(queued, None).await?.result {
            wire::HostResult::Done => Ok(()),
            other => Err(unexpected(&other)),
        }
    }

    async fn set_markers(
        &self,
        tab: &TabId,
        revision: Option<u64>,
        markers: &[clast_browser_engine::MarkerTarget],
    ) -> Result<clast_browser_engine::MarkerPlacement> {
        let queued = {
            let mut st = self.shared.lock();
            let host = st
                .host
                .as_ref()
                .ok_or_else(|| unavailable("no host is connected to this workspace"))?;
            if !host.capabilities.contains(&Capability::Markers) {
                return Err(EngineError::Unsupported(Capability::Markers));
            }
            let state = st.tab(tab)?;
            if revision.is_some_and(|r| r != state.revision || state.asleep) {
                return Err(EngineError::StaleRevision("the page changed".into()));
            }
            if state.asleep && markers.is_empty() {
                return Ok(clast_browser_engine::MarkerPlacement::default());
            }
            let markers = markers
                .iter()
                .map(|target| wire::MarkerTarget {
                    note: target.note.clone(),
                    r#ref: target.r#ref.clone(),
                    outline: target.outline,
                    reveal: target.reveal,
                })
                .collect();
            self.enqueue(&mut st, tab, wire::HostOp::SetMarkers { markers })?
        };
        match self.wait(queued, None).await?.result {
            wire::HostResult::Markers { drawn, hidden } => {
                Ok(clast_browser_engine::MarkerPlacement { drawn, hidden })
            }
            other => Err(unexpected(&other)),
        }
    }

    async fn copy_cookies(&self, cookies: &[Cookie]) -> Result<CookieCopy> {
        self.copy(cookies).await
    }

    /// Never fails: what no host confirmed deleted, the next one deletes
    /// before it opens any tab.
    async fn delete_cookies(&self, keys: &[CookieKey]) -> Result<()> {
        self.delete(keys).await;
        Ok(())
    }

    /// A host that declares `freeze` runs the tab's page again if it is at
    /// rest, and starts its idle time over.
    async fn wake(&self, tab: &TabId) -> Result<()> {
        self.shared.wake_soon(&mut self.shared.lock(), tab);
        Ok(())
    }

    /// Hosted tabs count here, but only the host can unload them: asleep
    /// ones are the unloaded ones.
    async fn usage(&self) -> Result<Usage> {
        let st = self.shared.lock();
        let unloaded = st.tabs.iter().filter(|(_, t)| t.asleep).count();
        Ok(Usage {
            loaded_tabs: st.tabs.len() - unloaded,
            unloaded_tabs: unloaded,
            max_loaded_tabs: None,
        })
    }

    /// Whether each tab is loaded, from what the host reported: none is
    /// while no host is attached, since its views went with it. WebKit has
    /// no heap figure to read, so the heap is absent.
    async fn tab_stats(&self) -> Result<Vec<(TabId, TabStats)>> {
        let st = self.shared.lock();
        let hosted = st.host.is_some();
        let stats = |t: &Tab| TabStats {
            loaded: hosted && !t.asleep,
            js_heap_used_bytes: None,
            js_heap_total_bytes: None,
        };
        Ok(st
            .tabs
            .iter()
            .map(|(id, t)| (id.clone(), stats(t)))
            .collect())
    }
}

fn point_from_wire(point: wire::HostTrafficPoint) -> TrafficPoint {
    TrafficPoint {
        log: point.log,
        documents: point.documents,
        requests: point.requests,
        messages: point.messages,
    }
}

fn request_from_wire(r: wire::NetworkRequest) -> NetworkRequest {
    NetworkRequest {
        id: r.id,
        method: r.method,
        url: r.url,
        resource_type: r.resource_type,
        status: r.status,
        mime_type: r.mime_type,
        failure: r.failure,
        script: None,
        messages: None,
    }
}

fn unexpected(result: &wire::HostResult) -> EngineError {
    EngineError::Engine(format!("the host answered with {result:?}"))
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::AtomicBool;

    use super::*;

    fn timing(deadline_ms: u64, grace_ms: u64) -> Timing {
        Timing {
            deadline: Duration::from_millis(deadline_ms),
            grace: Duration::from_millis(grace_ms),
        }
    }

    fn done() -> wire::HostOutcome {
        wire::HostOutcome::Result(wire::HostResult::Done)
    }

    #[test]
    fn a_workspace_has_every_capability_a_host_can_declare() {
        let missing = DECLARABLE.iter().filter(|can| !CAPABILITIES.contains(can));
        assert_eq!(missing.collect::<Vec<_>>(), [&Capability::Open; 0]);
    }

    #[test]
    fn a_dialog_is_marked_with_the_frame_that_opened_it() {
        let reported = |url: Option<&str>| wire::HostDialog {
            kind: wire::DialogKind::Prompt,
            message: "Password?".into(),
            default_prompt: None,
            url: url.map(str::to_owned),
            id: None,
        };
        let framed = dialog_of(reported(Some("https://ads.example/frame")), "https://site/");
        assert_eq!(framed.url, "https://ads.example/frame");
        // A host that names no frame: the tab's document.
        assert_eq!(
            dialog_of(reported(None), "https://site/").url,
            "https://site/"
        );
    }

    #[test]
    fn a_failed_load_names_its_reason_once() {
        for message in ["navigation failed: No route.", "No route."] {
            let body = wire::ErrorBody {
                code: wire::ErrorCode::NavigationFailed,
                message: message.into(),
            };
            let error = host_error(body, "t1", None, Capability::History);
            assert_eq!(error.to_string(), "navigation failed: No route.");
        }
    }

    #[test]
    fn without_the_app_an_address_shows_only_its_site() {
        for (url, shown) in [
            ("https://a.test/", "https://a.test/"),
            ("https://a.test", "https://a.test"),
            ("https://a.test:8080/x", "https://a.test:8080/[secret]"),
            ("https://me:Hunter22@a.test/", "https://a.test/"),
            ("a.test/#Hunter22", "a.test/[secret]"),
            ("a.test:8080/x", "a.test:8080/[secret]"),
            ("about:blank", "about:blank"),
            ("about:blank#pin", "[secret]"),
            ("data:text/plain,https://Hunter22.test/", "[secret]"),
            ("data:text/html,Hunter22", "[secret]"),
            ("data:,Hunter.22", "[secret]"),
        ] {
            assert_eq!(unread(&ShownText::Address(url.into())), shown, "{url}");
        }
    }

    /// A context with host `session` attached and one open tab.
    async fn with_tab(timing: Timing) -> (Arc<HostedContext>, HostSession, TabId) {
        let ctx = Arc::new(HostedContext::new(timing));
        let mut session = ctx
            .attach("webkit", &["open".into(), "overlay".into()])
            .unwrap();
        let opening = tokio::spawn({
            let ctx = ctx.clone();
            async move { ctx.open_tab(Some("http://a/")).await }
        });
        let call = session.next_call().await.unwrap();
        session.reply(call.id, 1, done());
        let tab = opening.await.unwrap().unwrap();
        (ctx, session, tab)
    }

    /// #919: the app is asked, without a page of its own to wait for. Without it a
    /// tab stays listed, and tells no more than while the app was there.
    #[tokio::test]
    async fn an_app_that_keeps_passwords_hides_them_in_each_text() {
        let (ctx, first, tab) = with_tab(Timing::default()).await;
        let texts = [
            ShownText::Address("https://a.test/#Hunter22".into()),
            ShownText::Title("Hunter22".into()),
        ];
        assert_eq!(ctx.hidden_by_app(&tab, &texts).await.unwrap(), None);
        drop(first);

        let names = ["open", "hide_held"].map(String::from);
        let mut host = ctx.attach("webkit", &names).unwrap();
        let asked = |ctx: &Arc<HostedContext>| {
            let (ctx, tab, texts) = (ctx.clone(), tab.clone(), texts.clone());
            tokio::spawn(async move { ctx.hidden_by_app(&tab, &texts).await })
        };
        let open = host.next_call().await.unwrap();
        let title = wire::HostEvent::Title {
            url: "https://a.test/#Hunter22".into(),
            title: "Hunter22".into(),
        };
        host.event(&open.tab, title);
        host.reply(open.id, 1, done());

        let asking = asked(&ctx);
        let call = host.next_call().await.unwrap();
        let wire::HostOp::HideHeld { texts: sent } = &call.call else {
            panic!("{:?}", call.call)
        };
        assert_eq!(sent[1], wire::HostText::Title("Hunter22".into()));
        let hidden = vec!["https://a.test/#[secret]".to_owned(), "[secret]".into()];
        let answer = wire::HostResult::Hidden {
            texts: hidden.clone(),
        };
        host.reply(call.id, 0, wire::HostOutcome::Result(answer));
        assert_eq!(asking.await.unwrap().unwrap(), Some(hidden.clone()));

        // One that hangs holds a list of tabs up only for a moment. What it hid
        // before stays as it was.
        let asking = asked(&ctx);
        let _call = host.next_call().await.unwrap();
        assert_eq!(asking.await.unwrap().unwrap(), Some(hidden.clone()));
        drop(host);
        let new = [
            ShownText::Address("https://a.test/#Other".into()),
            ShownText::Address("https://a.test/".into()),
            ShownText::Title("Other".into()),
        ];
        let unread = ["https://a.test/[secret]", "https://a.test/", "[secret]"];
        let unread = Some(unread.map(String::from).to_vec());
        assert_eq!(ctx.hidden_by_app(&tab, &new).await.unwrap(), unread);

        // The next app loads the same address and knows no password, and then only
        // another one. The rest of the first one never shows.
        let mut host = ctx.attach("webkit", &names).unwrap();
        let open = host.next_call().await.unwrap();
        host.reply(open.id, 1, done());
        let read = ["https://a.test/#Hunter22", "Hunter22"].map(String::from);
        let other = ["https://a.test/#Hunter[secret]", "Hunter[secret]"].map(String::from);
        let unsure = ["https://a.test/[secret]", "[secret]"].map(String::from);
        for (left, shown) in [
            (&read, &hidden[..]),
            (&other, &unsure),
            (&other, &unsure),
            (&read, &unsure),
        ] {
            let asking = asked(&ctx);
            let call = host.next_call().await.unwrap();
            let texts = left.to_vec();
            let answer = wire::HostOutcome::Result(wire::HostResult::Hidden { texts });
            host.reply(call.id, 0, answer);
            assert_eq!(asking.await.unwrap().unwrap().unwrap(), shown);
        }
        {
            let mut st = ctx.shared.lock();
            let kept = st.tab(&tab).unwrap();
            let site = ShownText::Address("https://alpha.test/#Bravo".into());
            for (left, by, shown) in [
                (
                    "https://[secret].test/#Bravo",
                    1,
                    "https://[secret].test/#Bravo",
                ),
                ("https://alpha.test/#[secret]", 2, "[secret]"),
            ] {
                assert_eq!(kept.join_hidden(&site, left.into(), by), shown);
            }
        }
        let gone = ctx.hidden_by_app(&TabId("t9".into()), &texts).await;
        assert!(matches!(gone, Err(EngineError::UnknownTab(_))), "{gone:?}");
    }

    #[tokio::test]
    async fn only_a_host_declaring_set_viewport_receives_sizes_and_resets() {
        let (ctx, first, tab) = with_tab(Timing::default()).await;
        let supports = || {
            ctx.capabilities()
                .unwrap()
                .contains(&Capability::SetViewport)
        };
        assert!(!supports());
        let size = wire::Viewport::new(393, 852, 3.0);
        assert!(matches!(
            ctx.set_viewport(&tab, Some(size)).await,
            Err(EngineError::Unsupported(Capability::SetViewport))
        ));

        drop(first);
        let mut host = ctx
            .attach("webkit", &["open".into(), "set_viewport".into()])
            .unwrap();
        assert!(supports());
        let reopen = host.next_call().await.unwrap();
        host.reply(reopen.id, 1, done());
        for viewport in [Some(size), None] {
            let change = ctx.set_viewport(&tab, viewport);
            tokio::pin!(change);
            let call = tokio::select! {
                result = &mut change => panic!("viewport answered before reaching the host: {result:?}"),
                call = host.next_call() => call.unwrap(),
            };
            assert_eq!(call.tab, tab.0);
            assert_eq!(call.call, wire::HostOp::SetViewport { viewport });
            host.reply(call.id, 1, done());
            change.await.unwrap();
        }
    }

    /// Navigates `tab` in a task; the flag says that a person took it.
    fn navigating(
        ctx: &Arc<HostedContext>,
        tab: &TabId,
    ) -> (tokio::task::JoinHandle<Result<()>>, Arc<AtomicBool>) {
        let taken = Arc::new(AtomicBool::new(false));
        let (ctx, tab, flag) = (ctx.clone(), tab.clone(), taken.clone());
        let check = move || match flag.load(Ordering::SeqCst) {
            true => Err(EngineError::UnderHumanControl("taken".into())),
            false => Ok(()),
        };
        let navigate = async move { ctx.navigate(&tab, "http://b/").await };
        let navigate = tokio::spawn(clast_browser_engine::checking_start(check, navigate));
        (navigate, taken)
    }

    fn snapshotting(ctx: &Arc<HostedContext>, tab: &TabId) -> tokio::task::JoinHandle<()> {
        let (ctx, tab) = (ctx.clone(), tab.clone());
        tokio::spawn(async move {
            let _ = ctx.snapshot(&tab).await;
        })
    }

    /// The next call for the host, as the writer sends it; `None` when none
    /// may go within a while.
    async fn written(session: &mut HostSession) -> Option<(u64, wire::HostOp)> {
        let next = session.next_call();
        let call = tokio::time::timeout(Duration::from_millis(400), next).await;
        let call = call.ok()?.expect("the host is attached");
        drop(call.begin().expect("its caller waits"));
        Some((call.id, call.call.clone()))
    }

    /// #789: a host that runs a tab's calls in turn cannot give one back.
    #[tokio::test]
    async fn a_load_waits_here_for_the_tabs_turn_and_a_takeover_refuses_it() {
        let (ctx, first, tab) = with_tab(Timing::default()).await;
        drop(first);
        let names = ["open", "navigate", "snapshot", "tab_order"].map(String::from);
        let mut host = ctx.attach("firefox", &names).unwrap();
        let (reopen, _) = written(&mut host).await.unwrap();
        host.reply(reopen, 1, done());

        // Its caller gives up, and the host still runs it.
        let stuck = snapshotting(&ctx, &tab);
        let (snapshot, op) = written(&mut host).await.unwrap();
        assert!(matches!(op, wire::HostOp::Snapshot { .. }), "{op:?}");
        stuck.abort();

        let (navigate, taken) = navigating(&ctx, &tab);
        assert!(written(&mut host).await.is_none(), "it left too early");
        taken.store(true, Ordering::SeqCst);
        assert!(written(&mut host).await.is_none(), "it left after all");
        let refused = navigate.await.unwrap();
        assert!(
            matches!(refused, Err(EngineError::UnderHumanControl(_))),
            "{refused:?}"
        );

        // One nobody refuses goes first once the tab is free, then the rest.
        let (navigate, _) = navigating(&ctx, &tab);
        assert!(written(&mut host).await.is_none(), "it left too early");
        let behind = snapshotting(&ctx, &tab);
        assert!(written(&mut host).await.is_none(), "it overtook the load");
        host.reply(snapshot, 1, done());
        let (load, op) = written(&mut host).await.unwrap();
        assert!(matches!(op, wire::HostOp::Navigate { .. }), "{op:?}");
        let (_, op) = written(&mut host).await.unwrap();
        assert!(matches!(op, wire::HostOp::Snapshot { .. }), "{op:?}");
        host.reply(load, 2, done());
        navigate.await.unwrap().unwrap();
        behind.abort();
    }

    /// #862: nobody got the id of a tab whose open lost its caller.
    #[tokio::test]
    async fn an_open_cut_off_after_it_left_has_its_tab_closed() {
        let ctx = Arc::new(HostedContext::new(Timing::default()));
        let names = ["open", "tab_order"].map(String::from);
        let mut host = ctx.attach("firefox", &names).unwrap();
        let taken = Arc::new(AtomicBool::new(false));
        let opening = tokio::spawn({
            let (ctx, taken) = (ctx.clone(), taken.clone());
            let check = move || match taken.load(Ordering::SeqCst) {
                true => Err(EngineError::UnderHumanControl("taken".into())),
                false => Ok(()),
            };
            let open = async move { ctx.open_tab(Some("http://a/")).await };
            clast_browser_engine::checking_start(check, open)
        });
        let (open, _) = written(&mut host).await.unwrap();
        // Another client found the tab, and its load waits for the open.
        let (navigate, _) = navigating(&ctx, &TabId("t1".into()));
        assert!(written(&mut host).await.is_none(), "it left too early");
        // A person who has the tab does not keep it.
        taken.store(true, Ordering::SeqCst);
        opening.abort();
        assert!(opening.await.unwrap_err().is_cancelled());
        assert!(ctx.list_tabs().await.unwrap().is_empty());

        // It does not wait for the open, which it ends.
        let next = tokio::time::timeout(Duration::from_secs(5), host.next_call());
        let close = next.await.expect("no close came").unwrap();
        assert_eq!((&*close.tab, &close.call), ("t1", &wire::HostOp::CloseTab));
        assert!(close.begin().is_some());
        host.reply(open, 0, done());
        host.reply(close.id, 0, done());
        let (load, _) = written(&mut host).await.unwrap();
        let gone = wire::ErrorBody {
            code: wire::ErrorCode::UnknownTab,
            message: "t1".into(),
        };
        host.reply(load, 0, wire::HostOutcome::Error(gone));
        assert!(navigate.await.unwrap().is_err());
        let st = ctx.shared.lock();
        assert!(st.pending.is_empty());
        assert!(
            st.host
                .as_ref()
                .unwrap()
                .running
                .as_ref()
                .unwrap()
                .is_empty()
        );
    }

    /// #862: the host went before the caller did.
    #[tokio::test]
    async fn an_open_cut_off_after_its_host_went_is_not_reopened() {
        let ctx = Arc::new(HostedContext::new(Timing::default()));
        let mut host = ctx.attach("webkit", &["open".into()]).unwrap();
        let mut opening = Box::pin(ctx.open_tab(Some("http://a/")));
        tokio::select! {
            biased;
            opened = &mut opening => panic!("nobody answered: {opened:?}"),
            call = written(&mut host) => drop(call.unwrap()),
        }
        drop(host);
        drop(opening);
        assert!(ctx.list_tabs().await.unwrap().is_empty());
        let mut next = ctx.attach("webkit", &["open".into()]).unwrap();
        assert!(written(&mut next).await.is_none());
    }

    /// Another host could run the close before it has the view.
    #[tokio::test]
    async fn an_open_cut_off_at_a_host_without_tab_order_keeps_its_tab() {
        let ctx = Arc::new(HostedContext::new(Timing::default()));
        let mut host = ctx.attach("webkit", &["open".into()]).unwrap();
        let opening = tokio::spawn({
            let ctx = ctx.clone();
            async move { ctx.open_tab(Some("http://a/")).await }
        });
        written(&mut host).await.unwrap();
        opening.abort();
        assert!(opening.await.unwrap_err().is_cancelled());
        assert_eq!(ctx.list_tabs().await.unwrap().len(), 1);
        assert!(written(&mut host).await.is_none());
    }

    /// #867: such a host ends the open for the close.
    #[tokio::test]
    async fn an_open_cut_off_at_a_host_whose_close_ends_it_has_its_tab_closed() {
        let ctx = Arc::new(HostedContext::new(timing(300, 5_000)));
        let names = ["open", "close_ends_load"].map(String::from);
        let mut host = ctx.attach("webkit", &names).unwrap();
        let opening = tokio::spawn({
            let ctx = ctx.clone();
            async move { ctx.open_tab(Some("http://a/")).await }
        });
        let (open, _) = written(&mut host).await.unwrap();
        opening.abort();
        assert!(opening.await.unwrap_err().is_cancelled());
        assert!(ctx.list_tabs().await.unwrap().is_empty());
        // The writer was at another line for longer than calls may take.
        tokio::time::sleep(Duration::from_millis(400)).await;
        let (close, op) = written(&mut host).await.expect("no close came");
        assert_eq!(op, wire::HostOp::CloseTab);
        host.reply(close, 0, done());
        host.reply(open, 0, done());
        assert!(ctx.shared.lock().pending.is_empty());
    }

    #[tokio::test]
    async fn a_takeover_refuses_a_load_the_writer_has_not_come_to() {
        let (ctx, mut host, tab) = with_tab(Timing::default()).await;
        let (navigate, taken) = navigating(&ctx, &tab);
        while ctx.shared.lock().pending.is_empty() {
            tokio::task::yield_now().await;
        }
        // The writer was at another line until here.
        taken.store(true, Ordering::SeqCst);
        assert!(written(&mut host).await.is_none());
        let refused = navigate.await.unwrap();
        assert!(
            matches!(refused, Err(EngineError::UnderHumanControl(_))),
            "{refused:?}"
        );

        // Other hosts take a load beside the tab's other calls.
        let reading = snapshotting(&ctx, &tab);
        written(&mut host).await.unwrap();
        let (navigate, _) = navigating(&ctx, &tab);
        let (load, op) = written(&mut host).await.unwrap();
        assert!(matches!(op, wire::HostOp::Navigate { .. }), "{op:?}");
        host.reply(load, 2, done());
        navigate.await.unwrap().unwrap();
        reading.abort();
    }

    #[tokio::test]
    async fn a_takeover_refuses_a_load_the_writer_never_comes_to() {
        let (ctx, _host, tab) = with_tab(timing(300, 5_000)).await;
        let (navigate, taken) = navigating(&ctx, &tab);
        while ctx.shared.lock().pending.is_empty() {
            tokio::task::yield_now().await;
        }
        taken.store(true, Ordering::SeqCst);
        let refused = navigate.await.unwrap();
        assert!(
            matches!(refused, Err(EngineError::UnderHumanControl(_))),
            "{refused:?}"
        );
    }

    #[tokio::test]
    async fn a_takeover_refuses_a_load_that_opens_a_lost_view() {
        let ctx = Arc::new(HostedContext::new(Timing::default()));
        ctx.restore([("http://a/".to_owned(), "A".to_owned())]);
        let names = ["open", "navigate"].map(String::from);
        let mut host = ctx.attach("webkit", &names).unwrap();
        let (reopen, _) = written(&mut host).await.unwrap();
        let failed = wire::ErrorBody {
            code: wire::ErrorCode::Engine,
            message: "offline".into(),
        };
        host.reply(reopen, 0, wire::HostOutcome::Error(failed));
        let tab = TabId("t1".into());

        let (navigate, taken) = navigating(&ctx, &tab);
        while ctx.shared.lock().pending.is_empty() {
            tokio::task::yield_now().await;
        }
        taken.store(true, Ordering::SeqCst);
        assert!(written(&mut host).await.is_none(), "it left after all");
        let refused = navigate.await.unwrap();
        assert!(
            matches!(refused, Err(EngineError::UnderHumanControl(_))),
            "{refused:?}"
        );

        // The writer has it, and has not begun to write.
        let (navigate, taken) = navigating(&ctx, &tab);
        let call = host.next_call().await.unwrap();
        taken.store(true, Ordering::SeqCst);
        assert!(call.begin().is_none(), "it left after all");
        let refused = navigate.await.unwrap();
        assert!(
            matches!(refused, Err(EngineError::UnderHumanControl(_))),
            "{refused:?}"
        );

        let (navigate, _) = navigating(&ctx, &tab);
        let (open, op) = written(&mut host).await.unwrap();
        let url = Some("http://b/".to_owned());
        assert_eq!(op, wire::HostOp::OpenTab { url });
        host.reply(open, 1, done());
        navigate.await.unwrap().unwrap();

        // The same for the load a sleeping view needs first.
        let state = wire::ViewState::Asleep;
        host.event(&tab.0, wire::HostEvent::View { state });
        let (navigate, taken) = navigating(&ctx, &tab);
        let call = host.next_call().await.unwrap();
        assert_eq!(call.call, wire::HostOp::Wake);
        taken.store(true, Ordering::SeqCst);
        assert!(call.begin().is_none(), "it woke after all");
        let refused = navigate.await.unwrap();
        assert!(
            matches!(refused, Err(EngineError::UnderHumanControl(_))),
            "{refused:?}"
        );
    }

    #[tokio::test]
    async fn a_closed_tab_takes_its_waiting_open_with_it() {
        let ctx = Arc::new(HostedContext::new(Timing::default()));
        ctx.restore([("http://a/".to_owned(), "A".to_owned())]);
        let names = ["open", "navigate"].map(String::from);
        let mut host = ctx.attach("webkit", &names).unwrap();
        let (reopen, _) = written(&mut host).await.unwrap();
        let failed = wire::ErrorBody {
            code: wire::ErrorCode::Engine,
            message: "offline".into(),
        };
        host.reply(reopen, 0, wire::HostOutcome::Error(failed));
        let tab = TabId("t1".into());

        let (navigate, _) = navigating(&ctx, &tab);
        while ctx.shared.lock().pending.is_empty() {
            tokio::task::yield_now().await;
        }
        ctx.close_tab(&tab).await.unwrap();
        assert!(written(&mut host).await.is_none(), "it opened a closed tab");
        let gone = navigate.await.unwrap();
        assert!(matches!(gone, Err(EngineError::UnknownTab(_))), "{gone:?}");
    }

    /// #818: the host may get the view after the tab is gone.
    #[tokio::test]
    async fn a_tab_that_is_opening_again_is_closed_at_its_host() {
        for order in ["", "tab_order", "close_ends_load"] {
            let ctx = Arc::new(HostedContext::new(Timing::default()));
            ctx.restore([("http://a/".to_owned(), "A".to_owned())]);
            let names = ["open", "navigate", order].map(String::from);
            let mut host = ctx.attach("webkit", &names).unwrap();
            let failed = |code| {
                let message = "offline".into();
                wire::HostOutcome::Error(wire::ErrorBody { code, message })
            };
            let (reopen, _) = written(&mut host).await.unwrap();
            host.reply(reopen, 0, failed(wire::ErrorCode::Engine));
            let tab = TabId("t1".into());

            let (navigate, _) = navigating(&ctx, &tab);
            let (open, op) = written(&mut host).await.unwrap();
            assert!(matches!(op, wire::HostOp::OpenTab { .. }), "{op:?}");
            let closing = tokio::spawn({
                let (ctx, tab) = (ctx.clone(), tab.clone());
                async move { ctx.close_tab(&tab).await }
            });
            let (close, op) = written(&mut host).await.expect("the host keeps a view");
            assert_eq!(op, wire::HostOp::CloseTab);
            host.reply(close, 0, done());
            host.reply(open, 0, failed(wire::ErrorCode::UnknownTab));
            closing.await.unwrap().unwrap();
            assert!(navigate.await.unwrap().is_err());
            assert!(ctx.list_tabs().await.unwrap().is_empty());
        }
    }

    /// The host ends the open that lost its caller, so the next call's is the
    /// only view, and a close the host was told of closes the tab.
    #[tokio::test]
    async fn a_tab_that_is_opening_again_gets_one_view_when_callers_give_up() {
        let ctx = Arc::new(HostedContext::new(Timing::default()));
        ctx.restore([("http://a/".to_owned(), "A".to_owned())]);
        let names = ["open", "navigate", "snapshot", "close_ends_load"].map(String::from);
        let mut host = ctx.attach("webkit", &names).unwrap();
        let (reopen, _) = written(&mut host).await.unwrap();
        let failed = wire::ErrorBody {
            code: wire::ErrorCode::Engine,
            message: "offline".into(),
        };
        host.reply(reopen, 0, wire::HostOutcome::Error(failed));
        let tab = TabId("t1".into());

        let (navigate, _) = navigating(&ctx, &tab);
        let (first, _) = written(&mut host).await.unwrap();
        navigate.abort();
        assert!(navigate.await.unwrap_err().is_cancelled());
        let reading = snapshotting(&ctx, &tab);
        let (ends, op) = written(&mut host).await.unwrap();
        assert_eq!(op, wire::HostOp::CloseTab);
        let (second, op) = written(&mut host).await.unwrap();
        assert!(matches!(op, wire::HostOp::OpenTab { .. }), "{op:?}");
        let gone = |code| {
            let message = "t1".into();
            wire::HostOutcome::Error(wire::ErrorBody { code, message })
        };
        host.reply(ends, 0, done());
        host.reply(first, 0, gone(wire::ErrorCode::UnknownTab));
        assert_eq!(ctx.list_tabs().await.unwrap().len(), 1);

        let closing = tokio::spawn({
            let (ctx, tab) = (ctx.clone(), tab.clone());
            async move { ctx.close_tab(&tab).await }
        });
        let (close, op) = written(&mut host).await.unwrap();
        assert_eq!(op, wire::HostOp::CloseTab);
        closing.abort();
        assert!(closing.await.unwrap_err().is_cancelled());
        // No view may come after the close.
        reading.abort();
        let _ = reading.await;
        let refused = ctx.snapshot(&tab).await;
        assert!(matches!(refused, Err(EngineError::Busy(_))), "{refused:?}");
        host.reply(close, 0, done());
        host.reply(second, 0, gone(wire::ErrorCode::UnknownTab));
        assert!(ctx.list_tabs().await.unwrap().is_empty());
        // That of the second open, which nobody waits for either.
        let (_, op) = written(&mut host).await.unwrap();
        assert_eq!(op, wire::HostOp::CloseTab);
        assert!(ctx.shared.lock().pending.is_empty());
    }

    /// A close that the host never answers is forgotten in the end.
    #[tokio::test]
    async fn a_close_nobody_waits_for_is_kept_for_its_answer_only_so_long() {
        let (ctx, mut host, tab) = with_tab(timing(300, 5_000)).await;
        let closing = tokio::spawn({
            let (ctx, tab) = (ctx.clone(), tab.clone());
            async move { ctx.close_tab(&tab).await }
        });
        written(&mut host).await.unwrap();
        closing.abort();
        assert!(closing.await.unwrap_err().is_cancelled());
        assert_eq!(ctx.shared.lock().pending.len(), 1);
        tokio::time::sleep(Duration::from_millis(400)).await;
        assert!(ctx.shared.lock().pending.is_empty());
        assert_eq!(ctx.list_tabs().await.unwrap().len(), 1);
    }

    #[tokio::test]
    async fn a_lost_note_anchor_reaches_the_tab_event_stream() {
        let (ctx, session, tab) = with_tab(Timing::default()).await;
        let mut events = ctx.events().unwrap();
        session.event(&tab.0, wire::HostEvent::NoteAnchorLost);
        let event = tokio::time::timeout(Duration::from_secs(5), events.recv())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(event.tab, tab);
        assert!(matches!(event.kind, TabEventKind::NoteAnchorLost));
    }

    #[tokio::test]
    async fn a_refused_popup_reaches_the_tab_event_stream() {
        let (ctx, session, tab) = with_tab(Timing::default()).await;
        let mut events = ctx.events().unwrap();
        session.event(&tab.0, wire::HostEvent::PopupRefused);
        let event = events.try_recv().unwrap();
        assert_eq!((event.tab, event.kind), (tab, TabEventKind::PopupRefused));
    }

    #[tokio::test]
    async fn a_pick_result_before_the_start_reply_is_not_cancelled_again_on_disconnect() {
        let (ctx, mut session, tab) = with_tab(Timing::default()).await;
        let mut events = ctx.events().unwrap();
        let start = ctx.pick_start(&tab);
        tokio::pin!(start);
        let call = tokio::select! {
            result = &mut start => panic!("pick answered before reaching the host: {result:?}"),
            call = session.next_call() => call.unwrap(),
        };
        drop(call.begin().unwrap());
        session.event(&tab.0, wire::HostEvent::PickCancelled);
        session.reply(call.id, 1, done());
        start.await.unwrap();
        drop(session);
        let event = events.try_recv().unwrap();
        assert_eq!(event.tab, tab);
        assert!(matches!(event.kind, TabEventKind::PickCancelled));
        assert!(matches!(
            events.try_recv(),
            Err(broadcast::error::TryRecvError::Empty)
        ));
    }

    #[tokio::test]
    async fn a_pick_can_start_after_the_previous_caller_gives_up() {
        let (ctx, mut session, tab) = with_tab(Timing::default()).await;
        let mut events = ctx.events().unwrap();
        let mut abandoned = Box::pin(ctx.pick_start(&tab));
        let call = tokio::select! {
            result = &mut abandoned => panic!("pick answered before reaching the host: {result:?}"),
            call = session.next_call() => call.unwrap(),
        };
        drop(call.begin().unwrap());
        drop(abandoned);

        let start = ctx.pick_start(&tab);
        tokio::pin!(start);
        let call = tokio::select! {
            result = &mut start => panic!("retry answered before reaching the host: {result:?}"),
            call = session.next_call() => call.unwrap(),
        };
        drop(call.begin().unwrap());
        session.reply(call.id, 1, done());
        start.await.unwrap();
        drop(session);
        let event = events.try_recv().unwrap();
        assert_eq!(event.tab, tab);
        assert!(matches!(event.kind, TabEventKind::PickCancelled));
    }

    #[tokio::test]
    async fn a_crashed_page_is_told_until_the_next_document() {
        let (ctx, session, tab) = with_tab(Timing::default()).await;
        let url = ctx.tab_info(&tab).await.unwrap().url;
        session.event(&tab.0, wire::HostEvent::Crashed);
        assert!(ctx.crashed(&tab).await.unwrap());
        assert_eq!(ctx.tab_info(&tab).await.unwrap().url, url);
        let committed = wire::HostEvent::Committed {
            url,
            revision_hint: 4,
            can_go_back: false,
            can_go_forward: false,
            initiator: None,
        };
        session.event(&tab.0, committed);
        assert!(!ctx.crashed(&tab).await.unwrap());
    }

    #[tokio::test]
    async fn same_document_history_updates_flags_at_the_same_revision() {
        let (ctx, session, tab) = with_tab(Timing::default()).await;
        session.event(
            &tab.0,
            wire::HostEvent::Committed {
                url: "http://a/#fragment".into(),
                revision_hint: 4,
                can_go_back: true,
                can_go_forward: false,
                initiator: None,
            },
        );
        let before = ctx.tab_info(&tab).await.unwrap();
        session.event(
            &tab.0,
            wire::HostEvent::UrlChanged {
                url: "http://a/".into(),
                can_go_back: Some(false),
                can_go_forward: Some(true),
            },
        );
        let after = ctx.tab_info(&tab).await.unwrap();
        assert_eq!(
            (after.url.as_str(), after.revision),
            ("http://a/", before.revision)
        );
        assert!(!after.can_go_back && after.can_go_forward, "{after:?}");
        session.event(
            &tab.0,
            wire::HostEvent::UrlChanged {
                url: "http://a/#legacy".into(),
                can_go_back: None,
                can_go_forward: None,
            },
        );
        let legacy = ctx.tab_info(&tab).await.unwrap();
        assert_eq!(
            (legacy.url.as_str(), legacy.revision),
            ("http://a/#legacy", before.revision)
        );
        assert!(!legacy.can_go_back && legacy.can_go_forward, "{legacy:?}");
    }

    /// Stats list each tab as loaded until its host view sleeps, with no
    /// heap figure, and read nothing from the host.
    #[tokio::test]
    async fn stats_list_each_tab_loaded_until_its_view_sleeps() {
        let (ctx, session, tab) = with_tab(Timing::default()).await;
        let loaded = |loaded| TabStats {
            loaded,
            js_heap_used_bytes: None,
            js_heap_total_bytes: None,
        };
        assert_eq!(
            ctx.tab_stats().await.unwrap(),
            vec![(tab.clone(), loaded(true))]
        );
        session.event(
            &tab.0,
            wire::HostEvent::View {
                state: wire::ViewState::Asleep,
            },
        );
        assert_eq!(
            ctx.tab_stats().await.unwrap(),
            vec![(tab.clone(), loaded(false))]
        );
        session.event(
            &tab.0,
            wire::HostEvent::View {
                state: wire::ViewState::Mounted,
            },
        );
        assert_eq!(
            ctx.tab_stats().await.unwrap(),
            vec![(tab.clone(), loaded(true))]
        );
        drop(session);
        assert_eq!(
            ctx.tab_stats().await.unwrap(),
            vec![(tab, loaded(false))],
            "the view went with its host"
        );
    }

    /// #878: only a host that puts idle tabs to rest is asked to keep them
    /// awake, and not while a call uses the tab already.
    #[tokio::test]
    async fn a_host_that_freezes_is_asked_to_keep_its_tabs_awake() {
        let (ctx, mut plain, tab) = with_tab(Timing::default()).await;
        ctx.keep_awake();
        ctx.wake(&tab).await.unwrap();
        assert!(written(&mut plain).await.is_none());

        drop(plain);
        let names = ["open", "snapshot", "tab_order", "freeze"].map(String::from);
        let mut host = ctx.attach("firefox", &names).unwrap();
        let (reopen, _) = written(&mut host).await.unwrap();
        host.reply(reopen, 1, done());
        ctx.keep_awake();
        let (wake, op) = written(&mut host).await.unwrap();
        assert_eq!(op, wire::HostOp::Wake);
        ctx.keep_awake();
        assert!(written(&mut host).await.is_none(), "asked twice");
        host.reply(wake, 1, done());

        // A person takes the tab while its page hangs: neither they nor the
        // live view wait for the call that hangs too.
        let stuck = snapshotting(&ctx, &tab);
        let (_, op) = written(&mut host).await.unwrap();
        assert!(matches!(op, wire::HostOp::Snapshot { .. }), "{op:?}");
        ctx.wake(&tab).await.unwrap();
        let (_, op) = written(&mut host).await.unwrap();
        assert_eq!(op, wire::HostOp::Wake);
        stuck.abort();
    }

    /// A host from before `extend` drops its connection over a click that has
    /// it, so it gets a plain one.
    #[tokio::test]
    async fn only_a_host_that_declares_pick_extend_gets_an_extended_click() {
        let (ctx, first, tab) = with_tab(Timing::default()).await;
        drop(first);
        for declares in [false, true] {
            let mut names = vec!["open".to_owned(), "drive".to_owned()];
            names.extend(declares.then(|| "pick_extend".to_owned()));
            let mut host = ctx.attach("chromium", &names).unwrap();
            let (reopen, _) = written(&mut host).await.unwrap();
            host.reply(reopen, 1, done());
            let driving = tokio::spawn({
                let (ctx, tab) = (ctx.clone(), tab.clone());
                let at = [1., 2.];
                let click = DriveInput::Click {
                    at,
                    count: 1,
                    extend: true,
                };
                async move { ctx.drive(&tab, &click).await }
            });
            let (call, op) = written(&mut host).await.unwrap();
            let wire::HostOp::Drive {
                input: wire::DriveInput::Click { extend, .. },
                ..
            } = op
            else {
                panic!("{op:?}");
            };
            assert_eq!(extend, declares);
            host.reply(call, 1, done());
            driving.await.unwrap().unwrap();
        }
    }

    /// A host from before `press` would click the left button for the middle
    /// one, so it gets no such click, and none with keys.
    #[tokio::test]
    async fn only_a_host_that_declares_drive_press_gets_keys_and_the_middle_button() {
        let (ctx, first, tab) = with_tab(Timing::default()).await;
        drop(first);
        let click = DriveInput::Click {
            at: [1., 2.],
            count: 1,
            extend: false,
        };
        let middle = Press {
            middle: true,
            ..Press::default()
        };
        let keys = Press {
            platform: true,
            shift: true,
            ..Press::default()
        };
        for declares in [false, true] {
            let mut names = vec!["open".to_owned(), "drive".to_owned()];
            names.extend(declares.then(|| "drive_press".to_owned()));
            let mut host = ctx.attach("firefox", &names).unwrap();
            let (reopen, _) = written(&mut host).await.unwrap();
            host.reply(reopen, 1, done());
            for (press, reaches) in [(middle, declares), (keys, true)] {
                let driving = tokio::spawn({
                    let (ctx, tab, click) = (ctx.clone(), tab.clone(), click.clone());
                    async move { ctx.drive_press(&tab, &click, press, false).await }
                });
                if !reaches {
                    let refused = driving.await.unwrap().unwrap_err();
                    let missing = EngineError::Unsupported(Capability::DrivePress);
                    assert_eq!(refused.to_string(), missing.to_string());
                    continue;
                }
                let (call, op) = written(&mut host).await.unwrap();
                let wire::HostOp::Drive { press: sent, .. } = op else {
                    panic!("{op:?}");
                };
                let wanted = wire::Press {
                    middle: press.middle,
                    platform: press.platform,
                    shift: press.shift,
                    key: press.key,
                };
                let plain = wire::Press::default();
                assert_eq!(sent, if declares { wanted } else { plain });
                host.reply(call, 1, done());
                driving.await.unwrap().unwrap();
            }
        }
    }

    /// Nobody waits for a wake, so one whose time ran out in the queue must
    /// not count as a call that uses the tab.
    #[tokio::test]
    async fn an_expired_wake_keeps_no_later_one_back() {
        let timing = Timing {
            deadline: Duration::from_millis(50),
            ..Timing::default()
        };
        let (ctx, first, tab) = with_tab(timing).await;
        drop(first);
        let names = ["open", "tab_order", "freeze"].map(String::from);
        let mut host = ctx.attach("firefox", &names).unwrap();
        let (reopen, _) = written(&mut host).await.unwrap();
        host.reply(reopen, 1, done());
        ctx.wake(&tab).await.unwrap();
        tokio::time::sleep(Duration::from_millis(100)).await;
        assert!(written(&mut host).await.is_none(), "sent too late");
        // Nor one that the writer had taken by then.
        ctx.keep_awake();
        let late = host.next_call().await.unwrap();
        tokio::time::sleep(Duration::from_millis(100)).await;
        assert!(late.remaining().is_none());
        late.skip();
        ctx.keep_awake();
        let (_, op) = written(&mut host).await.unwrap();
        assert_eq!(op, wire::HostOp::Wake);
    }

    /// Two calls on a sleeping tab wake it once: the second waits for the
    /// first wake instead of reloading the view again.
    #[tokio::test]
    async fn concurrent_calls_on_a_sleeping_tab_wake_it_once() {
        let (ctx, mut session, tab) = with_tab(Timing::default()).await;
        session.event(
            &tab.0,
            wire::HostEvent::View {
                state: wire::ViewState::Asleep,
            },
        );
        let snap = |ctx: Arc<HostedContext>, tab: TabId| async move { ctx.snapshot(&tab).await };
        let a = tokio::spawn(snap(ctx.clone(), tab.clone()));
        let b = tokio::spawn(snap(ctx.clone(), tab.clone()));
        let wake = session.next_call().await.unwrap();
        assert_eq!(wake.call, wire::HostOp::Wake);
        let url = "http://a/".to_owned();
        session.reply(
            wake.id,
            2,
            wire::HostOutcome::Result(wire::HostResult::Reloaded { url: url.clone() }),
        );
        for _ in 0..2 {
            let call = session.next_call().await.unwrap();
            assert_eq!(
                call.call,
                wire::HostOp::Snapshot {
                    root: None,
                    show_revealed_passwords: None
                },
                "woken twice"
            );
            let content = wire::HostResult::Snapshot {
                held: None,
                url: url.clone(),
                content: String::new(),
            };
            session.reply(call.id, 2, wire::HostOutcome::Result(content));
        }
        a.await.unwrap().unwrap();
        b.await.unwrap().unwrap();
    }

    /// An open the host refuses is gone as soon as the refusal arrives: a
    /// host that attaches before the caller resumes is not told to open it.
    #[tokio::test]
    async fn a_refused_open_is_not_reopened_by_the_next_host() {
        let ctx = Arc::new(HostedContext::new(Timing::default()));
        let mut first = ctx.attach("webkit", &["open".into()]).unwrap();
        let opening = tokio::spawn({
            let ctx = ctx.clone();
            async move { ctx.open_tab(Some("http://a/")).await }
        });
        let call = first.next_call().await.unwrap();
        assert!(call.begin().is_some());
        let refused = wire::ErrorBody {
            code: wire::ErrorCode::NavigationFailed,
            message: "refused".into(),
        };
        // Refused and gone before the caller runs again: this test's
        // runtime is single-threaded, so `opening` is not polled in between.
        first.reply(call.id, 0, wire::HostOutcome::Error(refused));
        drop(first);
        let mut second = ctx.attach("webkit", &["open".into()]).unwrap();
        let orphan = tokio::time::timeout(Duration::from_millis(100), second.next_call()).await;
        assert!(orphan.is_err(), "the new host was told to open: {orphan:?}");
        assert!(opening.await.unwrap().is_err());
        assert!(ctx.list_tabs().await.unwrap().is_empty());
    }

    /// A reopen the host answers with `outcome_unknown` may have opened the
    /// view: the tab stays.
    #[tokio::test]
    async fn a_reopen_the_host_calls_unknown_keeps_its_tab() {
        let (ctx, first, _tab) = with_tab(Timing::default()).await;
        drop(first);
        let mut second = ctx.attach("webkit", &["open".into()]).unwrap();
        let reopen = second.next_call().await.unwrap();
        assert!(matches!(reopen.call, wire::HostOp::OpenTab { .. }));
        let unknown = wire::ErrorBody {
            code: wire::ErrorCode::OutcomeUnknown,
            message: "lost".into(),
        };
        second.reply(reopen.id, 0, wire::HostOutcome::Error(unknown));
        assert_eq!(ctx.list_tabs().await.unwrap().len(), 1);
    }

    /// #21: a kept tab whose site is down when a new host attaches stays
    /// listed with its URL, and the next call that needs it tries again.
    #[tokio::test]
    async fn a_kept_tab_that_cannot_load_is_tried_again() {
        let error = |code| {
            wire::HostOutcome::Error(wire::ErrorBody {
                code,
                message: "offline".into(),
            })
        };
        let failed = || error(wire::ErrorCode::NavigationFailed);
        let ctx = Arc::new(HostedContext::new(Timing::default()));
        let saved = ("https://a.test/".to_owned(), "A".to_owned());
        ctx.restore([saved.clone(), saved.clone(), saved]);
        let mut host = ctx
            .attach("webkit", &["open".into(), "navigate".into()])
            .unwrap();
        for outcome in [failed(), failed(), error(wire::ErrorCode::Timeout)] {
            let reopen = host.next_call().await.unwrap();
            host.reply(reopen.id, 0, outcome);
        }
        let tabs = ctx.list_tabs().await.unwrap();
        assert_eq!(tabs.len(), 3);
        assert_eq!(tabs[0].1.url, "https://a.test/");
        let [first, second, third] = [0, 1, 2].map(|i| tabs[i].0.clone());

        // Still offline, then back.
        for (outcome, works) in [(failed(), false), (done(), true)] {
            let reload = tokio::spawn({
                let (ctx, tab) = (ctx.clone(), first.clone());
                async move { ctx.reload(&tab).await }
            });
            let open = host.next_call().await.unwrap();
            assert!(
                matches!(open.call, wire::HostOp::OpenTab { url: Some(ref u) }
                if u == "https://a.test/")
            );
            assert!(open.begin().is_some());
            host.reply(open.id, 1, outcome);
            if works {
                let reloads = host.next_call().await.unwrap();
                assert_eq!(reloads.call, wire::HostOp::Reload);
                assert!(reloads.begin().is_some());
                host.reply(reloads.id, 1, done());
            }
            assert_eq!(reload.await.unwrap().is_ok(), works);
            assert_eq!(ctx.list_tabs().await.unwrap().len(), 3);
        }
        // The host has no view of it to close.
        ctx.close_tab(&second).await.unwrap();

        // A page that opens a dialog as it loads has one.
        let reload = tokio::spawn({
            let (ctx, tab) = (ctx.clone(), third.clone());
            async move { ctx.reload(&tab).await }
        });
        let open = host.next_call().await.unwrap();
        assert!(open.begin().is_some());
        let dialog = wire::HostDialog {
            kind: wire::DialogKind::Alert,
            message: "hi".into(),
            default_prompt: None,
            url: None,
            id: None,
        };
        host.event(&third.0, wire::HostEvent::DialogOpened { dialog });
        host.reply(open.id, 1, error(wire::ErrorCode::DialogOpen));
        assert!(reload.await.unwrap().is_err());
        let closing = tokio::spawn({
            let ctx = ctx.clone();
            async move { ctx.close_tab(&third).await }
        });
        let close = host.next_call().await.unwrap();
        assert_eq!(close.call, wire::HostOp::CloseTab);
        assert!(close.begin().is_some());
        host.reply(close.id, 1, done());
        closing.await.unwrap().unwrap();
        assert_eq!(ctx.list_tabs().await.unwrap().len(), 1);
    }

    /// A person can answer a dialog before the host answers the call it
    /// ended: the call still ran or was refused, as the host says.
    #[tokio::test]
    async fn a_dialog_closed_before_the_answer_still_decides_it() {
        for refused in [false, true] {
            let ctx = Arc::new(HostedContext::new(Timing::default()));
            let mut host = ctx
                .attach("webkit", &["open".into(), "navigate".into()])
                .unwrap();
            let opening = tokio::spawn({
                let ctx = ctx.clone();
                async move { ctx.open_tab(Some("http://a/")).await }
            });
            let open = host.next_call().await.unwrap();
            assert!(open.begin().is_some());
            host.reply(open.id, 1, done());
            let tab = opening.await.unwrap().unwrap();
            let reload = tokio::spawn({
                let (ctx, tab) = (ctx.clone(), tab.clone());
                async move { ctx.reload(&tab).await }
            });
            let call = host.next_call().await.unwrap();
            assert!(call.begin().is_some());
            let dialog = wire::HostDialog {
                kind: wire::DialogKind::Alert,
                message: "hi".into(),
                default_prompt: None,
                url: None,
                id: None,
            };
            host.event(&tab.0, wire::HostEvent::DialogOpened { dialog });
            host.event(&tab.0, wire::HostEvent::DialogClosed);
            let open = wire::HostOutcome::Error(wire::ErrorBody {
                code: wire::ErrorCode::DialogOpen,
                message: "open".into(),
            });
            host.answer(call.id, 1, refused, open);
            let ended = reload.await.unwrap();
            assert!(
                match &ended {
                    Err(EngineError::DialogOpen(d)) => refused && d.message == "hi",
                    Err(EngineError::DialogOpened(d)) => !refused && d.message == "hi",
                    _ => false,
                },
                "refused {refused}: {ended:?}"
            );
        }
    }

    /// #815: the host compares the number with the dialog it has open, which
    /// may have replaced the one the answer is for.
    #[tokio::test]
    async fn an_answer_names_the_dialog_the_host_reported_last() {
        let ctx = Arc::new(HostedContext::new(Timing::default()));
        let caps = ["open".into(), "dialogs".into()];
        let mut host = ctx.attach("webkit", &caps).unwrap();
        let opening = tokio::spawn({
            let ctx = ctx.clone();
            async move { ctx.open_tab(Some("http://a/")).await }
        });
        let open = host.next_call().await.unwrap();
        host.reply(open.id, 1, done());
        let tab = opening.await.unwrap().unwrap();
        let opened = |id| wire::HostEvent::DialogOpened {
            dialog: wire::HostDialog {
                kind: wire::DialogKind::Alert,
                message: "hi".into(),
                default_prompt: None,
                url: None,
                id,
            },
        };
        async fn named(
            ctx: &Arc<HostedContext>,
            host: &mut HostSession,
            tab: &TabId,
        ) -> Option<u64> {
            let answering = tokio::spawn({
                let (ctx, tab) = (ctx.clone(), tab.clone());
                async move { ctx.answer_dialog(&tab, true, None).await }
            });
            let call = host.next_call().await.unwrap();
            let wire::HostOp::AnswerDialog { dialog, .. } = call.call else {
                panic!("{:?}", call.call)
            };
            let none = wire::ErrorBody {
                code: wire::ErrorCode::NoDialog,
                message: "none".into(),
            };
            host.reply(call.id, 1, wire::HostOutcome::Error(none));
            assert!(matches!(
                answering.await.unwrap(),
                Err(EngineError::NoDialog(_))
            ));
            dialog
        }
        host.event(&tab.0, opened(Some(7)));
        assert_eq!(named(&ctx, &mut host, &tab).await, Some(7));
        // It closed, and the event of the one that replaced it is on its way.
        host.event(&tab.0, opened(Some(8)));
        host.event(&tab.0, wire::HostEvent::DialogClosed);
        assert_eq!(named(&ctx, &mut host, &tab).await, Some(8));

        // The person's answer names it too, and one for an earlier dialog
        // never leaves.
        host.event(&tab.0, opened(Some(9)));
        let (seen, _) = ctx.identified_dialog(&tab).await.unwrap().unwrap();
        let late = ctx.answer_identified_dialog(&tab, seen - 1, true, None);
        assert!(matches!(late.await, Err(EngineError::NoDialog(_))));
        let answering = tokio::spawn({
            let (ctx, tab) = (ctx.clone(), tab.clone());
            async move { ctx.answer_identified_dialog(&tab, seen, true, None).await }
        });
        let call = host.next_call().await.unwrap();
        assert!(matches!(
            call.call,
            wire::HostOp::AnswerDialog {
                dialog: Some(9),
                ..
            }
        ));
        host.reply(call.id, 1, done());
        answering.await.unwrap().unwrap();

        // An older host numbers none, and the next host has its own numbers.
        host.event(&tab.0, opened(None));
        assert_eq!(named(&ctx, &mut host, &tab).await, None);
        host.event(&tab.0, opened(Some(10)));
        drop(host);
        let mut host = ctx.attach("webkit", &caps).unwrap();
        let reopen = host.next_call().await.unwrap();
        host.reply(reopen.id, 1, done());
        assert_eq!(named(&ctx, &mut host, &tab).await, None);
    }

    /// A tab the host closed is gone when the answer arrives: a host that
    /// attaches before the caller resumes is not told to open it.
    #[tokio::test]
    async fn a_closed_tab_is_not_reopened_by_the_next_host() {
        let (ctx, mut first, tab) = with_tab(Timing::default()).await;
        let closing = tokio::spawn({
            let ctx = ctx.clone();
            let tab = tab.clone();
            async move { ctx.close_tab(&tab).await }
        });
        let call = first.next_call().await.unwrap();
        assert_eq!(call.call, wire::HostOp::CloseTab);
        assert!(call.begin().is_some());
        first.reply(call.id, 0, done());
        drop(first);
        let mut second = ctx.attach("webkit", &["open".into()]).unwrap();
        let orphan = tokio::time::timeout(Duration::from_millis(100), second.next_call()).await;
        assert!(orphan.is_err(), "the new host was told to open: {orphan:?}");
        closing.await.unwrap().unwrap();
        assert!(ctx.list_tabs().await.unwrap().is_empty());
    }

    /// A host that answers an open with `outcome_unknown` may have opened
    /// the view: the tab stays.
    #[tokio::test]
    async fn an_open_the_host_calls_unknown_keeps_its_tab() {
        let ctx = Arc::new(HostedContext::new(Timing::default()));
        let mut session = ctx.attach("webkit", &["open".into()]).unwrap();
        let opening = tokio::spawn({
            let ctx = ctx.clone();
            async move { ctx.open_tab(Some("http://a/")).await }
        });
        let call = session.next_call().await.unwrap();
        let unknown = wire::ErrorBody {
            code: wire::ErrorCode::OutcomeUnknown,
            message: "lost".into(),
        };
        session.reply(call.id, 0, wire::HostOutcome::Error(unknown));
        let err = opening.await.unwrap().unwrap_err();
        assert!(matches!(err, EngineError::OutcomeUnknown(_)), "{err}");
        assert_eq!(ctx.list_tabs().await.unwrap().len(), 1);
    }

    /// A change whose caller timed out before the host's connection wrote
    /// it never left: it says so, and is not delivered late with a fresh
    /// deadline.
    #[tokio::test]
    async fn an_unwritten_call_is_not_delivered_after_its_deadline() {
        let (ctx, mut session, tab) = with_tab(timing(50, 10_000)).await;
        let err = ctx.navigate(&tab, "http://b/").await.unwrap_err();
        assert!(matches!(err, EngineError::HostUnavailable(_)), "{err}");
        let late = tokio::time::timeout(Duration::from_millis(100), session.next_call()).await;
        assert!(late.is_err(), "the timed-out call was delivered: {late:?}");
    }

    /// An answer's revision means what it meant to the host that gave it,
    /// also when a reattach raises the tab's base before the caller runs.
    #[tokio::test]
    async fn a_revision_is_translated_with_the_base_of_the_host_that_answered() {
        let (ctx, mut session, tab) = with_tab(Timing::default()).await;
        let snapshot = tokio::spawn({
            let ctx = ctx.clone();
            let tab = tab.clone();
            async move { ctx.snapshot(&tab).await }
        });
        let call = session.next_call().await.unwrap();
        let content = wire::HostResult::Snapshot {
            held: None,
            url: "http://a/".into(),
            content: "- button \"B\" [ref=e1]\n".into(),
        };
        session.reply(call.id, 3, wire::HostOutcome::Result(content));
        // Before the caller wakes, the host is replaced.
        drop(session);
        let _next = ctx.attach("webkit", &["open".into()]).unwrap();
        let snap = snapshot.await.unwrap().unwrap();
        assert_eq!(snap.revision, 3, "{snap:?}");
        assert!(snap.text.contains("[ref=e1~0.3]"), "{}", snap.text);
    }

    /// A host that never answers its reopens is dropped like one that misses
    /// any other deadline.
    #[tokio::test]
    async fn a_host_silent_on_its_reopens_is_dropped() {
        let (ctx, session, _tab) = with_tab(timing(40, 40)).await;
        drop(session);
        let second = ctx.attach("webkit", &["open".into()]).unwrap();
        let gone = second.gone();
        let dropped = tokio::time::timeout(Duration::from_secs(2), gone.notified()).await;
        assert!(dropped.is_ok(), "the silent host was never dropped");
    }

    /// An open whose call never left when its host dropped is resolved with
    /// the tab removed, before a replacement host can be told to reopen it.
    #[tokio::test]
    async fn an_open_that_never_left_is_not_reopened_by_the_next_host() {
        let ctx = Arc::new(HostedContext::new(Timing::default()));
        let first = ctx.attach("webkit", &["open".into()]).unwrap();
        let opening = tokio::spawn({
            let ctx = ctx.clone();
            async move { ctx.open_tab(Some("http://a/")).await }
        });
        tokio::task::yield_now().await;
        assert_eq!(ctx.list_tabs().await.unwrap().len(), 1);
        drop(first);
        let mut second = ctx.attach("webkit", &["open".into()]).unwrap();
        let err = opening.await.unwrap().unwrap_err();
        assert!(matches!(err, EngineError::HostUnavailable(_)), "{err}");
        assert!(ctx.list_tabs().await.unwrap().is_empty());
        let orphan = tokio::time::timeout(Duration::from_millis(100), second.next_call()).await;
        assert!(orphan.is_err(), "the new host was told to open: {orphan:?}");
    }

    /// An open that was sent and not answered may have run: it stays, and the
    /// next host opens it.
    #[tokio::test]
    async fn an_open_with_an_unknown_outcome_is_reopened_by_the_next_host() {
        let ctx = Arc::new(HostedContext::new(Timing::default()));
        let mut first = ctx.attach("webkit", &["open".into()]).unwrap();
        let opening = tokio::spawn({
            let ctx = ctx.clone();
            async move { ctx.open_tab(Some("http://a/")).await }
        });
        let call = first.next_call().await.unwrap();
        assert!(call.begin().is_some());
        drop(first);
        let err = opening.await.unwrap().unwrap_err();
        assert!(matches!(err, EngineError::OutcomeUnknown(_)), "{err}");
        assert_eq!(ctx.list_tabs().await.unwrap().len(), 1);
        let mut second = ctx.attach("webkit", &["open".into()]).unwrap();
        let reopen = second.next_call().await.unwrap();
        assert_eq!(
            reopen.call,
            wire::HostOp::OpenTab {
                url: Some("http://a/".into())
            }
        );
    }

    /// The deadline the host is given is what is left when the call is
    /// written; a call the service stopped waiting for is neither written nor
    /// counted as sent.
    #[tokio::test]
    async fn a_call_carries_the_time_left_and_is_not_written_after_it() {
        let (ctx, mut session, tab) = with_tab(timing(200, 10_000)).await;
        let navigating = tokio::spawn({
            let ctx = ctx.clone();
            let tab = tab.clone();
            async move { ctx.navigate(&tab, "http://b/").await }
        });
        let call = session.next_call().await.unwrap();
        tokio::time::sleep(Duration::from_millis(60)).await;
        let left = call.remaining().expect("time left");
        assert!(left < Duration::from_millis(150), "{left:?}");
        // The writer is blocked past the deadline: the caller gives up first.
        let err = navigating.await.unwrap().unwrap_err();
        assert!(matches!(err, EngineError::HostUnavailable(_)), "{err}");
        assert!(call.remaining().is_none());
        assert!(
            call.begin().is_none(),
            "a call the caller took back was begun"
        );
    }

    #[tokio::test]
    async fn overlay_cleanup_is_sent_even_when_the_wait_expires_before_the_write() {
        let (ctx, mut host, tab) = with_tab(timing(50, 10_000)).await;
        // The host hasn't read this call at the point where its caller times out.
        let result = ctx.clear_overlay(&tab, "12").await;
        assert!(
            matches!(result, Err(EngineError::OutcomeUnknown(_))),
            "{result:?}"
        );
        let call = tokio::time::timeout(Duration::from_secs(2), host.next_call())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(call.call, wire::HostOp::ClearOverlay { layer: "12".into() });
        assert_eq!(call.remaining(), Some(Duration::ZERO));
        drop(
            call.begin()
                .expect("the socket writer can still send the clear"),
        );
        assert!(ctx.shared.lock().pending.is_empty());
    }

    /// A tab the host opens unasked is listed and announced under the id the
    /// host chose; an id that could be the service's own, or one in use, is
    /// ignored. It names the opener the host gave when the service has that
    /// tab (#534).
    #[tokio::test]
    async fn a_tab_the_host_opens_unasked_is_listed_under_its_own_id() {
        let (ctx, session, tab) = with_tab(Timing::default()).await;
        let mut seen = ctx.events().unwrap();
        let opened = |opener: Option<&str>| wire::HostEvent::Opened {
            opener: opener.map(str::to_owned),
        };
        session.event("p1", opened(Some(&tab.0)));
        session.event("p2", opened(Some("unknown")));
        // `@` would read as a browser epoch (`popup@1`), and `t1@0` as `t1`.
        for refused in ["t9", &tab.0, "", &"x".repeat(65), "popup@1", "t1@0", "@"] {
            session.event(refused, opened(None));
        }
        let tabs: Vec<(String, Option<String>)> = ctx
            .list_tabs()
            .await
            .unwrap()
            .into_iter()
            .map(|(id, info)| (id.0, info.opener.map(|o| o.0)))
            .collect();
        assert_eq!(
            tabs,
            [
                (tab.0.clone(), None),
                ("p1".to_owned(), Some(tab.0.clone())),
                ("p2".to_owned(), None),
            ]
        );
        for popup in ["p1", "p2"] {
            let event = seen.try_recv().unwrap();
            assert_eq!(
                (event.tab.0.as_str(), event.kind),
                (popup, TabEventKind::Opened)
            );
        }
        assert!(seen.try_recv().is_err(), "one announcement each");
    }

    /// A reopen still queued for a tab that goes away is taken back with it:
    /// no host is told to open a tab that no longer exists.
    #[tokio::test]
    async fn removing_a_tab_retracts_its_queued_reopen() {
        let (ctx, session, tab) = with_tab(Timing::default()).await;
        drop(session);
        let mut second = ctx.attach("webkit", &["open".into()]).unwrap();
        // The reopen is queued; the tab closes before the host reads it.
        second.event(&tab.0, wire::HostEvent::Closed);
        assert!(ctx.list_tabs().await.unwrap().is_empty());
        let orphan = tokio::time::timeout(Duration::from_millis(100), second.next_call()).await;
        assert!(orphan.is_err(), "the host was told to open: {orphan:?}");
    }

    /// An open abandoned by its caller removes its pending call and its tab in
    /// one step: a host that attaches right after is told of neither.
    #[tokio::test]
    async fn an_abandoned_open_leaves_neither_call_nor_tab() {
        let ctx = Arc::new(HostedContext::new(Timing::default()));
        let _first = ctx.attach("webkit", &["open".into()]).unwrap();
        let opening = tokio::spawn({
            let ctx = ctx.clone();
            async move { ctx.open_tab(Some("http://a/")).await }
        });
        tokio::task::yield_now().await;
        assert_eq!(ctx.list_tabs().await.unwrap().len(), 1);
        opening.abort();
        let _ = opening.await;
        assert!(ctx.list_tabs().await.unwrap().is_empty());
        assert!(ctx.shared.lock().pending.is_empty());
    }

    /// An open whose caller already took its call back, but whose cleanup has
    /// not run yet, is unsent when the host goes: its tab is removed then, so
    /// no replacement can be told to reopen it.
    #[tokio::test]
    async fn a_cancelled_open_is_unsent_when_the_host_drops_first() {
        let ctx = Arc::new(HostedContext::new(Timing::default()));
        let first = ctx.attach("webkit", &["open".into()]).unwrap();
        let opening = tokio::spawn({
            let ctx = ctx.clone();
            async move { ctx.open_tab(Some("http://a/")).await }
        });
        tokio::task::yield_now().await;
        // The caller's guard has cancelled the claim and not yet locked.
        for p in ctx.shared.lock().pending.values() {
            p.claim.cancel();
        }
        drop(first);
        assert!(ctx.list_tabs().await.unwrap().is_empty());
        let mut second = ctx.attach("webkit", &["open".into()]).unwrap();
        let orphan = tokio::time::timeout(Duration::from_millis(100), second.next_call()).await;
        assert!(orphan.is_err(), "the new host was told to open: {orphan:?}");
        let _ = opening.await;
    }

    /// A call that timed out unwritten leaves no payload behind: the queue
    /// holds ids, and the call itself goes with its caller.
    #[tokio::test]
    async fn a_given_up_call_frees_its_payload() {
        let (ctx, _session, tab) = with_tab(timing(40, 10_000)).await;
        let paste = "z".repeat(1 << 20);
        let err = ctx.type_text(&tab, "e1~0.1", &paste).await.unwrap_err();
        assert!(matches!(err, EngineError::HostUnavailable(_)), "{err}");
        assert!(ctx.shared.lock().pending.is_empty());
    }

    #[test]
    fn scoped_refs_name_the_document_that_issued_them() {
        let snap = "- button \"a [ref=e9]\" [ref=e1]\n  - textbox \"T\" [ref=e2]: \"x [ref=e7]\"\n";
        assert_eq!(
            scope_snapshot(snap, "~2.3"),
            "- button \"a [ref=e9]\" [ref=e1~2.3]\n  - textbox \"T\" [ref=e2~2.3]: \"x [ref=e7]\"\n"
        );
        assert_eq!(resolve_ref("e1~2.3", "~2.3").unwrap(), "e1");
        assert!(matches!(
            resolve_ref("e1", "~2.3"),
            Err(EngineError::UnknownRef(_))
        ));
        assert!(matches!(
            resolve_ref("e1~1.3", "~2.3"),
            Err(EngineError::StaleRef(_))
        ));
        assert!(matches!(
            resolve_ref("e1~2.2", "~2.3"),
            Err(EngineError::StaleRef(_))
        ));
    }
}
