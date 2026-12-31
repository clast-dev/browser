//! The browser service: an engine shared by every client on a local socket.
//! Each workspace token reaches one workspace, which is one engine context
//! with its own state and lock; the owner token only creates workspaces. No
//! engine protocol is ever exposed. The workspaces share one browser
//! process, or, with [`Service::set_session_browsers`], each session has a
//! browser of its own whose profile keeps its site data (#48).
//!
//! A service made [unstarted](Service::unstarted) starts a browser on the
//! first call that needs one; creating a workspace does not. A browser can
//! end and come back: when it crashes, or sleeps after its workspaces were
//! idle with no tab loaded ([`Service::sleep_idle_browser`]), the next call
//! starts another through [`Config::relaunch`] (or the session's own
//! launcher) and gives each of its workspaces a new context there. Tab ids
//! of a workspace's earlier browsers stay retired.

use std::borrow::Cow;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::future::Future;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use base64::Engine as _;
use clast_browser_engine::certificate_hosts::CertificateHostChange;
use clast_browser_engine::request_rules::RuleChange;
use clast_browser_engine::test_setup::SetupChange;
use clast_browser_engine::{
    BodyContent, Capability, Carried, Chord, Context, Cookie, CookieKey, DynContext, DynEngine,
    Engine, EngineError, InspectTarget, LoginBinding, PageScriptValue, PointFrame, Pointer,
    Refusal, TabId, TabInfo, TrafficPoint,
};
use clast_browser_os::local::{self, Listener, ReadHalf, WriteHalf};
use clast_browser_protocol::settings::{self, Key, Setting};
use clast_browser_protocol::{AnchorLookup, AnchorMatch, ElementAnchor, SECRET_MARK};
use clast_browser_protocol::{
    Area, BUILD_ID, Bounds, BrowserMode, ClientMessage, ConsoleLog, ConsoleMessage, Dialog,
    DialogKind, ErrorBody, ErrorCode, JoinRole, Joinable, JournalAgent, Level, LoginField, Notice,
    Op, Outcome, PROTOCOL_MIN, PROTOCOL_VERSION, Provenance, Reply, ReplyIdentity, ResponseBody,
    Role, ServerMessage, SessionInfo, Snapshot, TabEntry, TestSetup, Untrusted, Usage,
    WorkspaceEngine, monotonic_now_ms,
};
use clast_browser_protocol::{BrowserStats, ProcessStats, SessionStats, Stats, TabStats};
use clast_browser_protocol::{
    Contributor, LoadTimings, LongTask, Recording, SecretValue, TraceSummary,
};
use clast_browser_protocol::{
    DriveInput, ElementShot, FrameFormat, Gesture, InputPath, Origin, Press, Unit,
};
use clast_browser_protocol::{
    Event, EvidenceHandle, EvidenceKind, Extracted, FailedStep, Target, WorkflowReport,
};
use clast_browser_protocol::{
    MarkerOutline, Note, NoteAnswer, NoteMarkers, NoteStatus, NoteStatus as S,
};
use clast_browser_protocol::{
    PAGE_SCRIPT_DEFAULT_TIMEOUT_MS, PAGE_SCRIPT_MAX_TIMEOUT_MS, PAGE_SCRIPT_MIN_TIMEOUT_MS,
    PageScriptOutcome, PageScriptResult,
};
use clast_browser_protocol::{WatchedDialog, WatchedDialogAnswer, WorkspaceCapabilities};
use sha2::{Digest, Sha256};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::sync::{OwnedSemaphorePermit, RwLock, Semaphore, broadcast};

mod activation;
mod admission;
mod anchors;
mod app_requests;
mod baselines;
mod browser_app;
mod claims;
pub mod daemon;
mod decoded;
mod dev_servers;
mod firefox_files;
mod firefox_host;
mod firefox_stats;
mod held;
mod history;
mod holds;
mod hosted;
mod human;
mod identity;
mod inspect;
mod install;
mod journal;
mod lease;
mod saved;
mod usage;

pub use admission::{MemoryReading, SessionLimits};
pub use install::{Installer, Progress};
mod marks;
mod notes;
mod overlays;
mod pairing;
mod profile;
mod receipts;
mod redact;
mod scope;
mod screen;
mod scripts;
mod secrets;
mod sessions;
mod signin;
mod site_brief;
mod spaces;
mod tab_lifecycle;
mod test_sign_in;
mod traffic;
mod uploads;
mod v4;
mod webkit_host;
mod workflow;

use clast_browser_engine_hosted::{HostedContext, Timing};
use hosted::Ctx;

/// Longest accepted message line from an authenticated client.
const MAX_LINE: u64 = 1 << 20;
/// Requests a claims connection runs before it sends the events due.
const CLAIM_BATCH: usize = 16;

/// Longest line from a host: its replies carry page captures (a full-page
/// screenshot is base64 in one line), where a client's request is small.
const MAX_HOST_LINE: u64 = 64 << 20;

/// Before `hello` succeeds a peer is unknown. Its first line is capped at
/// [`MAX_HELLO`], it must arrive within [`HANDSHAKE_TIMEOUT`], and at most
/// [`MAX_HANDSHAKES`] peers may be in that state at once; further peers are
/// closed at once. Unauthenticated peers can hold at most
/// `MAX_HANDSHAKES * MAX_HELLO` (512 KiB) of buffer between them.
const MAX_HELLO: u64 = 8 << 10;
const HANDSHAKE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(5);
const MAX_HANDSHAKES: usize = 64;

/// Response body size when the client names none, and the most it may ask
/// for: a reply is one line the client must buffer whole (up to about six
/// times this, once JSON escapes control characters).
const DEFAULT_BODY: u64 = 64 << 10;
const MAX_BODY: u64 = 1 << 20;
/// The same for how many messages `NetworkMessages` returns.
const DEFAULT_MESSAGES: u64 = 50;
const MAX_MESSAGES: u64 = 500;

/// Longest a workflow spends capturing its evidence after its last step.
const CAPTURE_TIME: Duration = Duration::from_secs(10);

/// Files the service writes for a workspace, each kind in its own
/// directory under the state directory.
#[derive(Debug, Clone, Copy)]
enum Kind {
    Trace,
    Recording,
}

impl Kind {
    fn dir(self) -> &'static str {
        match self {
            Kind::Trace => "traces",
            Kind::Recording => "recordings",
        }
    }

    fn prefix(self) -> &'static str {
        match self {
            Kind::Trace => "trace",
            Kind::Recording => "recording",
        }
    }

    fn extension(self) -> &'static str {
        match self {
            Kind::Trace => "json",
            Kind::Recording => "mov",
        }
    }

    /// Files kept per workspace; a new one deletes that workspace's oldest
    /// beyond this.
    fn kept(self) -> usize {
        match self {
            Kind::Trace => 16,
            Kind::Recording => 8,
        }
    }
}

/// Starts a browser: the first one, or a new one after the last ended.
pub type Relaunch = Box<
    dyn Fn() -> Pin<Box<dyn Future<Output = clast_browser_engine::Result<DynEngine>> + Send>>
        + Send
        + Sync,
>;

pub struct Config {
    /// The state directory, holding live settings and the trace and recording directories.
    pub files_dir: PathBuf,
    /// Cap on loaded tabs for each workspace ([`Context::set_max_loaded_tabs`]).
    pub max_loaded_tabs: Option<usize>,
    /// Starts a browser when none runs: the first one of an
    /// [unstarted](Service::unstarted) service, and a new one after the
    /// last ended. Without it, a service whose browser crashed answers
    /// every call with an error.
    pub relaunch: Option<Relaunch>,
    /// The effective settings, as [`Op::Settings`] reports them.
    pub settings: Vec<Setting>,
}

/// Starts and removes the browser of each session, for a service whose
/// sessions each have their own ([`Service::set_session_browsers`]).
pub struct SessionBrowsers {
    /// Starts a browser on the profile its earlier ones left, or on a new
    /// one.
    pub launch: LaunchSession,
    /// Deletes session `id`'s profile, if it has one; none of its browsers
    /// runs. Fails with why it could not.
    pub remove: RemoveSession,
}

/// Starts a session's browser on the profile it is given.
pub type LaunchSession = Box<
    dyn Fn(
            Profile<'_>,
        ) -> Pin<Box<dyn Future<Output = clast_browser_engine::Result<DynEngine>> + Send>>
        + Send
        + Sync,
>;

/// Where a session's browser keeps its site data.
pub enum Profile<'a> {
    /// Of the session with this id; it goes when the session ends.
    Session(&'a str),
    /// Of the person's own tabs ([`Op::CreatePersonWorkspace`]); it stays.
    Person,
}

/// Deletes the profile of the session it is given.
pub type RemoveSession =
    Box<dyn Fn(&str) -> Pin<Box<dyn Future<Output = Result<(), String>> + Send>> + Send + Sync>;

pub struct Service {
    /// Each browser slot by what it serves: [`SHARED`] by every workspace,
    /// or a session id for that session's own browser.
    browsers: std::sync::Mutex<HashMap<String, Arc<tokio::sync::Mutex<Slot>>>>,
    /// The generation the next browser started gets; unique across slots.
    next_generation: std::sync::atomic::AtomicU64,
    /// Set when each session has its own browser.
    session_browsers: std::sync::OnceLock<SessionBrowsers>,
    /// Set by [`Service::close_browsers`]: no browser starts after it.
    browsers_closed: tokio::sync::watch::Sender<bool>,
    /// Held while a workspace for the person's tabs takes the place of the
    /// last one: there is one at a time.
    replacing_person: tokio::sync::Mutex<()>,
    /// Read-locked by each Firefox host until it and its profile are gone.
    firefox_hosts_run: Arc<tokio::sync::RwLock<()>>,
    relaunch: Option<Relaunch>,
    /// [`Engine::forget_cookies`] of this service's engine, known from its
    /// first browser on: site data is only ever carried out of one.
    forget_cookies: std::sync::OnceLock<fn(&mut clast_browser_engine::SiteData, &[CookieKey])>,
    capabilities: &'static [Capability],
    engine_name: &'static str,
    prefer_webkit: bool,
    /// Generations of browsers that crashed, rather than exiting while idle.
    crashed: std::sync::Mutex<HashSet<u64>>,
    activity: Arc<std::sync::Mutex<Activity>>,
    /// SHA-256 of each token → what it grants. Plain tokens are never stored.
    grants: RwLock<HashMap<[u8; 32], Granted>>,
    /// Marks page text in this process's replies; pages cannot predict it.
    nonce: String,
    /// What [`secrets::page_id`] names pages with, in this process only.
    page_key: String,
    next_workspace: std::sync::atomic::AtomicU64,
    /// Colors of sessions that ended lately, kept for their keys (#907).
    recent_colors: std::sync::Mutex<identity::Recent>,
    /// The peer process of each authenticated connection, for
    /// [`Op::ReportContext`].
    peers: std::sync::Mutex<HashMap<u64, clast_browser_protocol::PeerProcess>>,
    /// Names each authenticated connection, for the tab leases it holds.
    next_connection: std::sync::atomic::AtomicU64,
    handshakes: Arc<Semaphore>,
    /// Holds the `traces` and `recordings` directories, created on first
    /// use and readable by this user only.
    files_dir: PathBuf,
    /// Cap on loaded tabs for each new workspace.
    max_loaded_tabs: Option<usize>,
    /// How long a host gets to answer a call, for each new hosted workspace.
    host_timing: std::sync::Mutex<Timing>,
    /// How to start a Firefox workspace's host; unset in a service that
    /// cannot ([`Service::set_firefox_host`]).
    firefox: std::sync::Mutex<Option<firefox_host::Launcher>>,
    /// How to hand a WebKit workspace to the Mac app; unset in a service
    /// that cannot ([`Service::set_webkit_host`]).
    webkit: std::sync::Mutex<Option<webkit_host::Launcher>>,
    /// How to start a registered app where there is no Mac app
    /// ([`Service::set_app_socket`]).
    other_apps: std::sync::Mutex<Option<webkit_host::Launcher>>,
    app: browser_app::Registered,
    /// The connection registered as the profile host ([`Op::AttachProfile`]).
    profile: profile::Profile,
    /// The projects' own spaces, as the next service will find them.
    spaces: spaces::Spaces,
    /// Site sign-in requests to the profile host, and the approvals made.
    signins: signin::Signins,
    /// The limits on agent sessions, and who waits for a place.
    admission: Arc<admission::Admission>,
    join_timeout: std::sync::Mutex<Duration>,
    share_code_ttl: std::sync::Mutex<Duration>,
    /// How long a "this time" grant sits unheld, and lasts at most.
    this_time: std::sync::Mutex<(Duration, Duration)>,
    /// `sessions.auto_allow_join` from a flag or variable: a join request is
    /// granted with no prompt. `None` reads the file for each request.
    auto_allow_join: std::sync::Mutex<Option<bool>>,
    /// `sessions.keep_settled` in milliseconds as the settling pass last
    /// saw it; `u64::MAX` before one ran.
    keep_settled_ms: std::sync::atomic::AtomicU64,
    /// Names each approved join's grant.
    next_grant: std::sync::atomic::AtomicU64,
    /// How long a key hold lasts without key input.
    hold_timeout: std::sync::Mutex<Duration>,
    receipt_limits: std::sync::Mutex<receipts::Limits>,
    journal: journal::Journal,
    history: Arc<history::History>,
    settings: Vec<Setting>,
    /// How long an ending session waits before it closes.
    end_grace: std::sync::Mutex<Duration>,
    /// For the tasks that close a session after its grace.
    me: std::sync::Weak<Self>,
    dev_servers: dev_servers::Discovery,
    /// Open connections of any kind, for [`Service::exit_when_unused`].
    clients: Arc<Clients>,
    /// Set by an accepted [`ClientMessage::Stop`].
    stop: tokio::sync::Notify,
    /// What [`ClientMessage::Status`] reports as the build.
    build: std::sync::Mutex<String>,
    /// The one tab a connection drives ([`Op::Drive`]); watches of it stream.
    drive: tokio::sync::watch::Sender<Option<Arc<Drive>>>,
    /// When the newest input came that took a tab, or would have if its
    /// connection had not driven it already. It outlives the drive: an input
    /// that waited since before then is old, also once the tab went back.
    newest_drive: std::sync::Mutex<Option<Instant>>,
    /// Held while one drive replaces another, so two never both do. It waits
    /// for a page at most [`HAND_BACK_WAIT`]: one that hangs would otherwise
    /// keep every tab from the person.
    replacing: tokio::sync::Mutex<()>,
    /// What the calls that drive a tab share, while one of them needs it.
    driven_tabs: std::sync::Mutex<HashMap<TabKey, std::sync::Weak<DrivenTab>>>,
    /// What an undo could not close, per tab, until it can: drained before
    /// any other input reaches that tab.
    /// A tab's entry stays, and its lock is held, while its recovery runs:
    /// input to the tab waits for all of it.
    stranded: Stranded,
}

/// What a person left open in a driven page. A hand back closes each part
/// before the agents get the tab back, and clears a part only once it is
/// closed or its tab is gone.
#[derive(Debug, Default, PartialEq)]
struct Open {
    /// A composition the person has not committed. The page can have ended it
    /// since: an engine then deletes nothing for the cancel.
    composing: bool,
    /// Where the left button is down.
    pressed: Option<[f64; 2]>,
    /// The popup the person's last press answered (#15), which only they
    /// may pick from; a hand back forgets it.
    popup: Option<u64>,
    /// The tab renders at the density the person's display asked for.
    scaled: bool,
}

impl Open {
    fn merge(&mut self, newer: Self) {
        self.composing |= newer.composing;
        self.pressed = newer.pressed.or(self.pressed);
        self.scaled |= newer.scaled;
    }

    fn needs_viewport_snapshot(&self, clipping: bool) -> bool {
        // A held button pauses crop sampling. Chromium refuses screenshots
        // during a drag, so only the live stream can show drop feedback.
        clipping && self.pressed.is_none()
    }
}

/// A session and the canonical client id of one of its tabs.
type TabKey = (String, String);
type Stranded = Arc<std::sync::Mutex<HashMap<TabKey, Arc<StrandedInput>>>>;
/// Why the button is still down, and the URL of a tab the drain reloaded.
type Drained = (Result<(), EngineError>, Option<String>);

#[derive(Default)]
struct StrandedInput {
    draining: tokio::sync::Mutex<()>,
    pending: std::sync::Mutex<Open>,
}

/// Keep dialog reads and answers inside the watched window's request deadlines.
const WATCHED_DRAIN_WAIT: Duration = Duration::from_secs(1);

/// Where a cleanup moves a held button before releasing it: outside the
/// viewport, so the page sees neither a click on the pressed element nor a
/// drop on a zone (a release at the pointer's own place dropped a drag).
const RELEASE_AT: [f64; 2] = [-1.0, -1.0];

/// The tab a connection drives: its session, the tab's canonical
/// client id and the connection.
#[derive(Clone, Debug, PartialEq)]
struct Driven {
    session: String,
    tab: String,
    conn: u64,
}

/// A tab from the input that took it until its hand back, or until another
/// drive replaces it.
struct Drive {
    driven: Driven,
    tab: Arc<DrivenTab>,
    /// Alive while the first input still takes the tab, which can wait for an
    /// agent's call: the connection has no lease yet.
    taking: std::sync::Weak<()>,
}

#[derive(Default)]
struct DrivenTab {
    /// Held through each input to the tab and its hand back, so none ends
    /// its drive before an input lands.
    input: tokio::sync::Mutex<()>,
    /// What the person has left open in the page (#14, #15); the hand back
    /// undoes it, so no agent inherits it.
    open: std::sync::Mutex<Open>,
}

/// How long the next drive waits for the hand back of the tab before it.
/// The earlier page may hang; its hand back then goes on by itself.
const HAND_BACK_WAIT: Duration = Duration::from_millis(250);

/// What a token grants.
type Granted = Grant<Ctx<DynContext>>;

enum Grant<W> {
    Owner,
    Workspace(Arc<WorkspaceEntry<W>>, Access),
    /// A connection with no token that may only ask to join ([`pairing`]).
    /// Never in the token map.
    Pairing,
}

/// How a token reaches its workspace. Every workspace has exactly one
/// agent and one host token, and any number of approved grants and
/// resumed tokens.
#[derive(Clone, PartialEq)]
enum Access {
    Agent,
    /// An agent token handed to a harness session resuming its workspace
    /// ([`Op::ResumeSession`]); the same rights as [`Access::Agent`].
    Resumed,
    /// The person's app: attaches as host, takes tabs over, admits agents.
    Host,
    /// An agent the person approved, by grant id.
    Paired(String),
    /// A feature the person approved, by grant id: the workspace's tabs,
    /// without the agent's sign-ins and logins.
    Feature(String),
    /// An app's grant: a feature that can watch and drive these tabs.
    App(String),
    /// A shared tab's scope and the pairing grant it belongs to.
    Tab {
        grant: String,
        share: tab_lifecycle::SharedTab,
    },
    /// The owner token acting in a workspace for one call
    /// ([`Op::RunSaved`]); never stored in the token map.
    Owner,
}

impl Access {
    /// Which of a workspace's clients this is: its grant, the person's app, or
    /// none for the workspace's own token.
    fn client(&self) -> Option<&str> {
        match self {
            Self::Host => Some("host"),
            _ => self.grant(),
        }
    }

    /// The pairing grant it was given.
    fn grant(&self) -> Option<&str> {
        match self {
            Self::Paired(grant)
            | Self::Feature(grant)
            | Self::App(grant)
            | Self::Tab { grant, .. } => Some(grant),
            Self::Agent | Self::Resumed | Self::Host | Self::Owner => None,
        }
    }

    /// The person writes notes through it: its drafts stay private from the
    /// agents until they are sent.
    fn writes_for_person(&self) -> bool {
        matches!(self, Self::Host | Self::App(_))
    }

    fn overlay_grant(&self) -> Option<&str> {
        match self {
            Self::Feature(grant) | Self::App(grant) => Some(grant),
            _ => None,
        }
    }
}

impl<W> Clone for Grant<W> {
    fn clone(&self) -> Self {
        match self {
            Grant::Owner => Grant::Owner,
            Grant::Workspace(w, a) => Grant::Workspace(w.clone(), a.clone()),
            Grant::Pairing => Grant::Pairing,
        }
    }
}

impl<W> Grant<W> {
    fn can_watch(&self, session: &str) -> bool {
        match self {
            Self::Owner => true,
            Self::Workspace(w, Access::App(_)) => w.id == session,
            _ => false,
        }
    }

    fn tab_scope(&self) -> Option<TabScope<'_>> {
        match self {
            Self::Workspace(w, Access::Tab { share, .. }) => Some(TabScope {
                share,
                tabs: &w.tabs,
                notes: &w.notes,
            }),
            _ => None,
        }
    }

    fn event_view(&self) -> EventView<'_> {
        EventView {
            host: matches!(self, Self::Workspace(_, Access::Host)),
            person: matches!(self, Self::Workspace(_, access) if access.writes_for_person()),
            tab: self.tab_scope(),
        }
    }
}

/// How long the helper processes of a Chromium that crashed may still write
/// to its profile. They took up to 0.1 s.
const HELPERS_GONE_WITHIN: Duration = Duration::from_millis(500);

/// How long the connection of an app that quit or was killed may still count.
const HOST_GONE_WITHIN: Duration = Duration::from_secs(1);

/// What a new workspace is for.
#[derive(Clone, Copy, PartialEq)]
enum Purpose {
    Agents,
    /// [`Op::CreatePrivateWorkspace`].
    PrivateTest,
    /// [`Op::CreateLentWorkspace`].
    Lent,
    /// [`Op::CreatePersonWorkspace`].
    Person,
}

/// Ends a lent workspace with its host's connection.
struct Lent {
    service: std::sync::Weak<Service>,
    ws: std::sync::Weak<WorkspaceEntry<Ctx<DynContext>>>,
}

impl Drop for Lent {
    fn drop(&mut self) {
        let (Some(service), Some(ws)) = (self.service.upgrade(), self.ws.upgrade()) else {
            return;
        };
        // Also ends the grace of one that was ending.
        service.end_after(&ws, Duration::ZERO);
        tokio::spawn(async move { service.close_session(&ws).await });
    }
}

struct ShareHost<'a> {
    service: &'a Service,
    pairing: Arc<pairing::Pairing>,
    events: Arc<Stream>,
    id: u64,
}

impl Drop for ShareHost<'_> {
    fn drop(&mut self) {
        let ended = self.pairing.tab_share_host_gone(self.id);
        if !ended.is_empty() {
            self.events.shares_ended(&self.pairing);
        }
        self.service.forget_tab_tokens(ended);
    }
}

/// A workspace's startup: `None` while it runs.
type Startup = Option<Result<(), ErrorBody>>;

/// Sets a workspace's startup result if none is set, also when the call
/// that starts it is cancelled before it ends.
struct StartupGuard<'a>(&'a tokio::sync::watch::Sender<Startup>);

impl StartupGuard<'_> {
    fn finish(&self, result: Result<(), ErrorBody>) {
        self.0
            .send_if_modified(|s| s.is_none() && s.replace(result).is_none());
    }
}

impl Drop for StartupGuard<'_> {
    fn drop(&mut self) {
        self.finish(Err(err(
            ErrorCode::Engine,
            "the workspace's start was cancelled",
        )));
    }
}

/// Removes a workspace no client heard of, one whose start did not finish
/// or whose reply was never written, unless disarmed.
struct Unstarted(Option<Box<dyn FnOnce() + Send>>);

impl Unstarted {
    fn disarm(mut self) {
        self.0 = None;
    }
}

impl Drop for Unstarted {
    fn drop(&mut self) {
        if let Some(remove) = self.0.take() {
            remove();
        }
    }
}

/// Waits until a workspace has started; its failure otherwise.
async fn started(mut startup: tokio::sync::watch::Receiver<Startup>) -> Result<(), ErrorBody> {
    let gone = || err(ErrorCode::Engine, "the workspace ended while it started");
    let ended = startup
        .wait_for(Option::is_some)
        .await
        .map_err(|_| gone())?;
    ended.clone().unwrap_or_else(|| Err(gone()))
}

/// A token of a new workspace that its client knows: the person's own has no
/// agent token to give.
fn either<'a>(token: &'a str, host_token: &'a str) -> &'a str {
    if token.is_empty() { host_token } else { token }
}

/// Each workspace once: by its agent token, of which it has exactly one.
fn workspaces<W>(grants: &HashMap<[u8; 32], Grant<W>>) -> Vec<Arc<WorkspaceEntry<W>>> {
    grants
        .values()
        .filter_map(|g| match g {
            Grant::Workspace(w, Access::Agent) => Some(w.clone()),
            _ => None,
        })
        .collect()
}

/// The ids of the sessions a stop of the service would end, active or
/// settled, in creation order. A settled space is not one: the next service
/// has it again ([`spaces`]).
fn session_ids<W>(grants: &HashMap<[u8; 32], Grant<W>>) -> Vec<String> {
    let mut ids: Vec<_> = workspaces(grants)
        .iter()
        .filter(|w| w.space.is_none() || w.session.settled_for().is_none() || w.held())
        .map(|w| w.id.clone())
        .collect();
    ids.sort_by(|a, b| (a.len(), a).cmp(&(b.len(), b)));
    ids
}

/// The key of the browser slot every workspace shares.
const SHARED: &str = "";

/// A browser that runs, sleeps or crashed, and whoever it serves.
struct Slot {
    running: Option<Arc<Running>>,
    /// Since when the running browser was seen with no loaded tab, for the
    /// sleep after `--engine-sleep-after`; reset by a loaded tab and by a
    /// new browser.
    empty_since: Option<Instant>,
    /// Its last browser crashed: a session's next one starts on an empty
    /// profile, as a shared one does, since the tabs and the cookie
    /// owners that crash forgot were the profile's to match.
    crashed: bool,
}

impl Slot {
    fn empty() -> Self {
        Self {
            running: None,
            empty_since: None,
            crashed: false,
        }
    }
}

struct Running {
    engine: DynEngine,
    generation: u64,
}

/// Workspace calls in flight, and when the last one ended.
struct Activity {
    in_flight: usize,
    last: Instant,
}

/// Counts one call as in flight for as long as it lives.
struct Active(Arc<std::sync::Mutex<Activity>>);

impl Active {
    fn enter(activity: &Arc<std::sync::Mutex<Activity>>) -> Self {
        lock(activity).in_flight += 1;
        Self(activity.clone())
    }
}

impl Drop for Active {
    fn drop(&mut self) {
        let mut a = lock(&self.0);
        a.in_flight -= 1;
        a.last = Instant::now();
    }
}

/// Counts one in `count` for as long as it lives.
struct Counted<'a>(&'a AtomicUsize);

impl<'a> Counted<'a> {
    fn enter(count: &'a AtomicUsize) -> Self {
        count.fetch_add(1, Ordering::Relaxed);
        Self(count)
    }
}

impl Drop for Counted<'_> {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::Relaxed);
    }
}

/// A call that outlives its request, as [`Counted`] counts one: the
/// workspace's own browser does not sleep meanwhile.
struct OwnCall<C>(Arc<WorkspaceEntry<C>>);

impl<C> OwnCall<C> {
    fn enter(entry: &Arc<WorkspaceEntry<C>>) -> Self {
        entry.calls.fetch_add(1, Ordering::Relaxed);
        Self(entry.clone())
    }
}

impl<C> Drop for OwnCall<C> {
    fn drop(&mut self) {
        self.0.calls.fetch_sub(1, Ordering::Relaxed);
    }
}

struct WorkspaceEntry<C> {
    id: String,
    show_revealed_passwords: bool,
    /// A private test workspace (#610): nothing in it reaches the person.
    private_test: bool,
    /// Its tabs are the hosting app's own ([`Op::CreateLentWorkspace`]).
    lent: bool,
    /// Its tabs are the person's own ([`Op::CreatePersonWorkspace`]).
    person: bool,
    /// Connections with its host token.
    hosts: AtomicUsize,
    /// Whether it may hold a part of a test sign-in (#619), so it can only
    /// end. Written for as long as a restore runs; read by the operations
    /// that could meet one in a workspace without tabs.
    half_restored: Arc<tokio::sync::RwLock<bool>>,
    binding: tokio::sync::Mutex<Binding<C>>,
    /// What its workflows captured in its current context.
    evidence: std::sync::Mutex<workflow::Evidence>,
    /// Its notes in its current context.
    notes: std::sync::Mutex<notes::Notes>,
    /// What its element anchors hide.
    anchors: anchors::Kept,
    overlays: overlays::Overlays<C>,
    /// Its event stream, across browsers.
    events: Arc<Stream>,
    tabs: Arc<std::sync::Mutex<tab_lifecycle::Tabs>>,
    /// Tabs a person took over, and the connection holding each.
    leases: Arc<lease::Leases>,
    /// Tabs where a connection holds keys down.
    holds: holds::Holds,
    /// Held by a `select_tab` from its lease and picker checks until the
    /// host answers.
    selecting: Arc<tokio::sync::Mutex<()>>,
    /// Shared by the takeovers and pick starts under way, from before the
    /// lease or picker begins: one that waits for a page that hangs keeps no
    /// other tab from the person. A `select_tab` needs it alone and never
    /// waits for it, so no selection switches the window after the person
    /// took control.
    taking_over: Arc<tokio::sync::RwLock<()>>,
    /// Set for a workspace whose tabs live in a host app (#676): it has no
    /// context in the browser, and its tabs outlive any one host.
    hosted: Option<Arc<HostedContext>>,
    /// The process hosting a Firefox workspace; dropping it ends it.
    host_process: std::sync::Mutex<Option<firefox_host::HostProcess>>,
    /// That process is gone: the workspace can only end.
    host_lost: AtomicBool,
    /// The service started this workspace's host: no person's shell is it,
    /// so pairing discovery never counts or lists it.
    service_host: bool,
    /// A WebKit workspace's persistent store in the Mac app (32 hex
    /// digits): its cookies and site storage outlive any one app process.
    webkit_store: Option<String>,
    /// The socket of the registered app that holds that store, `None` for the
    /// Mac app. It hosts this workspace also after another app was
    /// registered.
    app: Option<PathBuf>,
    /// The project whose own space this is ([`spaces`]).
    space: Option<String>,
    /// Held while the Mac app is handed a WebKit workspace again, so
    /// concurrent calls start one handoff.
    rehosting: Arc<tokio::sync::Mutex<()>>,
    /// How starting the workspace ended, `None` while it runs: a resume
    /// waits for it, so a token never precedes a host that can serve it.
    startup: tokio::sync::watch::Sender<Startup>,
    /// Who may ask to join, who is asking, and the grants approved.
    pairing: Arc<pairing::Pairing>,
    /// The site sign-in approval that owns each cookie its copies confirmed
    /// here. Held while a copy writes, reads back and takes ownership, and
    /// while an ended approval's cookies are removed: one at a time.
    cookie_owners: tokio::sync::Mutex<HashMap<CookieKey, String>>,
    /// File contents staged for `upload`.
    uploads: uploads::Uploads,
    /// What became of the changes its clients sent with action ids.
    receipts: receipts::Receipts,
    /// Workflows running in it; its tabs are not frozen meanwhile.
    workflows: AtomicUsize,
    /// Its calls in flight: its own browser sleeps only with none (#48).
    calls: AtomicUsize,
    /// Owner connections watching one of its tabs ([`Op::Watch`]).
    watchers: AtomicUsize,
    /// Its provenance, agents and whether it is ending.
    session: Arc<sessions::Session>,
}

/// An event as a workspace's stream records it. A browser's exit carries
/// its number, so a claims connection that reads it late takes only the
/// claims that exit ended (#836).
#[derive(Clone)]
struct Recorded {
    event: Event,
    exit: Option<u64>,
    group: Option<Arc<notes::GroupChange>>,
}

impl Recorded {
    fn lagged(missed: u64) -> Self {
        let event = Event::Lagged {
            missed: Some(missed),
        };
        Self {
            event,
            exit: None,
            group: None,
        }
    }
}

impl<C> WorkspaceEntry<C> {
    /// Fails once its Firefox is gone for good.
    fn has_browser(&self) -> Result<(), ErrorBody> {
        if self.host_lost.load(Ordering::SeqCst) {
            let why = "that session's Firefox host is gone; it can only end";
            return Err(err(ErrorCode::HostGone, why));
        }
        Ok(())
    }

    /// Whether its app keeps its site data across runs, which it then has to
    /// be told to delete. A registered app decides that itself, on any macOS.
    fn keeps_store(&self) -> bool {
        self.app.is_some() || webkit_host::persistent_stores()
    }

    /// Whether the session must not settle now: a person controls or
    /// watches one of its tabs, one of its tabs is being recorded, or its
    /// agent waits for the person (#911).
    fn held(&self) -> bool {
        if self.watchers.load(Ordering::Relaxed) > 0 {
            return true;
        }
        let tabs = lock(&self.tabs);
        self.leases.any_held(|t| tabs.is_open(t))
            || self.events.tab_secrets.any_recording()
            || self.events.human.any(|t| tabs.is_open(t))
    }

    /// Whether the session's pages must run without calls: it is held or runs
    /// a workflow.
    fn keeps_awake(&self) -> bool {
        self.held() || self.workflows.load(Ordering::Relaxed) > 0
    }

    /// Takes the tab's gate and checks `conn`'s lease and input under it, so
    /// a takeover, hold or picker cannot start between the check and the
    /// dispatch the guard covers.
    async fn input_gate(
        &self,
        conn: u64,
        tab: &str,
    ) -> Result<tokio::sync::OwnedMutexGuard<()>, ErrorBody> {
        let guard = self.holds.gate(tab).lock_owned().await;
        self.check_lease(conn, tab)?;
        self.check_input(conn, tab)?;
        Ok(guard)
    }

    /// Fails under the tab's gate when another connection holds the tab, or
    /// had it while the running call waited.
    fn check_lease(&self, conn: u64, tab: &str) -> Result<(), ErrorBody> {
        // First: it notes on the receipt that the call did not start.
        clast_browser_engine::may_start().map_err(error)?;
        self.leases.check(conn, tab)
    }

    /// Fails when `conn`'s input to `tab` is refused before dispatch: a
    /// picker runs there and `conn` is neither the person's (the one that
    /// armed it, or that holds the tab's lease) nor, for the hold, the
    /// holder; or another connection holds keys down.
    fn check_input(&self, conn: u64, tab: &str) -> Result<(), ErrorBody> {
        if self.leases.holder(tab) != Some(conn) {
            self.events.pickers.check(conn, tab)?;
        }
        self.holds.check(conn, tab)
    }
}

/// A workspace's event stream: each subscriber holds a receiver.
struct Stream {
    sender: broadcast::Sender<Recorded>,
    apps: app_requests::Broker,
    /// A host's open and its opener are visible together to subscribers and shares.
    host_opening: std::sync::Mutex<()>,
    /// The browser generation whose engine events may still reach the
    /// stream; `None` once it ended. Checked and changed under this lock,
    /// so no tab event of a browser comes after that browser's exit, and
    /// a late exit of an older browser never cuts off a newer one's.
    feeding: std::sync::Mutex<Option<u64>>,
    /// Its browser slept and it has no context in any browser since: the
    /// exit of a browser another workspace woke is none of its business.
    asleep: AtomicBool,
    /// Tabs whose notes an agent claimed. Here so a tab's close or its
    /// browser's exit ends their claims as the stream records it.
    claims: claims::Claims,
    /// Tabs with a running element pick; its end event, which comes
    /// through here, disarms the tab.
    pickers: holds::Pickers,
    /// Tabs whose agent asked for the person (#911). Here so a tab's close
    /// or its browser's exit ends the request as the stream records it.
    human: human::Requests,
    /// The joined agent each tab shows. Here so a tab's close or its
    /// browser's exit ends the mark as the stream records it.
    marks: marks::Marks,
    /// Values of running workflows that its events must not show.
    secrets: secrets::Live,
    /// What its tabs hold of secret workflows. Here so a tab's close, or
    /// its browser's exit, releases them as the stream records it.
    tab_secrets: secrets::Tabs,
    /// Snapshots of its tabs to compare later ones with.
    baselines: baselines::Baselines,
    journal: journal::Session,
    brief: std::sync::Mutex<site_brief::Observations>,
    brief_transition: tokio::sync::Mutex<()>,
    /// Its workspace's tabs, which know of a close before it comes here.
    tabs: std::sync::OnceLock<std::sync::Weak<std::sync::Mutex<tab_lifecycle::Tabs>>>,
    /// Who each of its commits belongs to, for the history (#97).
    history: Arc<history::Tabs>,
    /// Its session's identity, which each tab open carries (#907).
    identity: std::sync::OnceLock<Arc<std::sync::Mutex<clast_browser_protocol::SessionIdentity>>>,
    /// Its workspace's tabs when an app hosts them. The context feeds this
    /// stream, so it is not kept alive from here.
    hosted: std::sync::OnceLock<std::sync::Weak<HostedContext>>,
}

impl Stream {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            sender: broadcast::channel(clast_browser_engine::EVENT_BUFFER).0,
            apps: app_requests::Broker::default(),
            host_opening: std::sync::Mutex::new(()),
            feeding: std::sync::Mutex::new(None),
            asleep: AtomicBool::new(false),
            claims: claims::Claims::default(),
            pickers: holds::Pickers::default(),
            human: human::Requests::default(),
            marks: marks::Marks::default(),
            secrets: secrets::Live::default(),
            tab_secrets: secrets::Tabs::default(),
            baselines: baselines::Baselines::default(),
            journal: journal::Session::default(),
            brief: std::sync::Mutex::default(),
            brief_transition: tokio::sync::Mutex::default(),
            tabs: std::sync::OnceLock::new(),
            history: Arc::default(),
            identity: std::sync::OnceLock::new(),
            hosted: std::sync::OnceLock::new(),
        })
    }

    fn send(&self, event: Event) {
        self.send_marked(event, false);
    }

    /// Takes the marks of `pairing`'s ended grants off the tabs.
    fn drop_ended_marks(&self, pairing: &pairing::Pairing) {
        // First, so that whoever sees a mark go finds the pointer gone too.
        for grant in self.marks.ended_callers(pairing) {
            self.grant_ended(grant);
        }
        self.marks.drop_ended(pairing, |e| self.send(e));
    }

    /// Tells the app that hosts the tabs, if one does.
    fn grant_ended(&self, grant: String) {
        if let Some(hosted) = self.hosted.get().and_then(std::sync::Weak::upgrade) {
            hosted.grant_ended(grant);
        }
    }

    /// The same once shares of tabs ended, which can leave notes that no agent
    /// has.
    fn shares_ended(&self, pairing: &pairing::Pairing) {
        self.drop_ended_marks(pairing);
        self.send(Event::SharesChanged);
    }

    /// [`pairing::Pairing::revoke`], which the window hears of at once: a
    /// caller that hangs up ends only what follows.
    fn revoke(&self, pairing: &pairing::Pairing, grant: &str) -> Result<Vec<[u8; 32]>, ErrorBody> {
        let shared = pairing.is_tab_grant(grant);
        let ended = pairing.revoke(grant)?;
        if shared {
            self.shares_ended(pairing);
        } else {
            self.drop_ended_marks(pairing);
        }
        Ok(ended)
    }

    /// Sends `event`; `person`: a host said the person started this commit.
    ///
    /// Takes the brief's lock and others of the stream, and callers hold
    /// locks of their own: a tab's lease, a request for the person, the
    /// marks, the notes. Those that nest are taken in this order:
    ///
    /// 1. the notes, the marks
    /// 2. the workspace's tabs
    /// 3. the leases, the requests for the person, the pairing
    /// 4. the brief
    ///
    /// So no other lock is taken under the brief's. A tab's close takes the
    /// marks and the tabs too: it is sent under none of these.
    fn send_marked(&self, mut event: Event, person: bool) {
        lock(&self.brief).event(&event, person);
        self.secrets.event(&mut event);
        if let Some(event) = self.journal.for_history(&event) {
            self.history.event(&event, person);
        }
        if let Event::TabOpened { identity, .. } = &mut event
            && let Some(cell) = self.identity.get()
        {
            *identity = Some(lock(cell).clone());
        }
        if let Event::TabClosed { tab } = &event {
            self.release_closed(tab);
            self.baselines.close(tab);
            self.journal.close(tab);
            self.human.close_tab(tab);
            self.marks.close(tab);
        }
        let _ = self.sender.send(Recorded {
            event,
            exit: None,
            group: None,
        });
    }

    /// Names its workspace's tabs, once.
    fn follow(self: &Arc<Self>, tabs: &Arc<std::sync::Mutex<tab_lifecycle::Tabs>>) {
        let _ = self.tabs.set(Arc::downgrade(tabs));
        let stream = self.clone();
        lock(tabs).on_open(Box::new(move |tab| stream.release(tab)));
    }

    /// A secret workflow starts on `tab`: what it types stays hidden in
    /// replies about the tab, and with `brief` in its briefs, until the tab
    /// closes and the workflow ended.
    fn secret_workflow(
        &self,
        access: &Access,
        tab: &str,
        redactor: &Arc<secrets::Redactor>,
        brief: bool,
    ) -> Result<SecretWorkflow<'_>, ErrorBody> {
        let tabs = self.tabs.get().and_then(std::sync::Weak::upgrade);
        // No tab opens or closes between the steps.
        let _tabs = tabs.as_deref().map(lock);
        let running = self.tab_secrets.run(tab, redactor)?;
        if brief {
            lock(&self.brief).secret_workflow(access, tab, redactor);
        }
        Ok(SecretWorkflow {
            _running: running,
            _ended: SecretsEnd {
                stream: self,
                tab: tab.to_owned(),
            },
        })
    }

    /// Drops what secret workflows left of `tab`, unless one still runs: it
    /// can go on in a tab that opens under the same id. Called holding the
    /// tabs.
    fn release(&self, tab: &str) {
        if !self.tab_secrets.runs(tab) {
            lock(&self.brief).closed(tab);
            self.tab_secrets.close(tab);
        }
    }

    /// The close of `tab` came through, or its secret workflow ended. A
    /// window may have lent the tab again since the close; then what is kept
    /// is the new tab's (#1030), and [`Stream::follow`] released the rest.
    fn release_closed(&self, tab: &str) {
        let tabs = self.tabs.get().and_then(std::sync::Weak::upgrade);
        let tabs = tabs.as_deref().map(lock);
        if !tabs.as_ref().is_some_and(|tabs| tabs.is_open(tab)) {
            self.release(tab);
        }
    }

    /// The stream may have lost closes.
    fn release_lost(&self) {
        let mut kept = self.tab_secrets.kept();
        kept.extend(lock(&self.brief).kept());
        for tab in kept {
            self.release_closed(&tab);
        }
    }

    /// Lets the engine events of browser `generation` in.
    fn start_feed(&self, generation: u64) {
        let mut feeding = lock(&self.feeding);
        *feeding = Some(generation);
        self.asleep.store(false, Ordering::Relaxed);
    }

    /// An event from the engine events of `generation`, unless that browser
    /// ended.
    /// `person` as for [`Stream::send_marked`].
    fn feed(&self, generation: u64, event: Event, person: bool) {
        let feeding = lock(&self.feeding);
        if *feeding == Some(generation) {
            if let Event::TabClosed { tab } = &event {
                self.claims.close_tab(tab);
            }
            if let Event::Picked { tab, .. } | Event::PickCancelled { tab } = &event {
                self.pickers.disarm(tab);
            }
            self.send_marked(event, person);
        }
    }

    /// Stops feeding the events of browser `generation` without ending the
    /// workspace's tabs: the browser sleeps and its tabs live on.
    fn pause_feed(&self, generation: u64) {
        let mut feeding = lock(&self.feeding);
        if *feeding == Some(generation) {
            *feeding = None;
            self.asleep.store(true, Ordering::Relaxed);
            // Its pages load again, as other documents.
            self.baselines.clear();
        }
    }

    /// Ends the events of browser `generation` with `last`. When a newer
    /// browser already feeds the stream, the workspace has moved on (its
    /// call carried the crash or restart) and nothing is sent.
    fn end_feed(&self, generation: u64, last: Event) {
        let mut feeding = lock(&self.feeding);
        if feeding.is_some_and(|g| g > generation) || self.asleep.load(Ordering::Relaxed) {
            return;
        }
        *feeding = None;
        // Only this browser's tabs exist to be claimed: a newer browser
        // would feed the stream already.
        self.apps.context_ended();
        self.pickers.clear();
        lock(&self.brief).browser_ended();
        self.tab_secrets.clear();
        self.baselines.clear();
        self.journal.clear();
        self.human.clear();
        self.marks.clear();
        self.history.clear();
        let exit = Some(self.claims.end_browser());
        let _ = self.sender.send(Recorded {
            event: last,
            exit,
            group: None,
        });
    }

    /// After the engine events of `generation` lagged: ends the claims on
    /// `claimed` tabs missing from `open`, whose close the lag may have
    /// lost, each with a close where the stream stands now (#836).
    fn reconcile(&self, generation: u64, claimed: Vec<String>, open: &HashSet<String>) {
        let feeding = lock(&self.feeding);
        if *feeding != Some(generation) {
            return;
        }
        for tab in claimed {
            if !open.contains(&tab) && self.claims.close_tab(&tab) {
                self.send(Event::TabClosed { tab });
            }
        }
    }
}

/// A secret workflow running on a tab. Dropped in this order: it counts as
/// ended before what it left is looked at.
struct SecretWorkflow<'a> {
    _running: secrets::Running<'a>,
    _ended: SecretsEnd<'a>,
}

struct SecretsEnd<'a> {
    stream: &'a Stream,
    tab: String,
}

impl Drop for SecretsEnd<'_> {
    fn drop(&mut self) {
        self.stream.release_closed(&self.tab);
    }
}

/// Copies a context's tab events into its workspace's stream until the
/// context ends or this is dropped.
struct Forwarder(tokio::task::AbortHandle);

/// What a [`Forwarder`] copies from and to.
struct Pipe<C> {
    context: std::sync::Weak<C>,
    to: Arc<Stream>,
    /// The browser generation it feeds and the epoch of its tab ids.
    feed: (u64, u32),
    nonce: String,
}

impl<C: Context> Pipe<C> {
    async fn run(self, mut from: broadcast::Receiver<clast_browser_engine::TabEvent>) {
        let (generation, epoch) = self.feed;
        loop {
            let (event, person) = match from.recv().await {
                Ok(e) => {
                    let person = matches!(
                        e.kind,
                        clast_browser_engine::TabEventKind::NavigationCommitted {
                            person: true,
                            ..
                        }
                    );
                    (client_event(e, epoch, &self.nonce), person)
                }
                Err(broadcast::error::RecvError::Lagged(n)) => {
                    (Event::Lagged { missed: Some(n) }, false)
                }
                Err(broadcast::error::RecvError::Closed) => return,
            };
            let lagged = matches!(event, Event::Lagged { .. });
            {
                let _opening =
                    matches!(event, Event::TabOpened { .. }).then(|| lock(&self.to.host_opening));
                self.to.feed(generation, event, person);
            }
            if lagged {
                self.reconcile().await;
            }
        }
    }

    /// The lag may have lost a tab's close: drops what secret workflows left
    /// of tabs that are no longer open, and ends the claims on them. Tabs
    /// claimed while the list is read are left alone, since they are not in
    /// it yet.
    async fn reconcile(&self) {
        self.to.release_lost();
        let Some(context) = self.context.upgrade() else {
            return;
        };
        self.reconcile_picks(&context).await;
        let claimed = self.to.claims.tabs();
        if claimed.is_empty() {
            return;
        }
        let Ok(tabs) = context.list_tabs().await else {
            return;
        };
        let (generation, epoch) = self.feed;
        let open = tabs
            .into_iter()
            .map(|(t, _)| client_tab(t.0, epoch))
            .collect();
        self.to.reconcile(generation, claimed, &open);
    }

    /// The lag may have lost a pick's end event too: disarms the started
    /// picks the engine no longer runs. A pick armed later has another id,
    /// and one still starting is not listed, so neither is disarmed.
    async fn reconcile_picks(&self, context: &C) {
        let (generation, epoch) = self.feed;
        for (client, id) in self.to.pickers.running() {
            let Some(tab) = engine_tab(&client, epoch) else {
                continue;
            };
            // A tab gone from the browser runs no pick either.
            let running = !matches!(
                context.picking(&TabId(tab)).await,
                Ok(false) | Err(EngineError::UnknownTab(_))
            );
            if !running && *lock(&self.to.feeding) == Some(generation) {
                self.to.pickers.disarm_if(&client, id);
            }
        }
    }
}

impl Drop for Forwarder {
    fn drop(&mut self) {
        self.0.abort();
    }
}

/// A workspace's context in the running browser.
struct Binding<C> {
    /// The context and the generation of the browser it lives in; `None`
    /// once a crash was reported and no call has made a new one yet.
    context: Option<(u64, Arc<C>)>,
    /// How many browsers ago this workspace started; part of every tab id
    /// it is given after the first (`t1@2`), so ids never alias across
    /// browsers.
    epoch: u32,
    /// The browser exited while idle and the workspace has not been told:
    /// set until a call made its new context and carried the notice.
    restart_owed: bool,
    /// The browser slept while no tab was loaded: the tabs it had, which the
    /// next context adopts under the same ids (same `epoch`).
    asleep: Option<Carried>,
    /// Feeds the workspace's events from `context`; replaced with it.
    forwarder: Option<Forwarder>,
}

impl Service {
    /// A service around a running engine that writes raw traces and
    /// recordings below `files_dir` and cannot start another browser. Returns it with the
    /// owner token.
    pub fn new(engine: impl Engine, files_dir: PathBuf) -> (Arc<Self>, String) {
        let config = Config {
            files_dir,
            max_loaded_tabs: None,
            relaunch: None,
            settings: Vec::new(),
        };
        Self::with_config(engine, config)
    }

    /// A service around a running engine, which is its default workspace
    /// engine. Returns it with the owner token.
    pub fn with_config(engine: impl Engine, config: Config) -> (Arc<Self>, String) {
        let (name, capabilities) = (engine.name(), engine.capabilities());
        Self::build(
            Some(DynEngine::new(engine)),
            name,
            capabilities,
            config,
            false,
        )
    }

    /// A service with no browser yet: the first call that needs one starts
    /// it through [`Config::relaunch`], so a service no agent uses never
    /// starts a browser. `name` and `capabilities` are what that engine
    /// will report. New workspaces default to WebKit on macOS and the
    /// supplied engine elsewhere. Returns it with the owner token.
    pub fn unstarted(
        name: &'static str,
        capabilities: &'static [Capability],
        config: Config,
    ) -> (Arc<Self>, String) {
        Self::build(None, name, capabilities, config, cfg!(target_os = "macos"))
    }

    fn build(
        engine: Option<DynEngine>,
        engine_name: &'static str,
        capabilities: &'static [Capability],
        config: Config,
        prefer_webkit: bool,
    ) -> (Arc<Self>, String) {
        let owner = random_hex();
        let generation = u64::from(engine.is_some());
        let forget_cookies = std::sync::OnceLock::new();
        if let Some(engine) = &engine {
            let _ = forget_cookies.set(engine.forget_cookies_fn());
        }
        let spaces = spaces::Spaces::load(&config.files_dir);
        let app = browser_app::Registered::load(&config.files_dir);
        let journal = journal::Journal::new(&config.files_dir, &config.settings);
        let history = Arc::new(history::History::new(&config.files_dir, &config.settings));
        let slot = Slot {
            running: engine.map(|engine| Arc::new(Running { engine, generation })),
            ..Slot::empty()
        };
        let service = Arc::new_cyclic(|me| Self {
            capabilities,
            engine_name,
            prefer_webkit,
            browsers: std::sync::Mutex::new(HashMap::from([(
                SHARED.to_owned(),
                Arc::new(tokio::sync::Mutex::new(slot)),
            )])),
            next_generation: (generation + 1).into(),
            session_browsers: std::sync::OnceLock::new(),
            browsers_closed: tokio::sync::watch::Sender::new(false),
            replacing_person: tokio::sync::Mutex::default(),
            firefox_hosts_run: Arc::default(),
            relaunch: config.relaunch,
            forget_cookies,
            crashed: std::sync::Mutex::default(),
            activity: Arc::new(std::sync::Mutex::new(Activity {
                in_flight: 0,
                last: Instant::now(),
            })),
            grants: RwLock::new(HashMap::from([(digest(&owner), Grant::Owner)])),
            page_key: random_hex(),
            nonce: random_hex()[..16].to_owned(),
            // Past the ids of kept spaces, and those retained journal and
            // history entries still name.
            next_workspace: journal
                .next_workspace()
                .max(history.last_workspace() + 1)
                .max(spaces.last_workspace() + 1)
                .into(),
            recent_colors: std::sync::Mutex::default(),
            peers: std::sync::Mutex::default(),
            next_connection: 1.into(),
            handshakes: Arc::new(Semaphore::new(MAX_HANDSHAKES)),
            files_dir: config.files_dir,
            max_loaded_tabs: config.max_loaded_tabs,
            host_timing: std::sync::Mutex::new(Timing::default()),
            firefox: std::sync::Mutex::new(None),
            webkit: std::sync::Mutex::new(None),
            other_apps: std::sync::Mutex::new(None),
            app,
            profile: profile::Profile::default(),
            spaces,
            signins: signin::Signins::default(),
            admission: Arc::default(),
            join_timeout: std::sync::Mutex::new(pairing::JOIN_TIMEOUT),
            share_code_ttl: std::sync::Mutex::new(pairing::SHARE_CODE_TTL),
            this_time: std::sync::Mutex::new((pairing::THIS_TIME_IDLE, pairing::THIS_TIME_MAX)),
            auto_allow_join: pairing::fixed_auto_allow_join(&config.settings).into(),
            keep_settled_ms: u64::MAX.into(),
            next_grant: std::sync::atomic::AtomicU64::new(1),
            hold_timeout: std::sync::Mutex::new(holds::HOLD_TIMEOUT),
            receipt_limits: std::sync::Mutex::default(),
            journal,
            history,
            dev_servers: dev_servers::Discovery::new(&config.settings),
            settings: config.settings,
            end_grace: std::sync::Mutex::new(sessions::END_GRACE),
            me: me.clone(),
            clients: Arc::default(),
            stop: tokio::sync::Notify::new(),
            build: std::sync::Mutex::new(BUILD_ID.to_owned()),
            drive: tokio::sync::watch::Sender::new(None),
            newest_drive: Default::default(),
            replacing: Default::default(),
            driven_tabs: Default::default(),
            stranded: Default::default(),
        });
        (service, owner)
    }

    /// Gives each session a browser of its own from `browsers`, in place of
    /// the one every workspace shares. Set once, before any session exists.
    pub fn set_session_browsers(&self, browsers: SessionBrowsers) {
        if self.session_browsers.set(browsers).is_err() {
            panic!("session browsers are set once");
        }
    }

    /// Workspace `ws`'s browser slot. A closed session gets none, nor does
    /// any once the browsers closed: a call racing its end must not start a
    /// browser that nothing ends.
    fn slot(
        &self,
        ws: &WorkspaceEntry<Ctx<DynContext>>,
    ) -> Result<Arc<tokio::sync::Mutex<Slot>>, ErrorBody> {
        let key = match self.session_browsers.get() {
            Some(_) => ws.id.as_str(),
            None => SHARED,
        };
        let mut browsers = lock(&self.browsers);
        if ws.session.is_closed() {
            return Err(err(ErrorCode::Unauthorized, "invalid token"));
        }
        if *self.browsers_closed.borrow() {
            return Err(err(ErrorCode::Engine, "the service is stopping"));
        }
        let slot = browsers
            .entry(key.to_owned())
            .or_insert_with(|| Arc::new(tokio::sync::Mutex::new(Slot::empty())));
        Ok(slot.clone())
    }

    /// Every browser slot, for passes over all of them.
    fn slots(&self) -> Vec<Arc<tokio::sync::Mutex<Slot>>> {
        lock(&self.browsers).values().cloned().collect()
    }

    /// The running browser of `ws`, started again if the last one ended. A
    /// crashed browser is noticed here, by the first call after it.
    async fn browser(
        &self,
        ws: &WorkspaceEntry<Ctx<DynContext>>,
    ) -> Result<Arc<Running>, ErrorBody> {
        let slot = self.slot(ws)?;
        let mut slot = slot.lock().await;
        if let Some(r) = slot.running.take_if(|r| r.engine.exited()) {
            self.crashed_in(&mut slot, &r).await;
        }
        if let Some(r) = &slot.running {
            return Ok(r.clone());
        }
        let launch = match (self.session_browsers.get(), &self.relaunch) {
            (Some(own), _) => {
                // Checked again under the slot's lock, which its end and
                // `close_browsers` take.
                if ws.session.is_closed() {
                    return Err(err(ErrorCode::Unauthorized, "invalid token"));
                }
                if *self.browsers_closed.borrow() {
                    return Err(err(ErrorCode::Engine, "the service is stopping"));
                }
                if ws.person {
                    // What the person signed in to outlasts a crash.
                    if slot.crashed {
                        tokio::time::sleep(HELPERS_GONE_WITHIN).await;
                        slot.crashed = false;
                    }
                    (own.launch)(Profile::Person)
                } else {
                    if slot.crashed {
                        (own.remove)(&ws.id)
                            .await
                            .map_err(|e| err(ErrorCode::Engine, &e))?;
                        slot.crashed = false;
                    }
                    (own.launch)(Profile::Session(&ws.id))
                }
            }
            (None, Some(relaunch)) => relaunch(),
            (None, None) => {
                return Err(ErrorBody {
                    code: ErrorCode::Engine,
                    message: "the browser exited and this service cannot start another".into(),
                });
            }
        };
        // `close_browsers` waits for the slot's lock: a browser that does not
        // answer while it starts must not hold up the end of the service.
        let mut closed = self.browsers_closed.subscribe();
        let engine = tokio::select! {
            biased;
            _ = closed.wait_for(|closed| *closed) => {
                return Err(err(ErrorCode::Engine, "the service is stopping"));
            }
            engine = launch => engine.map_err(error)?,
        };
        let _ = self.forget_cookies.set(engine.forget_cookies_fn());
        let running = Arc::new(Running {
            engine,
            generation: self.next_generation.fetch_add(1, Ordering::Relaxed),
        });
        slot.empty_since = None;
        slot.running = Some(running.clone());
        Ok(running)
    }

    /// The generations of the browsers that run, without starting one.
    async fn live_generations(&self) -> HashSet<u64> {
        let mut live = HashSet::new();
        for slot in self.slots() {
            if let Some(r) = &slot.lock().await.running
                && !r.engine.exited()
            {
                live.insert(r.generation);
            }
        }
        live
    }

    /// A crashed browser taken out of `slot`: recorded as crashed, in the
    /// slot and by `mark_crashed` before its first await, so a cancelled
    /// call cannot leave it unrecorded; then its process reaped.
    async fn crashed_in(&self, slot: &mut Slot, r: &Running) {
        slot.crashed = true;
        self.mark_crashed(r.generation).await;
        r.engine.close().await;
    }

    /// Ends every browser and starts none after, waiting for each process
    /// to go: for a daemon about to delete their profiles. A session ending
    /// meanwhile holds its slot's lock until its browser is gone. A Firefox
    /// host deletes its own profile, which the end of this process cuts off.
    pub async fn close_browsers(&self) {
        self.admission.close();
        let slots = {
            let browsers = lock(&self.browsers);
            self.browsers_closed.send_replace(true);
            browsers.values().cloned().collect::<Vec<_>>()
        };
        for ws in workspaces(&*self.grants.read().await) {
            self.end_host(&ws, None);
        }
        // At once: each may take all the time it has to quit.
        futures_util::future::join_all(slots.iter().map(async |slot| {
            if let Some(r) = slot.lock().await.running.take() {
                r.engine.close().await;
            }
        }))
        .await;
        drop(self.firefox_hosts_run.write().await);
    }

    async fn session_ids(&self) -> Vec<String> {
        session_ids(&*self.grants.read().await)
    }

    /// Answers [`ClientMessage::Stop`]: only the owner, and only while no
    /// session exists. The grants stay read-locked until the stop is
    /// signalled, so no session is created in between. The acknowledgement
    /// is written first: once signalled, the daemon exits and may cancel
    /// this connection. `spare`, a hosted workspace's host token, leaves
    /// that workspace out of the sessions that refuse the stop, unless
    /// agents joined it: their grants refuse it too, by name.
    async fn stop(
        &self,
        token: &str,
        spare: Option<&str>,
        write: &mut WriteHalf,
    ) -> std::io::Result<()> {
        let grants = self.grants.read().await;
        if !matches!(grants.get(&digest(token)), Some(Grant::Owner)) {
            return reject(write, ErrorCode::Unauthorized, "stop needs the owner token").await;
        }
        let spared = match spare.map(|t| grants.get(&digest(t))) {
            None => None,
            Some(Some(Grant::Workspace(w, Access::Host))) if w.hosted.is_some() => Some(w),
            Some(_) => {
                let message = "spare takes a hosted workspace's host token";
                return reject(write, ErrorCode::Forbidden, message).await;
            }
        };
        let mut ids = session_ids(&grants);
        ids.retain(|id| Some(id) != spared.map(|w| &w.id));
        // Agents that joined the spared workspace, or resumed it, use it
        // as much as an agent session of their own.
        let mut joined: Vec<String> = spared
            .map(|w| w.pairing.grants())
            .unwrap_or_default()
            .into_iter()
            .map(|g| format!("{} ({})", g.name, g.grant))
            .collect();
        if grants.values().any(|g| {
            matches!(g, Grant::Workspace(w, Access::Resumed) if spared.is_some_and(|s| Arc::ptr_eq(s, w)))
        }) {
            joined.push("a resumed agent".into());
        }
        let mut busy = Vec::new();
        if !ids.is_empty() {
            busy.push(format!(
                "sessions keep the service running: {}",
                ids.join(", ")
            ));
        }
        if !joined.is_empty() {
            busy.push(format!(
                "agents joined to this window keep the service running: {}",
                joined.join(", ")
            ));
        }
        if !busy.is_empty() {
            return reject(write, ErrorCode::ServiceBusy, busy.join("; ")).await;
        }
        send(write, &ServerMessage::Stopping).await?;
        write.shutdown().await?;
        self.stop.notify_one();
        drop(grants);
        Ok(())
    }

    /// Resolves once a client asked the service to stop
    /// ([`ClientMessage::Stop`]); the daemon then exits.
    pub async fn stop_requested(&self) {
        self.stop.notified().await;
    }

    /// Resolves once the service has held no session and had no open
    /// connection for `idle`; the daemon then exits. Settled sessions count
    /// as sessions, settled spaces do not ([`session_ids`]). Checks every
    /// quarter of `idle`, at least every minute.
    pub async fn exit_when_unused(self: Arc<Self>, idle: Duration) {
        let mut tick = tokio::time::interval(check_period(idle));
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        let mut since = Instant::now();
        let mut seen = 0;
        loop {
            tick.tick().await;
            let sessions = self.session_ids().await;
            // Read last: a client can connect during the wait above, and an
            // exit now would close its connection.
            let clients = self.clients.open.load(std::sync::atomic::Ordering::Relaxed);
            // One that came and went since the last check is about to connect
            // again: a client asks for the status first (#1253).
            let connections = self.clients.ever.load(std::sync::atomic::Ordering::Relaxed);
            let came = std::mem::replace(&mut seen, connections) != connections;
            if clients > 0 || came || !sessions.is_empty() {
                since = Instant::now();
            } else if since.elapsed() >= idle {
                return;
            }
        }
    }

    /// Puts each browser to sleep once none of its workspaces has had a
    /// loaded tab for `idle` and no workspace call runs: the tabs live on as
    /// unloaded ones under the same ids, and the next call starts a new
    /// browser and hands them to it. Checks every quarter of `idle`, at
    /// least every minute; runs until dropped.
    pub async fn sleep_idle_browser(self: Arc<Self>, idle: Duration) {
        let mut tick = tokio::time::interval(check_period(idle));
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        loop {
            tick.tick().await;
            self.sleep_if_idle(idle).await;
        }
    }

    /// Deletes saved test sign-ins past their time, at once and then every
    /// hour; runs until dropped.
    pub async fn delete_old_sign_ins(self: Arc<Self>) {
        let mut tick = tokio::time::interval(Duration::from_secs(60 * 60));
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        loop {
            tick.tick().await;
            test_sign_in::sweep(&self.files_dir);
        }
    }

    /// One pass of [`Service::sleep_idle_browser`]: whether it stopped a
    /// browser.
    pub async fn sleep_if_idle(&self, idle: Duration) -> bool {
        self.exit_idle(idle, true).await
    }

    /// [`Service::sleep_if_idle`] that throws the workspaces' tabs away as a
    /// crash does, even with loaded tabs: for tests of what a browser's end
    /// does to them. Each workspace hears of it as a restart.
    #[doc(hidden)]
    pub async fn exit_ignoring_sessions(&self, idle: Duration) -> bool {
        self.exit_idle(idle, false).await
    }

    /// Each browser in turn; whether any stopped.
    async fn exit_idle(&self, idle: Duration, keep_tabs: bool) -> bool {
        let slots: Vec<_> = (lock(&self.browsers).iter())
            .map(|(key, slot)| (key.clone(), slot.clone()))
            .collect();
        let mut stopped = false;
        for (key, slot) in slots {
            let mut slot = slot.lock().await;
            stopped |= self.exit_idle_in(&key, &mut slot, idle, keep_tabs).await;
        }
        stopped
    }

    /// [`Service::exit_idle`] for the browser in slot `key`.
    async fn exit_idle_in(
        &self,
        key: &str,
        slot: &mut Slot,
        idle: Duration,
        keep_tabs: bool,
    ) -> bool {
        let Some(r) = slot.running.clone() else {
            return false;
        };
        // A session's own browser waits only for that session's calls, so
        // a busy session keeps no other one's browser awake.
        let mut served = workspaces(&*self.grants.read().await);
        served.retain(|w| key == SHARED || w.id == key);
        let idle_for = {
            let a = lock(&self.activity);
            let busy = match key {
                SHARED => a.in_flight > 0,
                _ => served.iter().any(|w| w.calls.load(Ordering::SeqCst) > 0),
            };
            (!busy).then(|| a.last.elapsed())
        };
        let Some(idle_for) = idle_for else {
            return false; // a call is in flight
        };
        // A sleep waits only for calls in flight: polling tabs or usage
        // keeps no page loaded, so it must not keep the engine awake.
        // How long no tab was loaded is `sleep`'s to judge.
        if !keep_tabs && idle_for < idle {
            return false;
        }
        // A crashed browser keeps nothing for anyone: it is noticed below.
        if keep_tabs && !r.engine.exited() {
            // A call starting now waits for the slot's lock, then starts a
            // new browser, on the profile this one wrote out as it closed.
            let empty_since = &mut slot.empty_since;
            if !self.sleep(&served, r.generation, idle, empty_since).await {
                return false;
            }
            // In its slot until it is gone: the end of the service cuts this
            // off, and `close_browsers` then ends it.
            r.engine.close().await;
            slot.running = None;
            return true;
        }
        if r.engine.exited() {
            slot.running = None;
            self.crashed_in(slot, &r).await;
        } else {
            r.engine.close().await;
            slot.running = None;
            let exited = Event::BrowserExited { crashed: false };
            self.announce(r.generation, exited).await;
        }
        true
    }

    /// Takes the tabs of the workspaces in `served` out of browser
    /// `generation` for its next one, unless a tab is loaded or a call is
    /// making or using a context. Whether the browser may be dropped.
    /// Nothing is announced: the tabs, their ids and what clients hold on
    /// them stay as they are. `empty_since` is the browser's own.
    async fn sleep(
        &self,
        served: &[Arc<WorkspaceEntry<Ctx<DynContext>>>],
        generation: u64,
        idle: Duration,
        empty_since: &mut Option<Instant>,
    ) -> bool {
        let mut bound = Vec::new();
        for w in served {
            // A hosted workspace has no browser to lose; a closed session's
            // context goes with the browser.
            if w.hosted.is_some() || w.session.is_closed() {
                continue;
            }
            // A binding in use is making or using a context.
            let Ok(b) = w.binding.try_lock() else {
                return false;
            };
            if b.context.as_ref().is_some_and(|(g, _)| *g == generation) {
                bound.push((w, b));
            }
        }
        // Only an engine that unloads tabs and takes them back keeps them.
        if !bound.is_empty() && !self.capabilities.contains(&Capability::Budget) {
            return false;
        }
        for (_, b) in &bound {
            let Some((_, context)) = &b.context else {
                continue;
            };
            match context.usage().await {
                Ok(usage) if usage.loaded_tabs == 0 && !context.downloads_pending() => {}
                _ => {
                    *empty_since = None;
                    return false;
                }
            }
        }
        // No tab is loaded: the browser sleeps once that has held for `idle`.
        let since = *empty_since.get_or_insert_with(Instant::now);
        if since.elapsed() < idle {
            return false;
        }
        // Carried only now, when the sleep is due. The bindings stay locked,
        // so no call loads a tab meanwhile. A failed save keeps the browser
        // awake rather than lose a session's logins.
        let mut listed = Vec::new();
        for (_, b) in &bound {
            let Some((_, context)) = &b.context else {
                continue;
            };
            match context.carry().await {
                Ok(carried) => listed.push(carried),
                Err(_) => return false,
            }
        }
        *empty_since = None;
        for ((w, mut b), tabs) in bound.into_iter().zip(listed) {
            b.asleep = Some(tabs);
            b.context = None;
            b.forwarder = None;
            lock(&w.tabs).sleep(generation);
            w.events.pause_feed(generation);
        }
        true
    }

    /// Records that the browser of `generation` crashed and, the first
    /// time, tells every workspace's stream. A call in flight at the crash,
    /// the next call and the idle check can each notice it first.
    async fn mark_crashed(&self, generation: u64) {
        let first = lock(&self.crashed).insert(generation);
        if first {
            let exited = Event::BrowserExited { crashed: true };
            self.announce(generation, exited).await;
        }
    }

    /// Ends every workspace's tab events of browser `generation` with
    /// `event`: that browser ended.
    async fn announce(&self, generation: u64, event: Event) {
        for w in workspaces(&*self.grants.read().await) {
            // A hosted workspace has no browser to lose.
            if w.hosted.is_none() {
                lock(&w.tabs).end(generation);
                w.events.end_feed(generation, event.clone());
            }
        }
    }

    fn crashed(&self, generation: u64) -> bool {
        lock(&self.crashed).contains(&generation)
    }

    /// The workspace's context in `browser`, made there if its old one was
    /// in a browser that ended; after a sleep it holds the old tabs, unloaded
    /// under their ids. A crash the workspace has not heard of yet
    /// is its answer instead.
    async fn context(
        &self,
        ws: &WorkspaceEntry<Ctx<DynContext>>,
        browser: &Running,
    ) -> Result<(Arc<Ctx<DynContext>>, u32, Option<Notice>), ErrorBody> {
        let mut b = ws.binding.lock().await;
        // A call that was running when its session closed gets no new context.
        if ws.session.is_closed() {
            return Err(err(ErrorCode::Unauthorized, "invalid token"));
        }
        if let Some((generation, context)) = &b.context
            && *generation == browser.generation
        {
            return Ok((context.clone(), b.epoch, None));
        }
        match b.context.take() {
            Some((old, _)) if self.crashed(old) => {
                b.epoch += 1;
                b.forwarder = None;
                return Err(crashed_error());
            }
            Some(_) => {
                b.epoch += 1;
                b.restart_owed = true;
            }
            // The crash was reported already, or making a context failed.
            None => {}
        }
        // Owed until a context exists: a failure here keeps the notice for
        // the next call.
        let context = Arc::new(self.new_context(&browser.engine).await?);
        if let Some(carried) = b.asleep.clone() {
            context.adopt_unloaded(carried).await.map_err(error)?;
            b.asleep = None;
        }
        let feed = (browser.generation, b.epoch);
        if self.capabilities.contains(&Capability::Downloads)
            || self.capabilities.contains(&Capability::FilePicker)
        {
            context.set_app_requests(app_requests::Broker::bind(&ws.events, &ws.leases, b.epoch));
        }
        tab_lifecycle::Tabs::observe(&ws.tabs, context.as_ref(), browser.generation, b.epoch);
        b.forwarder = self.forward(&context, &ws.events, feed);
        b.context = Some((browser.generation, context.clone()));
        let notice = std::mem::take(&mut b.restart_owed).then_some(Notice::Restarted);
        Ok((context, b.epoch, notice))
    }

    async fn new_context(&self, engine: &DynEngine) -> Result<Ctx<DynContext>, ErrorBody> {
        let context = engine.create_context().await.map_err(error)?;
        if self.max_loaded_tabs.is_some() {
            context
                .set_max_loaded_tabs(self.max_loaded_tabs)
                .map_err(error)?;
        }
        Ok(Ctx::Local(context))
    }

    /// After a call failed because the browser crashed: the workspace has
    /// heard of it, so its next call runs in a new browser.
    async fn crash_reported(&self, ws: &WorkspaceEntry<Ctx<DynContext>>, generation: u64) {
        let mut b = ws.binding.lock().await;
        if b.context.as_ref().is_some_and(|(g, _)| *g == generation) {
            b.context = None;
            b.forwarder = None;
            b.epoch += 1;
        }
    }

    /// Starts copying the tab events of `context`, in browser `generation`,
    /// into `events`, with tab ids as the workspace's clients see them in
    /// `epoch`. `None` when the engine pushes no events.
    fn forward(
        &self,
        context: &Arc<Ctx<DynContext>>,
        events: &Arc<Stream>,
        feed: (u64, u32),
    ) -> Option<Forwarder> {
        if !self.capabilities.contains(&Capability::Events) {
            return None;
        }
        self.pipe(context, events, feed)
    }

    /// [`Service::forward`] for an engine already known to push events.
    fn pipe(
        &self,
        context: &Arc<Ctx<DynContext>>,
        events: &Arc<Stream>,
        feed: (u64, u32),
    ) -> Option<Forwarder> {
        let from = context.events().ok()?;
        events.start_feed(feed.0);
        // A browser's context ends with its binding; a hosted one lives as
        // long as its workspace, which aborts this task when it goes.
        let hold = matches!(**context, Ctx::Hosted(_)).then(|| context.clone());
        let pipe = Pipe {
            context: Arc::downgrade(context),
            to: events.clone(),
            feed,
            nonce: self.nonce.clone(),
        };
        let task = tokio::spawn(async move {
            let _hold = hold;
            pipe.run(from).await;
        });
        Some(Forwarder(task.abort_handle()))
    }

    /// Serves an [`Op::Subscribe`] connection: the workspace's events from
    /// `events`, until the client sends anything or hangs up. A client that
    /// reads slowly only blocks this connection; the stream drops what it
    /// cannot keep and signals the loss. Join requests reach `host`
    /// subscribers only.
    async fn stream_events(
        mut events: broadcast::Receiver<Recorded>,
        view: EventView<'_>,
        reader: &mut BufReader<ReadHalf>,
        ahead: &mut Vec<u8>,
        write: &mut WriteHalf,
    ) -> std::io::Result<()> {
        loop {
            if !ahead.is_empty() {
                return Ok(());
            }
            tokio::select! {
                event = events.recv() => {
                    let event = match event {
                        Ok(e) => view.filter(e),
                        Err(broadcast::error::RecvError::Lagged(n)) => Some(view.lagged(n)),
                        Err(broadcast::error::RecvError::Closed) => return Ok(()),
                    };
                    let Some(event) = event else { continue };
                    // A client that stops reading can still end the stream.
                    let message = ServerMessage::Event { event };
                    tokio::select! {
                        sent = send(write, &message) => sent?,
                        _ = reader.read_buf(ahead) => return Ok(()),
                    }
                }
                read = reader.read_buf(ahead) => {
                    read?;
                    return Ok(());
                }
            }
        }
    }

    /// Starts an [`Op::Watch`] (#9): the session's first frame of `tab`,
    /// with the session held from here until the [`Watching`] drops.
    async fn watch_start(
        &self,
        conn: u64,
        session: &str,
        tab: &str,
    ) -> Result<Watching<Ctx<DynContext>>, ErrorBody> {
        let entry = self.find_session(session).await?;
        entry.watchers.fetch_add(1, Ordering::Relaxed);
        let mut watching = Watching {
            entry,
            tab: tab.to_owned(),
            first: None,
        };
        // A window starts to watch a tab as it sends it somewhere, and the
        // engine has no picture of a page between documents. One try can last
        // until a slow page comes, and fail then: each page gets its own time.
        let mut failing_since = None;
        let mut page = None;
        let mut wait = FIRST_FRAME_RETRY;
        // A Firefox that dies here is known to be gone only a moment later.
        let no_host = || self.declares(&watching.entry).is_err();
        let first = loop {
            // Asked again after each wait: another host can have come.
            let entry = &watching.entry;
            if entry.hosted.is_some() && !self.caps(entry).contains(&Capability::Drive) {
                return Err(err(
                    ErrorCode::Unsupported,
                    "a hosted session's tabs are already visible in its app",
                ));
            }
            match self.watch_frame(&watching, conn).await {
                Err(e)
                    if e.code == ErrorCode::Engine
                        || e.code == ErrorCode::HostUnavailable && no_host() =>
                {
                    let now = page_revision(&watching).await.or(page);
                    if page.is_some() && now != page {
                        failing_since = None;
                        wait = FIRST_FRAME_RETRY;
                    }
                    page = now;
                    let since = failing_since.get_or_insert_with(tokio::time::Instant::now);
                    if since.elapsed() >= FIRST_FRAME_WITHIN {
                        return Err(e);
                    }
                    tokio::time::sleep(wait).await;
                    wait = (wait * 2).min(FIRST_FRAME_RETRY_MAX);
                }
                first => break first?,
            }
        };
        watching.first = Some(self.measured(&watching, first).await);
        Ok(watching)
    }

    async fn watch_clip(
        &self,
        entry: &Arc<WorkspaceEntry<Ctx<DynContext>>>,
        conn: u64,
        tab: &str,
        reference: Option<&str>,
    ) -> Result<Reply, ErrorBody> {
        let grant = Grant::Workspace(entry.clone(), Access::Owner);
        let dispatch = Dispatch::default();
        let tab = canonical_tab(tab);
        if let Some(reference) = reference {
            let op = Op::Screenshot {
                tab,
                area: Area::Recording(reference.to_owned()),
            };
            return self.run_op(&grant, conn, op, &dispatch).await.0;
        }
        let mut events = entry.events.sender.subscribe();
        let start = Op::PickStart { tab: tab.clone() };
        self.run_op(&grant, conn, start, &dispatch).await.0?;
        let wait = async {
            while let Ok(record) = events.recv().await {
                match record.event {
                    Event::Picked {
                        tab: picked,
                        r#ref,
                        revision,
                        ..
                    } if picked == tab => {
                        return Ok(Reply::ClipTarget {
                            reference: r#ref,
                            revision,
                        });
                    }
                    Event::PickCancelled { tab: ended } | Event::TabClosed { tab: ended }
                        if ended == tab =>
                    {
                        break;
                    }
                    Event::BrowserExited { .. } => break,
                    _ => {}
                }
            }
            Err(err(ErrorCode::BadRequest, "element pick ended"))
        };
        tokio::time::timeout(std::time::Duration::from_secs(30), wait)
            .await
            .map_err(|_| err(ErrorCode::Timeout, "element pick timed out"))?
    }

    /// The watched tab's viewport now, as an owner's screenshot in its
    /// session: a read, so it works while a person or an agent drives the
    /// tab, and it counts as use of the tab. Unlike an agent's, it shows the
    /// person's note markers.
    async fn watch_frame(
        &self,
        watching: &Watching<Ctx<DynContext>>,
        conn: u64,
    ) -> Result<WatchFrame, ErrorBody> {
        watching.entry.has_browser()?;
        let grant = Grant::Workspace(watching.entry.clone(), Access::Owner);
        let op = Op::Screenshot {
            tab: watching.tab.clone(),
            area: Area::Viewport,
        };
        let dispatch = Dispatch::default();
        match Box::pin(self.run_op(&grant, conn, op, &dispatch)).await.0? {
            Reply::Screenshot {
                png_base64,
                revision,
                ..
            } => Ok(WatchFrame {
                image: WatchImage::Encoded(Arc::new(png_base64)),
                revision,
                format: FrameFormat::Png,
                css_size: None,
                url: self.watch_url(watching, conn).await.ok(),
            }),
            other => Err(err(
                ErrorCode::Engine,
                &format!("a screenshot answered {other:?}"),
            )),
        }
    }

    /// `frame` with the viewport size it shows, for the client to map its
    /// points to the page; without one when the engine cannot tell.
    async fn measured(
        &self,
        watching: &Watching<Ctx<DynContext>>,
        mut frame: WatchFrame,
    ) -> WatchFrame {
        if let Some((ws, tab)) = watched_tab(watching).await {
            frame.css_size = ws.viewport(&tab).await.ok();
        }
        frame
    }

    /// Whether the watched tab is the one a person drives now.
    fn driven(&self, watching: &Watching<Ctx<DynContext>>) -> bool {
        self.drive.borrow().as_ref().is_some_and(|d| {
            d.driven.session == watching.entry.id && d.driven.tab == canonical_tab(&watching.tab)
        })
    }

    /// The watched tab's address. Fails as a capture of the tab would once
    /// it, its browser or its session is gone; a frame stream sends nothing
    /// more then.
    async fn watch_url(
        &self,
        watching: &Watching<Ctx<DynContext>>,
        conn: u64,
    ) -> Result<String, ErrorBody> {
        watching.entry.has_browser()?;
        let grant = Grant::Workspace(watching.entry.clone(), Access::Owner);
        let op = Op::TabInfo {
            tab: watching.tab.clone(),
        };
        let dispatch = Dispatch::default();
        match Box::pin(self.run_op(&grant, conn, op, &dispatch)).await.0? {
            Reply::TabInfo { url, .. } => Ok(url),
            other => Err(err(
                ErrorCode::Engine,
                &format!("tab info answered {other:?}"),
            )),
        }
    }

    /// Serves a started [`Op::Watch`]: a frame at most every `1 /
    /// view.watch_fps` seconds, only when the page or its address changed,
    /// until the client sends anything or hangs up, or the tab or session
    /// ends. While a person drives the tab ([`Op::Drive`]), the frames are the engine's
    /// frame stream at most every `1 / view.drive_fps` seconds instead.
    /// Capturing does not wait for the socket: a frame the client has not
    /// read yet is replaced by the next one.
    async fn watch_stream(
        &self,
        conn: u64,
        watching: Watching<Ctx<DynContext>>,
        reader: &mut BufReader<ReadHalf>,
        ahead: &mut Vec<u8>,
        write: &mut WriteHalf,
    ) -> std::io::Result<()> {
        if !ahead.is_empty() {
            return Ok(());
        }
        let watched = self.watch_frames(conn, watching, async |tab, mut latest| {
            while latest.changed().await.is_ok() {
                let next = latest.borrow_and_update().clone();
                let message = match next {
                    Ok(frame) => ServerMessage::Frame {
                        tab: tab.to_owned(),
                        png_base64: frame.image.base64(),
                        revision: frame.revision,
                        format: frame.format,
                        css_width: frame.css_size.map(|s| s[0]),
                        css_height: frame.css_size.map(|s| s[1]),
                        url: frame.url,
                    },
                    Err(error) => return send(write, &ServerMessage::WatchEnded { error }).await,
                };
                send(write, &message).await?;
            }
            Ok(())
        });
        tokio::select! {
            sent = watched => sent,
            read = reader.read_buf(ahead) => read.map(drop),
        }
    }

    async fn watch_frames<T>(
        &self,
        conn: u64,
        mut watching: Watching<Ctx<DynContext>>,
        deliver: impl AsyncFnOnce(
            &str,
            tokio::sync::watch::Receiver<Result<WatchFrame, ErrorBody>>,
        ) -> T,
    ) -> T {
        let file = settings::File::read(&self.files_dir).unwrap_or_default();
        let period = |key, default| {
            let fps = match settings::resolve(key, None, None, &file) {
                Ok((_, settings::Parsed::Count(Some(n)))) => n,
                _ => default,
            };
            Duration::from_secs(1) / fps as u32
        };
        let (period, drive_period) = (
            period(Key::WatchFps, WATCH_FPS),
            period(Key::DriveFps, DRIVE_FPS),
        );
        let first = watching
            .first
            .take()
            .expect("a started watch has its first frame");
        let mut last = Some(first.image.clone());
        let mut url = first.url.clone();
        // Only `deliver` writes, so the end never cuts into a frame being
        // written: it replaces any unsent frame and goes out after the one
        // in flight.
        let (frames, mut latest) = tokio::sync::watch::channel(Ok(first));
        latest.mark_changed();
        let mut drive = self.drive.subscribe();
        // Chromium can echo a cropped screenshot into the screencast with
        // the crop's dimensions. A watch must keep mapping input against
        // the viewport. Use ordinary watch frames while sampling crops.
        let watched_id = canonical_tab(&watching.tab);
        let watched = self.driven_tab(&watching.entry, &watched_id);
        let needs_snapshot = || {
            let clipping = watching.entry.events.tab_secrets.clipping(&watched_id);
            lock(&watched.open).needs_viewport_snapshot(clipping)
        };
        let capture = async {
            let mut tick = tokio::time::interval_at(tokio::time::Instant::now() + period, period);
            tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
            // Held while the page is still: until the engine counts a change,
            // the watch takes no screenshot, which costs the browser a paint.
            // A page that keeps changing is captured at each tick without it.
            let mut changes: Option<clast_browser_engine::Changes> = None;
            let mut counts_changes = true;
            let mut unchanged = 0;
            let mut captured = tokio::time::Instant::now();
            loop {
                if drive.has_changed().unwrap_or(false) {
                    unchanged = 0;
                }
                drive.mark_unchanged();
                // An engine that cannot stream the tab (a recording holds
                // its screencast) keeps the watch rate.
                let stream = match self.driven(&watching) && !needs_snapshot() {
                    true => match watched_tab(&watching).await {
                        // A start can wait for the page; a hand back does
                        // not wait for the start.
                        Some((ws, tab)) => tokio::select! {
                            stream = ws.frames(&tab) => stream.ok(),
                            _ = drive.changed() => {
                                unchanged = 0;
                                continue;
                            }
                        },
                        None => None,
                    },
                    false => None,
                };
                if let Some(mut stream) = stream {
                    // The first frame after the hand back is new.
                    last = None;
                    changes = None;
                    stream.mark_changed();
                    loop {
                        tokio::select! {
                            changed = stream.changed() => {
                                if changed.is_err() || needs_snapshot() {
                                    break;
                                }
                                let frame = stream.borrow_and_update().clone();
                                if let Some(frame) = frame {
                                    let frame = WatchFrame::streamed(frame, url.clone());
                                    frames.send_modify(|next| *next = Ok(frame));
                                    tokio::time::sleep(drive_period).await;
                                }
                            }
                            _ = drive.changed() => break,
                            // The stream goes quiet when its tab closes, and
                            // its frames do not name the page.
                            _ = tick.tick() => match self.watch_url(&watching, conn).await {
                                _ if needs_snapshot() => break,
                                Err(e) if ends_watch(e.code) => {
                                    frames.send_modify(|next| *next = Err(e));
                                    return std::future::pending().await;
                                }
                                now => {
                                    let now = now.ok();
                                    if now != url {
                                        url = now;
                                        frames.send_modify(|next| {
                                            if let Ok(frame) = next {
                                                frame.url.clone_from(&url);
                                            }
                                        });
                                    }
                                }
                            },
                        }
                    }
                    continue;
                }
                // A hosted tab has no stream: while a person drives it, it is
                // captured at their rate instead, and less often while it
                // stays the same, until their next input.
                let polled = watching.entry.hosted.is_some() && self.driven(&watching);
                let next = captured + drive_period * unchanged.clamp(1, 12);
                tokio::select! {
                    () = tokio::time::sleep_until(next), if polled => {}
                    _ = tick.tick(), if !polled => {}
                    _ = drive.changed() => {
                        unchanged = 0;
                        continue;
                    }
                }
                let still = changes
                    .as_ref()
                    .is_some_and(|seen| matches!(seen.has_changed(), Ok(false)));
                if still && captured.elapsed() < WATCH_RECHECK {
                    match self.watch_url(&watching, conn).await {
                        // A new address comes with a frame.
                        Ok(now) if url.as_ref() != Some(&now) => {}
                        Err(e) if ends_watch(e.code) => {
                            frames.send_modify(|next| *next = Err(e));
                            return std::future::pending().await;
                        }
                        _ => continue,
                    }
                }
                // Before the capture: what changes during it counts.
                changes = changes.filter(|seen| seen.has_changed().is_ok());
                if let Some(seen) = &mut changes {
                    seen.mark_unchanged();
                }
                let frame = self.watch_frame(&watching, conn).await;
                captured = tokio::time::Instant::now();
                let same_image = matches!(&frame, Ok(frame) if last.as_ref() == Some(&frame.image));
                if !same_image {
                    changes = None;
                } else if changes.is_none()
                    && counts_changes
                    && let Some((ws, tab)) = watched_tab(&watching).await
                {
                    // Its first count, for how the page looks by then, brings
                    // one more capture: nothing is lost between the two.
                    match ws.changes(&tab).await {
                        Ok(seen) => changes = Some(seen),
                        Err(EngineError::Unsupported(_)) => counts_changes = false,
                        Err(_) => {}
                    }
                }
                match frame {
                    Ok(frame) if !same_image || frame.url != url => {
                        unchanged = 0;
                        last = Some(frame.image.clone());
                        url.clone_from(&frame.url);
                        let frame = self.measured(&watching, frame).await;
                        frames.send_modify(|next| *next = Ok(frame));
                    }
                    Ok(_) => unchanged += 1,
                    Err(e) if ends_watch(e.code) => {
                        frames.send_modify(|next| *next = Err(e));
                        return std::future::pending().await;
                    }
                    // A page between documents, a dialog or a slow engine:
                    // the next tick tries again.
                    Err(_) => {}
                }
            }
        };
        tokio::select! {
            () = capture => unreachable!("watch capture waits for delivery after publishing its end"),
            sent = deliver(&watching.tab, latest) => sent,
        }
    }

    /// Serves an [`Op::NoteClaims`] connection (#823): its claim and release
    /// requests, and the workspace's events that concern its claims, on
    /// one socket in the order they happen. Its claims end when it hangs up.
    async fn claim_stream(
        &self,
        grant: &Grant<Ctx<DynContext>>,
        w: &WorkspaceEntry<Ctx<DynContext>>,
        conn: u64,
        (mut events, reader, ahead, write): (
            broadcast::Receiver<Recorded>,
            &mut BufReader<ReadHalf>,
            &mut Vec<u8>,
            &mut WriteHalf,
        ),
    ) -> std::io::Result<()> {
        let view = grant.event_view();
        // The event the last turn waited for, not handled yet.
        let mut received: Option<Recorded> = None;
        loop {
            // Whole requests already read run first, each before any event
            // that comes after it; at most a batch per turn, so a client
            // that keeps sending cannot hold up its own events.
            let mut batch = 0;
            while batch < CLAIM_BATCH
                && let Some(end) = ahead.iter().position(|&b| b == b'\n')
            {
                batch += 1;
                if end as u64 >= MAX_LINE {
                    let e = format!("message longer than {MAX_LINE} bytes");
                    return reject(write, ErrorCode::BadRequest, e).await;
                }
                let Some(msg) = read_message(reader, ahead, MAX_LINE).await? else {
                    return Ok(());
                };
                let (id, op) = match msg {
                    Ok(ClientMessage::Request {
                        id,
                        op,
                        action: None,
                    }) => (id, op),
                    Ok(ClientMessage::Request {
                        action: Some(_), ..
                    }) => {
                        let e = "a note_claims connection takes no action ids";
                        return reject(write, ErrorCode::BadRequest, e).await;
                    }
                    Ok(_) => {
                        let e = "a note_claims connection takes only requests";
                        return reject(write, ErrorCode::BadRequest, e).await;
                    }
                    Err(e) => {
                        if reply_malformed_request(write, e).await? {
                            continue;
                        }
                        return Ok(());
                    }
                };
                agent_called(grant);
                let tab = match &op {
                    Op::NoteClaim { tab } | Op::NoteRelease { tab } => Some(canonical_tab(tab)),
                    _ => None,
                };
                let outside = grant
                    .tab_scope()
                    .is_some_and(|scope| !scope.allows(&op, tab.as_deref()));
                let mut result = match op {
                    Op::NoteClaim { .. } | Op::NoteRelease { .. } if outside => {
                        Err(forbidden(OUTSIDE_TAB_GRANT))
                    }
                    Op::NoteClaim { .. } | Op::NoteRelease { .. } => {
                        // A client that hangs up gives up on the reply: its
                        // claims end now, not when a slow check finishes.
                        let dispatched = Dispatch::default();
                        let run = self.run(grant, conn, op, &dispatched);
                        tokio::pin!(run);
                        loop {
                            tokio::select! {
                                done = &mut run => break done.0,
                                read = reader.read_buf(ahead) => match read {
                                    Ok(0) | Err(_) => return Ok(()),
                                    Ok(_) if ahead.len() as u64 > MAX_LINE => {
                                        let e = format!("more than {MAX_LINE} bytes sent ahead of a reply");
                                        return reject(write, ErrorCode::BadRequest, e).await;
                                    }
                                    Ok(_) => {}
                                },
                            }
                        }
                    }
                    _ => Err(ErrorBody {
                        code: ErrorCode::BadRequest,
                        message: "a note_claims connection takes only note_claim and note_release"
                            .into(),
                    }),
                };
                // As in `respond`, a refusal tells nothing of the tab it names.
                let (identity, close_reason) = if outside {
                    (None, None)
                } else {
                    let (identity, reason) = self.reply_identity(w, tab, &mut result);
                    (Some(identity), reason)
                };
                let result = match result {
                    Ok(reply) => Outcome::Ok(reply),
                    Err(body) => Outcome::Err(body),
                };
                let response = ServerMessage::Response {
                    id,
                    result,
                    notice: None,
                    identity,
                    close_reason,
                };
                if !send_watching(write, reader, ahead, &response).await? {
                    return Ok(());
                }
            }
            if ahead.len() as u64 > MAX_LINE {
                let e = format!("message longer than {MAX_LINE} bytes");
                return reject(write, ErrorCode::BadRequest, e).await;
            }
            // Published events in their order, a batch per turn. A close or
            // a browser's exit ended its claims when the stream recorded it,
            // so the claimant hears the end where the event stands: after
            // the changes before it.
            let mut more = false;
            for _ in 0..CLAIM_BATCH {
                let record = match received.take().map_or_else(|| events.try_recv(), Ok) {
                    Ok(e) => e,
                    Err(broadcast::error::TryRecvError::Lagged(n)) => Recorded::lagged(n),
                    Err(broadcast::error::TryRecvError::Empty) => break,
                    Err(broadcast::error::TryRecvError::Closed) => return Ok(()),
                };
                for event in claim_events(&w.events.claims, conn, &view, record) {
                    if !send_watching(write, reader, ahead, &ServerMessage::Event { event }).await?
                    {
                        return Ok(());
                    }
                }
                more = true;
            }
            more &= !events.is_empty();
            tokio::select! {
                // Handled at the top of the next turn, in order.
                event = events.recv() => match event {
                    Ok(e) => received = Some(e),
                    Err(broadcast::error::RecvError::Lagged(n)) => received = Some(Recorded::lagged(n)),
                    Err(broadcast::error::RecvError::Closed) => return Ok(()),
                },
                read = reader.read_buf(ahead), if !ahead.contains(&b'\n') => {
                    if read? == 0 {
                        return Ok(());
                    }
                }
                // Requests or events left over from a batch run next turn.
                () = std::future::ready(()), if more || ahead.contains(&b'\n') => {}
            }
        }
    }

    pub async fn serve(self: Arc<Self>, listener: Listener) -> std::io::Result<()> {
        self.journal.start();
        loop {
            let (stream, _) = listener.accept().await?;
            let Ok(permit) = self.handshakes.clone().try_acquire_owned() else {
                continue; // too many unauthenticated peers: drop this one
            };
            let service = self.clone();
            let client = Connected::count(&self.clients);
            tokio::spawn(async move {
                let _ = service.connection(stream, permit).await;
                drop(client);
            });
        }
    }

    /// Lets the writer finish the events already queued before daemon exit.
    pub async fn flush_journal(&self) {
        self.journal.flush().await;
    }

    async fn connection(
        &self,
        stream: local::Stream,
        handshake: OwnedSemaphorePermit,
    ) -> std::io::Result<()> {
        let peer = identity::peer(&stream);
        let (read, mut write) = stream.into_split();
        let mut reader = BufReader::new(read);

        // Bytes read past the message being handled: the start of the next.
        let mut ahead = Vec::new();
        let hello = read_message(&mut reader, &mut ahead, MAX_HELLO);
        let hello = tokio::time::timeout(HANDSHAKE_TIMEOUT, hello);
        let Ok(hello) = hello.await else {
            return reject(&mut write, ErrorCode::Unauthorized, "no hello in time").await;
        };
        let mut multiplex = false;
        let grant = match hello? {
            Some(Ok(
                hello @ (ClientMessage::Hello { .. } | ClientMessage::PrivateHello { .. }),
            )) => {
                let private = matches!(hello, ClientMessage::PrivateHello { .. });
                let (ClientMessage::Hello { protocol, token }
                | ClientMessage::PrivateHello { protocol, token }) = hello
                else {
                    unreachable!("matched above")
                };
                let Some(version) = clast_browser_protocol::v4::Version::negotiate(protocol) else {
                    return reject(
                        &mut write,
                        ErrorCode::BadRequest,
                        format!(
                            "protocol {protocol} unsupported, service speaks {PROTOCOL_MIN} to {}",
                            clast_browser_protocol::v4::PROTOCOL_VERSION
                        ),
                    )
                    .await;
                };
                multiplex = version == clast_browser_protocol::v4::Version::V4;
                let grant = match self.grants.read().await.get(&digest(&token)).cloned() {
                    Some(g) => g,
                    None => {
                        return reject(&mut write, ErrorCode::Unauthorized, "invalid token").await;
                    }
                };
                // Refused before the connection counts or holds anything (#610).
                let agent_of_private = matches!(
                    &grant,
                    Grant::Workspace(w, Access::Agent | Access::Resumed) if w.private_test
                );
                if private && !agent_of_private {
                    let why = "this token is not an agent token of a private test workspace";
                    return reject(&mut write, ErrorCode::Forbidden, why).await;
                }
                grant
            }
            Some(Ok(ClientMessage::Pair { protocol })) => {
                if !(PROTOCOL_MIN..=PROTOCOL_VERSION).contains(&protocol) {
                    let e = format!(
                        "protocol {protocol} unsupported, service speaks {PROTOCOL_MIN} to {PROTOCOL_VERSION}"
                    );
                    return reject(&mut write, ErrorCode::BadRequest, e).await;
                }
                Grant::Pairing
            }
            Some(Ok(ClientMessage::HostHello {
                protocol,
                token,
                engine,
                capabilities,
            })) => {
                let peer = (reader, ahead, write);
                return self
                    .host_connection(protocol, &token, &engine, &capabilities, handshake, peer)
                    .await;
            }
            Some(Ok(ClientMessage::Status)) => {
                let sessions = self.session_ids().await;
                let status = ServerMessage::Status {
                    protocol_min: PROTOCOL_MIN,
                    protocol_max: clast_browser_protocol::v4::PROTOCOL_VERSION,
                    build: lock(&self.build).clone(),
                    sessions,
                };
                send(&mut write, &status).await?;
                return write.shutdown().await;
            }
            Some(Ok(ClientMessage::Stop { token, spare })) => {
                return self.stop(&token, spare.as_deref(), &mut write).await;
            }
            Some(Ok(_)) => {
                return reject(
                    &mut write,
                    ErrorCode::Unauthorized,
                    "send hello with a token first",
                )
                .await;
            }
            Some(Err(e)) => return reject(&mut write, ErrorCode::BadRequest, e.message).await,
            None => return Ok(()),
        };
        // A grant revoked between the lookup and here has no watch left.
        // Held while the connection lasts: "this time" grants count it.
        let (idle, max) = *lock(&self.this_time);
        let held = match &grant {
            Grant::Workspace(w, Access::Tab { .. }) if w.session.is_closed() => {
                return reject(&mut write, ErrorCode::Unauthorized, "invalid token").await;
            }
            Grant::Workspace(
                w,
                Access::Paired(id)
                | Access::Feature(id)
                | Access::App(id)
                | Access::Tab { grant: id, .. },
            ) => match w.pairing.hold(id, idle, max) {
                Some(held) => Some(held),
                None => {
                    return reject(&mut write, ErrorCode::Unauthorized, "invalid token").await;
                }
            },
            _ => None,
        };
        let revoked = held.as_ref().map(|held| held.revoked.clone());
        drop(handshake);
        let role = match &grant {
            Grant::Owner => Role::Owner,
            Grant::Pairing => Role::Pairing,
            Grant::Workspace(w, Access::Host) => Role::Host {
                workspace: w.id.clone(),
                events: Vec::new(),
            },
            Grant::Workspace(w, Access::Feature(_)) => Role::Feature {
                workspace: w.id.clone(),
            },
            Grant::Workspace(w, Access::App(_)) => Role::App {
                workspace: w.id.clone(),
            },
            Grant::Workspace(w, Access::Tab { share, .. }) => Role::Tab {
                workspace: w.id.clone(),
                tab: share.root.clone(),
            },
            Grant::Workspace(w, _) => Role::Workspace {
                workspace: w.id.clone(),
            },
        };
        // Counted before the welcome, so a client that has connected is
        // already listed.
        let closed = match &grant {
            Grant::Workspace(w, _) => Some(w.session.watch()),
            _ => None,
        };
        let _host = match &grant {
            Grant::Workspace(w, Access::Host) => Some(Counted::enter(&w.hosts)),
            _ => None,
        };
        let _agent = match &grant {
            Grant::Workspace(w, Access::Agent | Access::Resumed | Access::Paired(_)) => {
                Some(w.session.connected())
            }
            _ => None,
        };
        // Holds the workspace's "this time" site sign-ins: any agent token
        // of it does, a resumed one too.
        let _signin = match &grant {
            Grant::Workspace(w, Access::Agent | Access::Resumed | Access::Paired(_)) => {
                let (held, ended) = self.signins.hold(&w.id, *lock(&self.this_time));
                if ended {
                    self.clean_signins_later();
                }
                Some(held)
            }
            _ => None,
        };
        // Likewise a join grant's connection holds the grant's "this time"
        // login fills.
        let _filling = match &grant {
            Grant::Workspace(_, Access::Paired(id)) => {
                let key = signin::grant_key(id);
                let (held, ended) = self.signins.hold(&key, *lock(&self.this_time));
                if ended {
                    self.clean_signins_later();
                }
                Some(held)
            }
            _ => None,
        };
        if multiplex {
            v4::welcome(&mut write, role).await?;
        } else {
            send(&mut write, &ServerMessage::Welcome { role }).await?;
        }
        let conn = self
            .next_connection
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        if let Grant::Workspace(w, access) = &grant
            && let (Some(grant), Some(revoked)) = (access.overlay_grant(), &revoked)
        {
            w.overlays.connected(grant, conn, revoked);
        }
        lock(&self.peers).insert(conn, peer);
        let agent = held.as_ref().map(|held| held.agent.clone());
        let requests = async {
            if multiplex {
                Box::pin(self.requests_v4(&grant, conn, agent, reader, write)).await
            } else {
                Box::pin(self.requests(&grant, conn, agent, reader, ahead, write)).await
            }
        };
        let mut requests = Box::pin(requests);
        // Revoking a grant, or closing the workspace, closes its
        // connections: dropping the requests drops the socket.
        let served = tokio::select! {
            biased;
            () = flagged(revoked) => Ok(()),
            () = flagged(closed) => Ok(()),
            served = &mut requests => served,
        };
        lock(&self.peers).remove(&conn);
        // After that: a drive that ends here lets a hand back go on, which
        // looks whether the connection is still there.
        drop(requests);
        if matches!(grant, Grant::Owner | Grant::Workspace(_, Access::App(_))) {
            self.release_drive(conn).await;
        }
        if let Grant::Workspace(w, access) = &grant
            && let Some(grant) = access.overlay_grant()
        {
            w.overlays.disconnected(grant, conn).await;
        }
        if let Grant::Workspace(w, access) = &grant {
            // Direct host recordings end here. Watch clips keep their own
            // scope through any in-flight capture and viewport restoration.
            if *access == Access::Host {
                w.events.tab_secrets.end_clip(conn);
            }
            w.events.claims.release_all(conn, |e| w.events.send(e));
            lock(&w.notes).disconnected(conn);
            w.pairing.closed(conn, &|e| w.events.send(e));
            w.uploads.closed(conn);
            self.release_holds(w, conn).await;
            self.release_pickers(w, conn).await;
            self.release_leases(w, conn).await;
        }
        served
    }

    /// Serves a host connection (#676): the app that hosts a hosted
    /// workspace's tabs. Calls the workspace's context makes go out as
    /// [`ServerMessage::HostCall`]; the host's replies and events come back
    /// in. Ends when the host hangs up or counts as gone; the tabs stay.
    async fn host_connection(
        &self,
        protocol: u32,
        token: &str,
        engine: &str,
        declared: &[String],
        handshake: OwnedSemaphorePermit,
        (mut reader, mut ahead, mut write): (BufReader<ReadHalf>, Vec<u8>, WriteHalf),
    ) -> std::io::Result<()> {
        if !(PROTOCOL_MIN..=PROTOCOL_VERSION).contains(&protocol) {
            let e = format!(
                "protocol {protocol} unsupported, service speaks {PROTOCOL_MIN} to {PROTOCOL_VERSION}"
            );
            return reject(&mut write, ErrorCode::BadRequest, e).await;
        }
        let grant = self.grants.read().await.get(&digest(token)).cloned();
        let (ws, hosted, closed) = match grant {
            Some(Grant::Workspace(w, Access::Host)) => match &w.hosted {
                Some(h) => (w.clone(), h.clone(), w.session.watch()),
                None => {
                    let e = "this workspace is not hosted";
                    return reject(&mut write, ErrorCode::Forbidden, e).await;
                }
            },
            Some(Grant::Workspace(..)) => {
                let e = "only the workspace's host token can host it";
                return reject(&mut write, ErrorCode::Forbidden, e).await;
            }
            Some(Grant::Owner) => {
                let e = "an owner token cannot host a workspace";
                return reject(&mut write, ErrorCode::Forbidden, e).await;
            }
            Some(Grant::Pairing) | None => {
                return reject(&mut write, ErrorCode::Unauthorized, "invalid token").await;
            }
        };
        let Ok(mut session) = hosted.attach(engine, declared) else {
            let e = "this workspace already has a live host";
            return reject(&mut write, ErrorCode::HostTaken, e).await;
        };
        session.ask_apps(app_requests::Broker::bind(&ws.events, &ws.leases, 0));
        // The engines of an app's own tabs. The service hosts Firefox itself.
        let _sharing = matches!(engine, "webkit" | "chromium").then(|| {
            let id = self.next_connection.fetch_add(1, Ordering::Relaxed);
            let ended = ws.pairing.tab_share_host(id);
            if !ended.is_empty() {
                // A replacement host ends the old host's shares and marks.
                ws.events.shares_ended(&ws.pairing);
            }
            self.forget_tab_tokens(ended);
            ShareHost {
                service: self,
                pairing: ws.pairing.clone(),
                events: ws.events.clone(),
                id,
            }
        });
        let _lent = ws.lent.then(|| Lent {
            service: self.me.clone(),
            ws: Arc::downgrade(&ws),
        });
        let tabs = ws.tabs.clone();
        let events = ws.events.clone();
        drop(handshake);
        self.settle_copied(&ws);
        let role = Role::Host {
            workspace: ws.id.clone(),
            events: [
                clast_browser_protocol::POPUP_REFUSED,
                clast_browser_protocol::GRANT_ENDED,
            ]
            .map(String::from)
            .into(),
        };
        // The connection must not keep an ended workspace.
        drop(ws);
        send(&mut write, &ServerMessage::Welcome { role }).await?;
        let gone = session.gone();
        let mut calls = session.take_calls();
        // Reading and writing are independent: a big reply from the host and a
        // big call to it cross on the wire, so neither may wait for the other.
        // Whichever ends first ends the connection; a refusal found while
        // reading is sent once the writer is out of the way.
        let refused = tokio::select! {
            refused = async {
                // How much of `ahead` is known to hold no newline: reads are
                // scanned once, however many it takes to make a line.
                let mut scanned = 0;
                loop {
                    while let Some(line) = take_line(&mut ahead, &mut scanned) {
                        // Checked per line, so where reads happened to split
                        // the stream decides nothing.
                        if line.len() as u64 > MAX_HOST_LINE {
                            let e = format!("message longer than {MAX_HOST_LINE} bytes");
                            return Ok(Some((ErrorCode::BadRequest, e)));
                        }
                        match serde_json::from_slice::<ClientMessage>(&line) {
                            Ok(ClientMessage::HostReply {
                                id,
                                revision,
                                refused,
                                outcome,
                            }) => session.answer(id, revision, refused, outcome),
                            Ok(ClientMessage::HostEvent { tab, event }) => {
                                if let clast_browser_protocol::HostEvent::Opened { opener: Some(opener) } = &event {
                                    let _opening = lock(&events.host_opening);
                                    let existed = lock(&tabs).is_open(&tab);
                                    let opener = opener.clone();
                                    session.event(&tab, event);
                                    if !existed {
                                        lock(&tabs).opened_from(&tab, &opener);
                                    }
                                    continue;
                                }
                                session.event(&tab, event);
                            }
                            Ok(_) => {
                                let e = "a host connection takes host replies and events";
                                return Ok(Some((ErrorCode::BadRequest, e.to_owned())));
                            }
                            Err(e) => {
                                let e = format!("malformed message: {e}");
                                return Ok(Some((ErrorCode::BadRequest, e)));
                            }
                        }
                    }
                    if ahead.len() as u64 > MAX_HOST_LINE {
                        let e = format!("message longer than {MAX_HOST_LINE} bytes");
                        return Ok(Some((ErrorCode::BadRequest, e)));
                    }
                    if reader.read_buf(&mut ahead).await? == 0 {
                        return Ok::<_, std::io::Error>(None);
                    }
                }
            } => refused?,
            written = async {
                loop {
                    let call = tokio::select! {
                        () = gone.notified() => return Ok(()),
                        call = calls.next_call() => call,
                    };
                    let Some(call) = call else { return Ok(()) };
                    // Skip calls that expired or were taken back, apart
                    // from overlay cleanup. The deadline goes out as the
                    // moment the service stops waiting, so time the line
                    // spends in a full socket counts against it. Both clocks
                    // are read before the time left, so a pause in between
                    // can only make the sent deadlines early, never late.
                    let now = std::time::SystemTime::now()
                        .duration_since(std::time::UNIX_EPOCH)
                        .map_or(0, |d| d.as_millis() as u64);
                    let mono = monotonic_now_ms();
                    let Some(left) = call.remaining() else {
                        call.skip();
                        continue;
                    };
                    // Held until the line is written (or the write is dropped).
                    let Some(_writing) = call.begin() else {
                        continue;
                    };
                    let left = left.as_millis() as u64;
                    let message = ServerMessage::HostCall {
                        id: call.id,
                        tab: call.tab,
                        revision: call.revision,
                        deadline_unix_ms: now + left,
                        remaining_ms: left,
                        deadline_mono_ms: mono.map(|m| m + left),
                        grant: call.grant,
                        call: call.call,
                    };
                    // A host that stops reading only holds up the calls behind
                    // this one, which expire on their own; one that stops
                    // answering is dropped at the end of its grace.
                    tokio::select! {
                        sent = send(&mut write, &message) => sent?,
                        () = gone.notified() => return Ok(()),
                    }
                }
            } => return written,
            () = flagged(Some(closed)) => None,
        };
        match refused {
            Some((code, message)) => reject(&mut write, code, message).await,
            None => Ok(()),
        }
    }

    /// Answers an authenticated connection's requests until it hangs up.
    async fn requests(
        &self,
        grant: &Grant<Ctx<DynContext>>,
        conn: u64,
        agent: Option<JournalAgent>,
        mut reader: BufReader<ReadHalf>,
        mut ahead: Vec<u8>,
        mut write: WriteHalf,
    ) -> std::io::Result<()> {
        let mut clip_session: Option<ClipSession> = None;
        while let Some(msg) = read_message(&mut reader, &mut ahead, MAX_LINE).await? {
            let (id, mut op, action) = match msg {
                Ok(ClientMessage::Request { id, op, action }) => (id, op, action),
                Ok(
                    ClientMessage::Hello { .. }
                    | ClientMessage::PrivateHello { .. }
                    | ClientMessage::HostHello { .. }
                    | ClientMessage::Pair { .. }
                    | ClientMessage::Status
                    | ClientMessage::Stop { .. },
                ) => {
                    return reject(&mut write, ErrorCode::BadRequest, "already authenticated")
                        .await;
                }
                Ok(ClientMessage::HostReply { .. } | ClientMessage::HostEvent { .. }) => {
                    let e = "host replies and events belong on a host connection";
                    return reject(&mut write, ErrorCode::BadRequest, e).await;
                }
                Err(e) => {
                    if reply_malformed_request(&mut write, e).await? {
                        continue;
                    }
                    return Ok(());
                }
            };
            agent_called(grant);
            // With an action id these fall through to its refusal below.
            if let Op::AttachApp { session } = &op
                && action.is_none()
            {
                let attached = self.attach_app(grant, session.as_deref(), conn).await;
                let result = match &attached {
                    Ok(_) => Outcome::Ok(Reply::Done),
                    Err(e) => Outcome::Err(e.clone()),
                };
                send(
                    &mut write,
                    &ServerMessage::Response {
                        id,
                        result,
                        notice: None,
                        identity: None,
                        close_reason: None,
                    },
                )
                .await?;
                if let Ok(attached) = attached {
                    return app_requests::serve_v3(attached, &mut reader, &mut ahead, &mut write)
                        .await;
                }
                continue;
            }
            if let (Op::Subscribe, Grant::Workspace(w, access)) = (&op, grant)
                && action.is_none()
                && self.caps(w).contains(&Capability::Events)
            {
                // Subscribed before the reply, so no event after it is lost.
                let events = w.events.sender.subscribe();
                let host = *access == Access::Host;
                let announce = |e| w.events.send(e);
                let _listening = host.then(|| w.pairing.host_subscribed(&announce));
                let result = Outcome::Ok(Reply::Done);
                let done = ServerMessage::Response {
                    id,
                    result,
                    notice: None,
                    identity: Some(self.workspace_identity(w)),
                    close_reason: None,
                };
                send(&mut write, &done).await?;
                return Self::stream_events(
                    events,
                    grant.event_view(),
                    &mut reader,
                    &mut ahead,
                    &mut write,
                )
                .await;
            }
            if let (Op::NoteClaims { holder }, Grant::Workspace(w, _)) = (&op, grant)
                && action.is_none()
                && self.caps(w).contains(&Capability::Events)
            {
                let result = validate_holder(holder)
                    .map_or_else(Outcome::Err, |()| Outcome::Ok(Reply::Done));
                let refused = matches!(result, Outcome::Err(_));
                // Subscribed before the reply, so no event after it is lost.
                let events = w.events.sender.subscribe();
                if !refused {
                    w.events.claims.register(conn, holder.clone());
                    if grant.tab_scope().is_none() {
                        w.events.claims.reads_all(conn);
                    }
                }
                let done = ServerMessage::Response {
                    id,
                    result,
                    notice: None,
                    identity: Some(self.workspace_identity(w)),
                    close_reason: None,
                };
                send(&mut write, &done).await?;
                if refused {
                    continue;
                }
                let streams = (events, &mut reader, &mut ahead, &mut write);
                return self.claim_stream(grant, w, conn, streams).await;
            }
            if let (Op::AttachProfile, Grant::Owner) = (&op, grant)
                && action.is_none()
            {
                // Registered first: only the host reads or creates the store's
                // name, so two first attaches never write different names.
                let registered = self.register_profile(conn);
                let result = match &registered {
                    Ok((_, store)) => Outcome::Ok(Reply::Profile {
                        store: store.clone(),
                    }),
                    Err(e) => Outcome::Err(e.clone()),
                };
                let reply = ServerMessage::Response {
                    id,
                    result,
                    notice: None,
                    identity: None,
                    close_reason: None,
                };
                send(&mut write, &reply).await?;
                let Ok(_registered) = registered else {
                    continue;
                };
                // An app runs now: it removes what was deleted without one.
                self.profile_started();
                // Registered until the app hangs up.
                let (to_host, events) = tokio::sync::mpsc::unbounded_channel();
                let _attached = self.signins.attach(to_host);
                return self
                    .profile_stream(events, &mut reader, &mut ahead, &mut write)
                    .await;
            }
            if let Op::WatchClip {
                session,
                tab,
                reference,
            } = &op
                && action.is_none()
                && grant.can_watch(session)
            {
                let result = match self.find_session(session).await {
                    Ok(entry) if entry.hosted.is_none() => {
                        if clip_session
                            .as_ref()
                            .is_none_or(|clip| !Arc::ptr_eq(&clip.events, &entry.events))
                        {
                            clip_session = Some(ClipSession {
                                events: entry.events.clone(),
                                conn,
                            });
                        }
                        // Keep the nested dispatch future off the connection
                        // stack, as for the other watch operations.
                        let capture =
                            Box::pin(self.watch_clip(&entry, conn, tab, reference.as_deref()));
                        let answer =
                            await_clip(reference.is_none(), capture, reader.read_buf(&mut ahead))
                                .await;
                        if reference.is_none() {
                            self.release_pickers(&entry, conn).await;
                        }
                        let Some(answer) = answer else { return Ok(()) };
                        answer
                    }
                    Ok(_) => Err(forbidden("use the local picker for hosted tabs")),
                    Err(error) => Err(error),
                };
                send(
                    &mut write,
                    &ServerMessage::Response {
                        id,
                        result: match result {
                            Ok(reply) => Outcome::Ok(reply),
                            Err(e) => Outcome::Err(e),
                        },
                        notice: None,
                        identity: None,
                        close_reason: None,
                    },
                )
                .await?;
                continue;
            }
            if let Op::Watch { session, tab } = &op
                && action.is_none()
                && grant.can_watch(session)
            {
                // As in the stream, a client that hangs up or sends more ends it.
                let started = tokio::select! {
                    started = self.watch_start(conn, session, tab) => started,
                    read = reader.read_buf(&mut ahead) => return read.map(drop),
                };
                let result = match &started {
                    Ok(_) => Outcome::Ok(Reply::Done),
                    Err(e) => Outcome::Err(e.clone()),
                };
                let reply = ServerMessage::Response {
                    id,
                    result,
                    notice: None,
                    identity: None,
                    close_reason: None,
                };
                send(&mut write, &reply).await?;
                let Ok(watching) = started else { continue };
                return self
                    .watch_stream(conn, watching, &mut reader, &mut ahead, &mut write)
                    .await;
            }
            let io = (&mut reader, &mut ahead, &mut write);
            let arrived = match arrival(grant, conn, &mut op) {
                None => self.replay_arrival(grant, conn, &op).await,
                arrived => arrived,
            };
            let Some((response, unheard)) = self
                .respond(
                    grant,
                    conn,
                    &agent,
                    (id, op, action),
                    (Instant::now(), arrived),
                    Some(io),
                )
                .await?
            else {
                return Ok(());
            };
            if let Some(unheard) = unheard {
                local::write_taken(&mut write, &json_line(&response)?).await?;
                unheard.disarm();
            } else {
                send(&mut write, &response).await?;
            }
        }
        Ok(())
    }

    /// The response, and the guard of a workspace it is the first to name,
    /// to disarm once the response is written.
    async fn respond(
        &self,
        grant: &Grant<Ctx<DynContext>>,
        conn: u64,
        agent: &Option<JournalAgent>,
        (id, mut op, action): (u64, Op, Option<String>),
        (came, arrived): (Instant, Option<lease::Mark>),
        v3_io: Option<(&mut BufReader<ReadHalf>, &mut Vec<u8>, &mut WriteHalf)>,
    ) -> std::io::Result<Option<(ServerMessage, Option<Unstarted>)>> {
        let tab = tab_of(&mut op).map(|t| canonical_tab(t));
        if let Some(scope) = grant.tab_scope()
            && (action.is_some() || !scope.allows(&op, tab.as_deref()))
        {
            let refused = ServerMessage::Response {
                id,
                result: Outcome::Err(forbidden(OUTSIDE_TAB_GRANT)),
                notice: None,
                identity: None,
                close_reason: None,
            };
            return Ok(Some((refused, None)));
        }
        let keyed = matches!(
            &op,
            Op::CreateWorkspace {
                session_key: Some(_),
                ..
            } | Op::CreatePrivateWorkspace {
                session_key: Some(_),
                ..
            }
        );
        let sent_as = action.clone();
        // The receipt starts before the call and, should the client hang
        // up, records it as unknown wherever it stood.
        let receipt = match (action.as_ref(), grant) {
            (None, _) => Ok(None),
            (Some(action), Grant::Workspace(w, _)) => w
                .receipts
                .begin(action.clone(), &op, *lock(&self.receipt_limits))
                .map(Some),
            (Some(_), _) => Err(err(
                ErrorCode::BadRequest,
                "action ids name a workspace's changes",
            )),
        };
        // The workspace an owner's replay runs in, whose journal records it.
        let replay_ws = match (grant, &op) {
            (Grant::Owner, Op::RunSaved { session, .. }) => self.find_session(session).await.ok(),
            _ => None,
        };
        let app_action = matches!(grant, Grant::Workspace(_, Access::App(_)))
            && matches!(
                op,
                Op::Drive { .. }
                    | Op::DriveEnd { .. }
                    | Op::WatchedDialog {
                        answer: Some(_),
                        ..
                    }
            );
        let audit = match grant {
            Grant::Owner if self.journal.recording() && replay_ws.is_some() => {
                let w = replay_ws.as_ref().expect("checked");
                journal::Pending::new(
                    &self.journal,
                    &w.events.journal,
                    &w.id,
                    tab.as_deref(),
                    &op,
                    None,
                    None,
                )
            }
            Grant::Workspace(w, access)
                if *access != Access::Host
                    && self.journal.recording()
                    && receipt.is_ok()
                    && (receipts::takes_action(&op) || app_action) =>
            {
                let retained = tab.as_deref().and_then(|t| w.events.tab_secrets.typed(t));
                journal::Pending::new(
                    &self.journal,
                    &w.events.journal,
                    &w.id,
                    tab.as_deref(),
                    &op,
                    action,
                    retained,
                )
                .map(|pending| pending.by(agent.clone()))
            }
            Grant::Workspace(w, Access::Host) if self.journal.recording() && receipt.is_ok() => {
                if let Some(secrets) = workflow_secrets(&op) {
                    w.events.journal.remember_secrets(secrets.values());
                }
                None
            }
            _ => None,
        };
        // The history counts the commits it causes as its caller's (#97),
        // also an app's drive whose navigation commits after hand-back.
        let running = match (grant, &replay_ws) {
            (Grant::Workspace(w, access), _) if receipts::takes_action(&op) || app_action => {
                let by = match access {
                    Access::Host | Access::Owner => history::By::Person,
                    Access::App(grant) => history::By::App {
                        workspace: w.id.clone(),
                        grant: grant.clone(),
                    },
                    _ => history::By::Agent(w.id.clone()),
                };
                Some(w.events.history.call(tab.as_deref(), by))
            }
            (Grant::Owner, Some(w)) => {
                Some(w.events.history.call(tab.as_deref(), history::By::Person))
            }
            _ => None,
        };
        let dispatched = Dispatch {
            action: receipt.as_ref().ok().and(sent_as),
            describe: audit.is_some(),
            came: Some(came),
            arrived,
            ..Dispatch::default()
        };
        let (mut result, notice, pending) = match receipt {
            Err(refused) => (Err(refused), None, None),
            Ok(pending) => {
                let run = self.run(grant, conn, op, &dispatched);
                tokio::pin!(run);
                let (result, notice) = if let Some((reader, ahead, write)) = v3_io {
                    loop {
                        tokio::select! {
                            done = &mut run => break done,
                            read = reader.read_buf(ahead) => match read {
                                Ok(0) | Err(_) => return Ok(None),
                                Ok(_) if ahead.len() as u64 > MAX_LINE => {
                                    let e = format!("more than {MAX_LINE} bytes sent ahead of a reply");
                                    reject(write, ErrorCode::BadRequest, e).await?;
                                    return Ok(None);
                                }
                                Ok(_) => {}
                            },
                        }
                    }
                } else {
                    run.await
                };
                (result, notice, pending)
            }
        };
        // The tab an open, or a replay with no tab, made is its caller's.
        let made = match &result {
            Ok(Reply::Tab { tab }) => Some(tab),
            Ok(Reply::Workflow(report)) => report.tab.as_ref(),
            _ => None,
        };
        if let (Some(running), Some(tab)) = (&running, made) {
            running.opened(tab);
        }
        // A call refused before it reached the engine caused no commit.
        match running {
            Some(running) if !dispatched.reached.load(Ordering::Relaxed) => running.cancel(),
            running => drop(running),
        }
        let retained = match (grant, &audit, tab.as_deref()) {
            (Grant::Workspace(w, _), Some(_), Some(tab)) => w.events.tab_secrets.typed(tab),
            _ => None,
        };
        // One made for a session key stays: its key resumes it, and may have
        // already.
        let unheard = if keyed { None } else { self.unheard(&result) };
        let (identity, close_reason) = match grant {
            Grant::Workspace(w, _) => {
                let (identity, reason) = self.reply_identity(w, tab, &mut result);
                (Some(identity), reason)
            }
            Grant::Owner => (self.created_identity(&result).await, None),
            Grant::Pairing => (None, None),
        };
        if let Some(pending) = pending {
            pending.finish(&result, dispatched.reached.load(Ordering::Relaxed));
        }
        let audited = match grant {
            Grant::Workspace(w, _) => Some(w),
            _ => replay_ws.as_ref(),
        };
        if let (Some(w), Some(mut audit)) = (audited, audit) {
            if let Some(described) = lock(&dispatched.described).take() {
                audit.describe(described);
            }
            if let Some(origin) = lock(&dispatched.frame).take() {
                audit.in_frame(origin);
            }
            audit.hide(
                std::mem::take(&mut lock(&dispatched.passwords)),
                std::mem::take(&mut lock(&dispatched.reads)),
            );
            audit.hide_checks(&lock(&dispatched.revealed));
            if let Some(event) = audit.finish(&w.events.journal, &result, retained) {
                self.journal.append(event).await;
            }
        }
        let result = match result {
            Ok(reply) => Outcome::Ok(reply),
            Err(body) => Outcome::Err(body),
        };
        if let (Some(notice), Grant::Workspace(w, _)) = (&notice, grant)
            && !matches!(notice, Notice::FileActivity { .. })
        {
            let notice = streamed_notice(notice);
            w.events.send(Event::Notice { notice });
        }
        let response = ServerMessage::Response {
            id,
            result,
            notice,
            identity,
            close_reason,
        };
        Ok(Some((response, unheard)))
    }

    /// The guard of a new workspace until its reply is written. Dropped
    /// before that, the workspace would keep running, and keep its place,
    /// with nobody who knows its tokens.
    fn unheard(&self, result: &Result<Reply, ErrorBody>) -> Option<Unstarted> {
        let Ok(Reply::Workspace {
            token, host_token, ..
        }) = result
        else {
            return None;
        };
        let (service, token) = (self.me.clone(), digest(either(token, host_token)));
        Some(Unstarted(Some(Box::new(move || {
            let Ok(runtime) = tokio::runtime::Handle::try_current() else {
                return;
            };
            runtime.spawn(async move {
                if let Some(service) = service.upgrade()
                    && let Some(Grant::Workspace(w, _)) = service.grants.read().await.get(&token)
                {
                    service.begin_end(w);
                }
            });
        }))))
    }

    async fn created_identity(&self, result: &Result<Reply, ErrorBody>) -> Option<ReplyIdentity> {
        let token = match result {
            Ok(Reply::Workspace {
                token, host_token, ..
            }) => either(token, host_token),
            Ok(Reply::Resumed { token, .. }) => token,
            _ => return None,
        };
        match self.grants.read().await.get(&digest(token)) {
            Some(Grant::Workspace(w, _)) => Some(self.workspace_identity(w)),
            _ => None,
        }
    }

    /// A reply's identity in `w`, for a call on `tab` (or the tab the reply
    /// names). A call on a recently closed tab becomes `tab_closed` with
    /// its reason.
    fn reply_identity(
        &self,
        w: &WorkspaceEntry<Ctx<DynContext>>,
        tab: Option<String>,
        result: &mut Result<Reply, ErrorBody>,
    ) -> (ReplyIdentity, Option<clast_browser_protocol::CloseReason>) {
        let mut identity = self.workspace_identity(w);
        let mut close_reason = None;
        let tabs = lock(&w.tabs);
        let address = match &*result {
            Ok(Reply::Tab { tab }) => Some(tab.clone()),
            Ok(Reply::Note(note)) => Some(note.tab.clone()),
            _ => tab,
        };
        if let Some(tab) = address.as_deref() {
            if tabs.contains(tab) || matches!(result, Ok(Reply::Tab { .. })) {
                identity.incarnation = Some(incarnation(&w.id, tab));
            }
            if let Err(e) = result
                && matches!(e.code, ErrorCode::UnknownTab | ErrorCode::Unsupported)
                && let Some(reason) = tabs.reason(tab)
            {
                close_reason = Some(reason);
                e.code = ErrorCode::TabClosed;
                e.message = format!("tab {tab} is closed");
            }
        }
        (identity, close_reason)
    }

    fn workspace_identity(&self, workspace: &WorkspaceEntry<Ctx<DynContext>>) -> ReplyIdentity {
        let (engine, mode) = match &workspace.hosted {
            // Of the hosts the service starts, only Firefox's has no window:
            // WebKit's is the Mac app.
            Some(hosted) if workspace.service_host && workspace.webkit_store.is_none() => {
                (hosted.engine(), BrowserMode::Headless)
            }
            Some(hosted) => (hosted.engine(), BrowserMode::Visible),
            None => (Some(self.engine_name.to_owned()), BrowserMode::Headless),
        };
        ReplyIdentity {
            engine,
            mode,
            incarnation: None,
        }
    }

    /// [`Service::run_op`], with a workflow's secrets redacted from every
    /// way it can answer, including the refusals before any step runs; and
    /// any call on a tab a secret workflow typed in with those values
    /// redacted from its errors, dialogs and logs.
    async fn run(
        &self,
        grant: &Grant<Ctx<DynContext>>,
        conn: u64,
        mut op: Op,
        dispatched: &Dispatch,
    ) -> (Result<Reply, ErrorBody>, Option<Notice>) {
        let workflow = workflow_secrets(&op).and_then(secrets::Redactor::new);
        let tab = tab_of(&mut op).map(|t| canonical_tab(t));
        // Keep the large operation future out of the connection's async state.
        let (mut result, mut notice) = Box::pin(self.run_op(grant, conn, op, dispatched)).await;
        if notice.is_none()
            && let (
                Grant::Workspace(
                    w,
                    Access::Agent | Access::Resumed | Access::Paired(_) | Access::Tab { .. },
                ),
                Some(tab),
            ) = (grant, &tab)
            && grant.tab_scope().is_none_or(|scope| scope.reaches(tab))
        {
            notice = w.events.apps.notice(tab);
        }
        // The tab's retained values as of the answer, with the workflow's:
        // matched together, so overlapping values leave nothing of either.
        let retained = match (grant, &tab) {
            (Grant::Workspace(entry, _), Some(tab)) => entry.events.tab_secrets.typed(tab),
            _ => None,
        };
        if let Some(r) = secrets::Redactor::combined(workflow.iter().chain(&retained).map(|r| &**r))
        {
            r.answer(&mut result, &mut notice);
        }
        (result, notice)
    }

    async fn run_op(
        &self,
        grant: &Grant<Ctx<DynContext>>,
        conn: u64,
        op: Op,
        dispatched: &Dispatch,
    ) -> (Result<Reply, ErrorBody>, Option<Notice>) {
        if matches!(
            op,
            Op::AttachApp { .. } | Op::AnswerAppRequest { .. } | Op::DetachApp
        ) {
            return (
                Err(forbidden(
                    "an app answer needs a connection registered with attach_app",
                )),
                None,
            );
        }
        if matches!(op, Op::SetOverlay { .. } | Op::ClearOverlay { .. })
            && !matches!(
                grant,
                Grant::Workspace(_, Access::Feature(_) | Access::App(_))
            )
        {
            return (
                Err(forbidden("only feature and app grants can draw overlays")),
                None,
            );
        }
        if let Op::SetOverlay { items, .. } = &op
            && items.len() > clast_browser_protocol::MAX_OVERLAY_ITEMS
        {
            let limit = clast_browser_protocol::MAX_OVERLAY_ITEMS;
            return (
                Err(err(
                    ErrorCode::BadRequest,
                    &format!("an overlay takes at most {limit} items"),
                )),
                None,
            );
        }
        let (ws, access, mut op) = match (grant, op) {
            (Grant::Pairing, op) => return (self.pair(op).await, None),
            // A host learns here whether its answer may name an own space.
            (Grant::Workspace(_, Access::Host), Op::ListJoinable) => {
                return (self.pair(Op::ListJoinable).await, None);
            }
            (
                _,
                Op::ListJoinable | Op::OpenBrowser | Op::RequestJoin { .. } | Op::ClaimTab { .. },
            ) => {
                let denied =
                    forbidden("only a connection that sent pair can use pairing operations");
                return (Err(denied), None);
            }
            (
                Grant::Owner,
                Op::CreateWorkspace {
                    engine,
                    provenance,
                    session_key,
                    wait_ms,
                    show_revealed_passwords,
                },
            ) => {
                let created = self.create_keyed_workspace(
                    engine,
                    provenance,
                    session_key,
                    show_revealed_passwords.unwrap_or_default(),
                    Purpose::Agents,
                    wait_ms,
                );
                return (created.await, None);
            }
            (
                Grant::Owner,
                Op::CreatePrivateWorkspace {
                    engine,
                    session_key,
                    wait_ms,
                },
            ) => {
                let created = self.create_keyed_workspace(
                    engine,
                    Some(Provenance::McpAuto),
                    session_key,
                    false,
                    Purpose::PrivateTest,
                    wait_ms,
                );
                return (created.await, None);
            }
            (Grant::Owner, Op::CreateLentWorkspace {}) => {
                let engine = Some(WorkspaceEngine::Hosted);
                let created =
                    self.create_keyed_workspace(engine, None, None, false, Purpose::Lent, None);
                let created = created.await;
                if let Ok(Reply::Workspace { workspace, .. }) = &created {
                    self.expect_host(workspace.clone());
                }
                return (created, None);
            }
            (Grant::Owner, Op::CreatePersonWorkspace {}) => {
                let _one = self.replacing_person.lock().await;
                if let Err(e) = self.end_last_person_workspace().await {
                    return (Err(e), None);
                }
                let engine = Some(WorkspaceEngine::Chromium);
                let created =
                    self.create_keyed_workspace(engine, None, None, false, Purpose::Person, None);
                return (created.await, None);
            }
            (Grant::Owner, Op::ListWaiting) => return (Ok(self.waiting_sessions()), None),
            (Grant::Owner, Op::ResumeSession { session_key }) => {
                let resumed = resume(
                    &mut *self.grants.write().await,
                    &digest(&session_key),
                    false,
                );
                let unknown = || err(ErrorCode::UnknownSession, "no session has that key");
                let Some((reply, startup)) = resumed else {
                    return (Err(unknown()), None);
                };
                return (started(startup).await.map(|()| reply), None);
            }
            (Grant::Owner, Op::ListSessions) => return (Ok(self.list_sessions().await), None),
            (Grant::Owner, Op::ListSessionTabs { session }) => {
                let reply = match self.find_session(&session).await {
                    Ok(entry) => self.session_tabs(&entry).await,
                    Err(e) => Err(e),
                };
                return (reply, None);
            }
            (
                Grant::Owner,
                Op::WorkspaceCapabilities {
                    session: Some(session),
                },
            ) => {
                let reply = self
                    .find_session(&session)
                    .await
                    .and_then(|entry| self.workspace_capabilities(&entry));
                return (reply, None);
            }
            (
                Grant::Owner,
                Op::IssueGrant {
                    session,
                    name,
                    role,
                },
            ) => {
                return (self.issue_grant(&session, name, role).await, None);
            }
            (
                Grant::Owner,
                Op::ListGrants {
                    session: Some(session),
                },
            ) => {
                let reply = self.find_session(&session).await.map(|ws| Reply::Grants {
                    grants: ws.pairing.grants(),
                });
                return (reply, None);
            }
            (
                Grant::Owner,
                Op::RevokeGrant {
                    grant,
                    session: Some(session),
                },
            ) => {
                let ws = match self.find_session(&session).await {
                    Ok(ws) => ws,
                    Err(e) => return (Err(e), None),
                };
                let ended = match ws.events.revoke(&ws.pairing, &grant) {
                    Ok(ended) => ended,
                    Err(e) => return (Err(e), None),
                };
                self.forget_grants(&ws, &ended).await;
                return (Ok(Reply::Done), None);
            }
            (Grant::Owner, Op::ListGrants { .. } | Op::RevokeGrant { .. }) => {
                let e = "the owner token names the session whose grants it means";
                return (Err(err(ErrorCode::BadRequest, e)), None);
            }
            (Grant::Owner, Op::Stats) => return (Ok(self.stats().await), None),
            (Grant::Owner, op @ (Op::NoteLink { .. } | Op::NoteUnlink { .. })) => {
                let (Op::NoteLink { session, .. } | Op::NoteUnlink { session, .. }) = &op else {
                    unreachable!("matched above")
                };
                let Some(session) = session else {
                    return (
                        Err(err(
                            ErrorCode::BadRequest,
                            "the owner token names the session whose notes it means",
                        )),
                        None,
                    );
                };
                let entry = match self.find_session(session).await {
                    Ok(entry) => entry,
                    Err(e) => return (Err(e), None),
                };
                let grant = Grant::Workspace(entry, Access::Owner);
                return Box::pin(self.run_op(&grant, conn, op, dispatched)).await;
            }
            (Grant::Owner, Op::JournalList) => {
                return (self.journal.read(journal::Query::List).await, None);
            }
            (Grant::Owner, Op::HistoryList { text, limit }) => {
                let entries = self.history.list(text.as_deref(), limit);
                return (Ok(Reply::History { entries }), None);
            }
            (Grant::Owner, Op::HistoryDelete { ids }) => {
                let deleted = self.history.delete(&ids);
                return (history_written(deleted), None);
            }
            (Grant::Owner, Op::HistoryClear { since }) => {
                let cleared = self.history.clear(since);
                return (history_written(cleared), None);
            }
            (Grant::Owner, Op::JournalShow { session, cursor }) => {
                return (
                    self.journal
                        .read(journal::Query::Show(session, cursor))
                        .await,
                    None,
                );
            }
            (
                Grant::Owner,
                Op::RunSaved {
                    session,
                    tab,
                    name,
                    vars,
                    secrets,
                },
            ) => {
                let entry = match self.find_session(&session).await {
                    Ok(entry) => entry,
                    Err(e) => return (Err(e), None),
                };
                let grant = Grant::Workspace(entry, Access::Owner);
                let op = Op::RunSaved {
                    session,
                    tab,
                    name,
                    vars,
                    secrets,
                };
                return Box::pin(self.run_op(&grant, conn, op, dispatched)).await;
            }
            (
                Grant::Owner,
                Op::Evidence {
                    handle,
                    session: Some(session),
                },
            ) => {
                let entry = match self.find_session(&session).await {
                    Ok(entry) => entry,
                    Err(e) => return (Err(e), None),
                };
                let grant = Grant::Workspace(entry, Access::Owner);
                let op = Op::Evidence {
                    handle,
                    session: Some(session),
                };
                return Box::pin(self.run_op(&grant, conn, op, dispatched)).await;
            }
            (
                Grant::Owner,
                op @ (Op::Drive { .. } | Op::DriveEnd { .. } | Op::WatchedDialog { .. }),
            ) => {
                let (Op::Drive { session, .. }
                | Op::DriveEnd { session, .. }
                | Op::WatchedDialog { session, .. }) = &op
                else {
                    unreachable!("matched above")
                };
                let entry = match self.find_session(session).await {
                    Ok(entry) => entry,
                    Err(e) => return (Err(e), None),
                };
                let grant = Grant::Workspace(entry, Access::Owner);
                return Box::pin(self.run(&grant, conn, op, dispatched)).await;
            }
            (
                Grant::Owner,
                Op::JournalSave {
                    session,
                    from,
                    to,
                    name,
                    force,
                },
            ) => {
                let saved = self.journal_save(&session, &from, &to, &name, force);
                return (saved.await, None);
            }
            (Grant::Owner, Op::EndSession { id, delete_space }) => {
                let ended = self.end_session(&id, delete_space).await;
                return (ended.map(|()| Reply::Done), None);
            }
            (Grant::Owner, Op::CancelEnd { id }) => {
                return (self.cancel_end(&id).await.map(|()| Reply::Done), None);
            }
            (Grant::Owner, Op::GetBrowserApp) => {
                let app = self.app.get();
                return (Ok(Reply::BrowserApp { app }), None);
            }
            (Grant::Owner, Op::SetBrowserApp { app }) => {
                return (self.set_browser_app(app).map(|()| Reply::Done), None);
            }
            (Grant::Owner, Op::ReviveSession { id }) => {
                return (self.revive_session(&id).await.map(|()| Reply::Done), None);
            }
            (Grant::Owner, Op::Settings) => {
                let mut values = self.settings.clone();
                let read = settings::File::read(&self.files_dir);
                let unreadable = read.is_err();
                let file = read.unwrap_or_default();
                // Keys with no flag or variable, and `auto_allow_join` when
                // neither set it, are read when used, not at start: the file
                // holds the value in effect.
                let joins_by_file = pairing::fixed_auto_allow_join(&self.settings).is_none();
                let live = |key: &Key| {
                    key.env().is_none() || (*key == Key::AutoAllowJoin && joins_by_file)
                };
                for key in Key::ALL.into_iter().filter(live) {
                    values.retain(|setting| setting.key != key.name());
                    if let Ok((mut value, _)) = settings::resolve(key, None, None, &file) {
                        // Joins ask while the file cannot be read.
                        if key == Key::AutoAllowJoin && unreadable {
                            value.value = "off".into();
                            value.source = settings::Source::File;
                        }
                        values.push(value);
                    }
                }
                return (Ok(Reply::Settings { settings: values }), None);
            }
            (Grant::Owner, Op::ListSiteSignins) => {
                let approvals = self.signins.entries();
                return (Ok(Reply::SiteSignins { approvals }), None);
            }
            (Grant::Owner, Op::RevokeSiteSignin { approval }) => {
                if let Err(e) = self.signins.revoke(&approval) {
                    return (Err(e), None);
                }
                // The cleanup outlives this connection should it hang up.
                if let Some(cleaning) = self.clean_signins_later() {
                    let _ = cleaning.await;
                }
                return (Ok(Reply::Done), None);
            }
            (_, Op::AnswerSiteSignin { .. }) => {
                let denied = forbidden("only the profile host's connection answers site sign-ins");
                return (Err(denied), None);
            }
            (_, Op::AnswerLoginFill { .. }) => {
                let denied = forbidden("only the profile host's connection answers login fills");
                return (Err(denied), None);
            }
            (Grant::Owner, _) => return (Err(forbidden("an owner token cannot use pages")), None),
            (Grant::Workspace(..), Op::ListSiteSignins | Op::RevokeSiteSignin { .. }) => {
                let denied = forbidden("only the owner token manages site sign-ins");
                return (Err(denied), None);
            }
            (
                Grant::Workspace(..),
                Op::IssueGrant { .. }
                | Op::ListGrants { session: Some(_) }
                | Op::RevokeGrant {
                    session: Some(_), ..
                },
            ) => {
                let denied = forbidden("only the owner token names a session's grants");
                return (Err(denied), None);
            }
            (
                Grant::Workspace(..),
                Op::CreateWorkspace { .. }
                | Op::CreatePrivateWorkspace { .. }
                | Op::CreateLentWorkspace { .. }
                | Op::CreatePersonWorkspace { .. },
            ) => {
                let denied = forbidden("a workspace token cannot create workspaces");
                return (Err(denied), None);
            }
            (Grant::Workspace(..), Op::Watch { .. } | Op::WatchClip { .. }) => {
                let denied = forbidden("only the owner or the session's app grant watches a tab");
                return (Err(denied), None);
            }
            (Grant::Workspace(..), Op::AttachProfile) => {
                let denied = forbidden("only the owner token attaches the profile host");
                return (Err(denied), None);
            }
            (Grant::Workspace(..), Op::Settings) => {
                let denied = forbidden("only the owner token reads the service's settings");
                return (Err(denied), None);
            }
            (Grant::Workspace(..), Op::Stats) => {
                let denied = forbidden("only the owner token reads the browser's stats");
                return (Err(denied), None);
            }
            (
                Grant::Workspace(..),
                Op::JournalList | Op::JournalShow { .. } | Op::JournalSave { .. },
            ) => {
                return (
                    Err(forbidden("only the owner token reads the journal")),
                    None,
                );
            }
            (
                Grant::Workspace(..),
                Op::HistoryList { .. } | Op::HistoryDelete { .. } | Op::HistoryClear { .. },
            ) => {
                let denied = forbidden("only the owner token reads or clears the history");
                return (Err(denied), None);
            }
            (Grant::Workspace(..), Op::GetBrowserApp | Op::SetBrowserApp { .. }) => {
                let denied = forbidden("only the owner token registers the browser app");
                return (Err(denied), None);
            }
            (
                Grant::Workspace(..),
                Op::ListSessions
                | Op::ListWaiting
                | Op::ListSessionTabs { .. }
                | Op::WorkspaceCapabilities { session: Some(_) }
                | Op::EndSession { .. }
                | Op::CancelEnd { .. }
                | Op::ReviveSession { .. }
                | Op::ResumeSession { .. },
            ) => {
                let denied = forbidden("only the owner token manages sessions");
                return (Err(denied), None);
            }
            (Grant::Workspace(_, access), Op::RunSaved { .. }) if *access != Access::Owner => {
                let denied = forbidden("only the owner token replays saved workflows");
                return (Err(denied), None);
            }
            (
                Grant::Workspace(_, access),
                Op::Drive { session, .. }
                | Op::DriveEnd { session, .. }
                | Op::WatchedDialog { session, .. },
            ) if *access != Access::Owner && !grant.can_watch(&session) => {
                let denied =
                    forbidden("only the owner or the session's app grant drives a watched tab");
                return (Err(denied), None);
            }
            (
                Grant::Workspace(_, access),
                Op::Evidence {
                    session: Some(_), ..
                },
            ) if *access != Access::Owner => {
                let denied = forbidden("only the owner token names a session to read evidence of");
                return (Err(denied), None);
            }
            // A closed session's connections stay up only while its tabs
            // close; they run nothing more.
            (Grant::Workspace(w, _), _) if w.session.is_closed() => {
                return (Err(err(ErrorCode::Unauthorized, "invalid token")), None);
            }
            (Grant::Workspace(w, _), Op::WorkspaceCapabilities { session: None }) => {
                return (self.workspace_capabilities(w), None);
            }
            (Grant::Workspace(_, Access::Host), Op::ListDevServers) => {
                // The service listens only on a Unix socket. Leave out any
                // TCP listeners the current browser engine knows it owns.
                let mut excluded = Vec::new();
                for slot in self.slots() {
                    if let Some(r) = &slot.lock().await.running {
                        excluded.extend_from_slice(r.engine.listening_ports());
                    }
                }
                let projects = self.dev_servers.list(&excluded).await;
                return (Ok(Reply::DevServers { projects }), None);
            }
            (Grant::Workspace(..), Op::ListDevServers) => {
                let denied = forbidden("only the host token lists local dev servers");
                return (Err(denied), None);
            }
            (
                Grant::Workspace(_, Access::Host | Access::Feature(_) | Access::App(_)),
                Op::ReportContext { .. },
            ) => {
                let denied = forbidden("only an agent's connection reports its context");
                return (Err(denied), None);
            }
            (Grant::Workspace(w, _), Op::ReportContext { context }) => {
                self.report_context(w, conn, context).await;
                return (Ok(Reply::Done), None);
            }
            (Grant::Workspace(w, access), op) => (w, access, op),
        };
        if let Op::NoteLink { session, .. } | Op::NoteUnlink { session, .. } = &op
            && *access != Access::Owner
        {
            if !access.writes_for_person() {
                return (
                    Err(forbidden(
                        "only the person changes note groups in this workspace",
                    )),
                    None,
                );
            }
            if session.is_some() {
                return (
                    Err(err(
                        ErrorCode::BadRequest,
                        "only the owner token names the session whose notes it means",
                    )),
                    None,
                );
            }
        }
        // A settling pass that is unloading the tabs finishes first.
        drop(ws.session.settling.lock().await);
        let host_only = matches!(
            op,
            Op::Takeover { .. }
                | Op::StartLoad { .. }
                | Op::SetJoinable { .. }
                | Op::Focused
                | Op::AnswerJoin { .. }
                | Op::ListGrants { .. }
                | Op::RevokeGrant { .. }
                | Op::ShareTab { .. }
                | Op::StopSharing { .. }
        );
        if matches!(
            &op,
            Op::Screenshot {
                area: Area::Recording(_),
                ..
            }
        ) && !matches!(access, Access::Host | Access::Owner)
        {
            return (
                Err(forbidden("only the local browser can record a clip")),
                None,
            );
        }
        if host_only && *access != Access::Host {
            let denied = forbidden("only the workspace's host token may do this");
            return (Err(denied), None);
        }
        if matches!(op, Op::RunPageScript { .. })
            && !(ws.private_test && matches!(access, Access::Agent | Access::Resumed))
        {
            let denied = forbidden(
                "page scripts require the agent of a private test workspace; start one with `clast-browser mcp --unattended` or `clast-browser workspace --unattended`",
            );
            return (Err(denied), None);
        }
        if ws.private_test
            && matches!(
                op,
                Op::RequestSiteSignin { .. } | Op::FillLogin { .. } | Op::RequestHuman { .. }
            )
        {
            let denied = forbidden(
                "a private test workspace never takes the person's sign-in or asks for the person; sign in with a test account in the page",
            );
            return (Err(denied), None);
        }
        if !ws.private_test
            && matches!(
                op,
                Op::AddCertificateHost { .. }
                    | Op::RemoveCertificateHosts { .. }
                    | Op::ListCertificateHosts
            )
        {
            let denied = forbidden(
                "self-signed certificates are accepted only in a private test workspace; start one with `clast-browser mcp --unattended` or `clast-browser workspace --unattended`",
            );
            return (Err(denied), None);
        }
        if !ws.private_test
            && matches!(
                op,
                Op::AddTestSetup { .. } | Op::RemoveTestSetup { .. } | Op::ListTestSetup { .. }
            )
        {
            let denied = forbidden(
                "cookies, storage, scripts and a place are set up only in a private test workspace; start one with `clast-browser mcp --unattended` or `clast-browser workspace --unattended`",
            );
            return (Err(denied), None);
        }
        if !ws.private_test
            && matches!(
                op,
                Op::AddRequestRule { .. }
                    | Op::RemoveRequestRules { .. }
                    | Op::ListRequestRules { .. }
            )
        {
            let denied = forbidden(
                "requests can be changed only in a private test workspace; start one with `clast-browser mcp --unattended` or `clast-browser workspace --unattended`",
            );
            return (Err(denied), None);
        }
        if !ws.private_test && matches!(op, Op::EmulateNetwork { .. }) {
            let denied = forbidden(
                "a tab goes offline or slow only in a private test workspace; start one with `clast-browser mcp --unattended` or `clast-browser workspace --unattended`",
            );
            return (Err(denied), None);
        }
        // Not for a feature or an app either: a saved sign-in outlives their
        // grant.
        if !(ws.private_test && matches!(access, Access::Agent | Access::Resumed))
            && matches!(
                op,
                Op::SaveTestSignIn { .. }
                    | Op::RestoreTestSignIn { .. }
                    | Op::DeleteTestSignIn { .. }
            )
        {
            let denied = forbidden(
                "only the agent of a private test workspace saves and restores a test sign-in; start one with `clast-browser mcp --unattended` or `clast-browser workspace --unattended`",
            );
            return (Err(denied), None);
        }
        // Held until this operation ends, so none of these meets a restore
        // midway. Any other needs a tab, and a restore only runs without one.
        let meets_restore = matches!(
            op,
            Op::OpenTab { .. } | Op::SaveTestSignIn { .. } | Op::RunSaved { tab: None, .. }
        );
        let settled = match meets_restore {
            true => Some(ws.half_restored.read().await),
            false => ws.half_restored.try_read().ok(),
        };
        if settled.as_deref() == Some(&true) {
            return (Err(err(ErrorCode::BadRequest, test_sign_in::HALF)), None);
        }
        let _settled = settled.filter(|_| meets_restore);
        // Before the browser starts, which an open could do meanwhile. Never
        // waits: an open can take long, and everything after would wait too.
        let restoring = match op {
            Op::RestoreTestSignIn { .. } => match ws.half_restored.clone().try_write_owned() {
                Ok(half) => Some(half),
                Err(_) => return (Err(err(ErrorCode::Busy, test_sign_in::BUSY)), None),
            },
            _ => None,
        };
        // Nobody joins them and none of their tabs is shared (#610, #1049).
        if (ws.private_test || ws.person)
            && matches!(
                op,
                Op::SetJoinable { .. } | Op::AnswerJoin { .. } | Op::ShareTab { .. }
            )
        {
            let denied = forbidden(match ws.person {
                true => "the person's own tabs take no joins and are not shared",
                false => "a private test workspace takes no joins and shares no tabs",
            });
            return (Err(denied), None);
        }
        if matches!(op, Op::RequestSiteSignin { .. })
            && matches!(access, Access::Feature(_) | Access::App(_))
        {
            let denied = forbidden("only an agent's connection asks for a site sign-in");
            return (Err(denied), None);
        }
        if matches!(op, Op::FillLogin { .. }) {
            if !matches!(access, Access::Paired(_)) {
                let denied =
                    forbidden("only an agent joined by the person's approval fills logins");
                return (Err(denied), None);
            }
            if !ws.pairing.is_profile() {
                let denied = forbidden("only a window on the person's profile fills saved logins");
                return (Err(denied), None);
            }
        }
        if let Some(admitted) = self.admit(ws, conn, &op).await {
            return (admitted, None);
        }
        let caps = self.caps(ws);
        if let Some(needed) = capability(&op)
            && !caps.contains(&needed)
        {
            return (Err(error(EngineError::Unsupported(needed))), None);
        }
        if let Op::SetViewport {
            viewport: Some(viewport),
            ..
        } = &op
            && !viewport.is_valid()
        {
            return (
                Err(err(
                    ErrorCode::BadRequest,
                    "viewport sides must be 1 to 8192 CSS pixels, with scale above 0 and at most 4 and 1 to 8192 device pixels per side",
                )),
                None,
            );
        }
        if matches!(&op, Op::EmulateMedia { features, .. } if features.is_empty()) {
            return (
                Err(err(
                    ErrorCode::BadRequest,
                    "give color_scheme or reduced_motion",
                )),
                None,
            );
        }
        if let Op::EmulateDevice { preset, device, .. } = &op
            && let Err(why) = device.with_preset(preset.as_deref())
        {
            return (Err(err(ErrorCode::BadRequest, &why)), None);
        }
        if let Op::EmulateNetwork { network, .. } = &op
            && let Err(why) = network.checked()
        {
            return (Err(err(ErrorCode::BadRequest, &why)), None);
        }
        if let Op::AddTestSetup { item, .. } = &mut op {
            match item.clone().checked() {
                Ok(checked) => *item = checked,
                Err(why) => return (Err(err(ErrorCode::BadRequest, &why)), None),
            }
        }
        if let Op::AddRequestRule { rule, .. } = &mut op {
            match traffic::sent_form(rule.clone()) {
                Ok(checked) => *rule = checked,
                Err(why) => return (Err(err(ErrorCode::BadRequest, &why)), None),
            }
        }
        if let Op::SiteBrief { tab } = &op {
            return (self.site_brief(ws, access, tab, &caps).await, None);
        }
        if let Op::RunPageScript {
            source, timeout_ms, ..
        } = &op
        {
            if source.0.trim().is_empty() || source.0.len() > 32 << 10 {
                return (
                    Err(err(
                        ErrorCode::BadRequest,
                        "page script source must be nonempty and at most 32 KiB",
                    )),
                    None,
                );
            }
            if timeout_ms.is_some_and(|ms| {
                !(PAGE_SCRIPT_MIN_TIMEOUT_MS..=PAGE_SCRIPT_MAX_TIMEOUT_MS).contains(&ms)
            }) {
                return (
                    Err(err(
                        ErrorCode::BadRequest,
                        &format!(
                            "page script timeout_ms must be {PAGE_SCRIPT_MIN_TIMEOUT_MS} to {PAGE_SCRIPT_MAX_TIMEOUT_MS}"
                        ),
                    )),
                    None,
                );
            }
        }
        // Staging needs no browser and no tab.
        match op {
            Op::UploadStart { name, mime, size } => {
                let id = random_hex()[..32].to_owned();
                let started = ws.uploads.start(conn, id, name, mime, size);
                return (started.map(|upload| Reply::UploadStarted { upload }), None);
            }
            Op::UploadChunk {
                upload,
                offset,
                data,
            } => {
                let received = base64::engine::general_purpose::STANDARD
                    .decode(data)
                    .map_err(|e| ErrorBody {
                        code: ErrorCode::BadRequest,
                        message: format!("chunk data is not base64: {e}"),
                    })
                    .and_then(|bytes| ws.uploads.chunk(conn, &upload, offset, &bytes));
                return (
                    received.map(|received| Reply::UploadReceived { received }),
                    None,
                );
            }
            Op::UploadDiscard { uploads } => {
                ws.uploads.discard(conn, &uploads);
                return (Ok(Reply::Done), None);
            }
            Op::DeleteTestSignIn { id } => {
                let deleted = test_sign_in::delete(&self.files_dir, &id.0);
                return (deleted.map(|()| Reply::Done), None);
            }
            Op::ListDownloads => {
                let to_agent = !matches!(
                    access,
                    Access::Feature(_) | Access::App(_) | Access::Tab { .. }
                );
                let downloads = ws.events.apps.downloads(to_agent);
                return (Ok(Reply::Downloads { downloads }), None);
            }
            Op::Receipt { action } => {
                let limits = *lock(&self.receipt_limits);
                return (ws.receipts.lookup(&action, limits), None);
            }
            Op::RequestSiteSignin { .. } if *access == Access::Host => {
                let denied = forbidden("only an agent's connection asks for a site sign-in");
                return (Err(denied), None);
            }
            // A window's store is the person's, whatever its host declares:
            // a revoke would delete their own cookies.
            Op::RequestSiteSignin { .. } if ws.hosted.is_some() && ws.webkit_store.is_none() => {
                let e = EngineError::Unsupported(Capability::SiteCookies);
                return (Err(error(e)), None);
            }
            Op::RequestSiteSignin { site, project } => {
                return (self.site_signin(ws, site, project).await, None);
            }
            other => op = other,
        }
        // A workspace that never reached a browser has no tabs, and one
        // whose browser sleeps has its tabs unloaded, so these answer
        // without starting one.
        if ws.hosted.is_none() && matches!(op, Op::ListTabs | Op::Usage) {
            let b = ws.binding.lock().await;
            if b.context.is_none() {
                let mut tabs = b
                    .asleep
                    .as_ref()
                    .map(|c| c.tabs.clone())
                    .unwrap_or_default();
                if matches!(op, Op::ListTabs) && Self::hides_passwords(ws, access) {
                    let held = b.asleep.iter().flat_map(|c| &c.passwords);
                    let held: HashMap<_, _> = held.map(|(tab, held)| (tab, held)).collect();
                    for (tab, info, _) in &mut tabs {
                        if let Some(held) = held.get(tab) {
                            let (url, title) = (&mut info.url, &mut info.title);
                            secrets::hide_page(&held.values(), None, url, title);
                        }
                    }
                }
                let epoch = b.epoch;
                drop(b);
                let reply = match op {
                    Op::ListTabs => {
                        let tabs = tabs
                            .into_iter()
                            .map(|(tab, info, _)| self.tab_entry(ws, epoch, tab, info))
                            .collect();
                        marked(ws, access, client_tabs(Reply::Tabs { tabs }, epoch, &ws.id))
                    }
                    _ => Reply::Usage(Usage {
                        loaded_tabs: 0,
                        unloaded_tabs: tabs.len() as u64,
                        max_loaded_tabs: self.max_loaded_tabs.map(|m| m as u64),
                    }),
                };
                return (Ok(reply), None);
            }
        }
        let _active = Active::enter(&self.activity);
        let _call = Counted::enter(&ws.calls);
        let closed = tab_of(&mut op)
            .map(|tab| canonical_tab(tab))
            .filter(|tab| lock(&ws.tabs).reason(tab).is_some());
        // A hosted workspace lives outside the browser: no browser starts
        // for it, and tab ids never change epoch.
        let (context, epoch, restarted, generation) = if let Some(h) = &ws.hosted {
            if let Err(e) = self.rehost_webkit(ws).await {
                return (Err(e), None);
            }
            (Arc::new(Ctx::Hosted(h.clone())), 0, None, None)
        } else {
            let browser = match self.browser(ws).await {
                Ok(b) => b,
                Err(e) => {
                    let e = closed.map_or(e, |tab| error(EngineError::UnknownTab(tab)));
                    return (Err(e), None);
                }
            };
            match self.context(ws, &browser).await {
                Ok((c, epoch, restarted)) => (c, epoch, restarted, Some(browser.generation)),
                Err(e) => return (Err(e), None),
            }
        };
        if let Some(tab) = closed {
            ws.leases.remove(&tab);
            return (Err(error(EngineError::UnknownTab(tab))), restarted);
        }
        let mutates =
            lease::mutates(&op) || matches!(op, Op::RunPageScript { .. } | Op::StartLoad { .. });
        // A dialog refuses every change but its answer, a tab's close and the
        // end of a pick, whose holder keeps the others from answering.
        // A workflow is refused whole: it would stop at its first step.
        let refused_by_dialog = (mutates
            || matches!(op, Op::Workflow { .. } | Op::RunSaved { .. }))
            && !matches!(
                op,
                Op::AnswerDialog { .. } | Op::CloseTab { .. } | Op::PickCancel { .. }
            )
            && caps.contains(&Capability::Dialogs);
        let closes = matches!(op, Op::CloseTab { .. });
        let mut person_closes = None;
        let mut mark = None;
        let input = holds::is_input(&op);
        let runs_steps = matches!(op, Op::Workflow { .. } | Op::RunSaved { .. });
        let presses = matches!(op, Op::Click { .. } | Op::Pointer { .. });
        let hides = Self::hides_in(ws, access, &op);
        if let Some(tab) = tab_of(&mut op) {
            match engine_tab(tab, epoch) {
                Some(id) => {
                    // Leases are keyed by the canonical id: `t1@0` names
                    // `t1` too.
                    let client = client_tab(id.clone(), epoch);
                    // Chromium can acknowledge a close racing a page's own
                    // close. Once the service evicts its reason, that address
                    // must still answer unknown_tab.
                    let probe = closes && !lock(&ws.tabs).contains(&client);
                    if probe
                        && let Err(EngineError::UnknownTab(_)) =
                            context.tab_info(&TabId(id.clone())).await
                    {
                        return (Err(error(EngineError::UnknownTab(client))), restarted);
                    }
                    if mutates {
                        let now = || ws.leases.arrive(conn, &client);
                        let mut arrived = dispatched.arrived.unwrap_or_else(now);
                        if ws.leases.check_since(conn, &client, arrived).is_err() {
                            // A tab that closed by itself, or while it was
                            // being taken, leaves its lease behind.
                            // `list_tabs` drops targets that are gone, as
                            // `tab_info` does not for a page that closed itself.
                            let open = context.list_tabs().await;
                            let gone = open.is_ok_and(|tabs| tabs.iter().all(|(t, _)| t.0 != id));
                            if !gone {
                                // The hand-back can come during the list, or
                                // a close, which ends the lease's record.
                                let now = ws.leases.check_since(conn, &client, arrived);
                                let closed = || error(EngineError::UnknownTab(client.clone()));
                                return (Err(now.err().unwrap_or_else(closed)), restarted);
                            }
                            ws.leases.remove(&client);
                            arrived = now();
                        }
                        mark = Some(arrived);
                    }
                    if input && let Err(e) = ws.check_input(conn, &client) {
                        return (Err(e), restarted);
                    }
                    if refused_by_dialog
                        && let Some(dialog) = open_dialog(context.as_ref(), &id).await
                    {
                        let shown = Shown::new(ws, &context, epoch, &id, hides);
                        let refused = Failure::Refused(dialog);
                        return (Err(self.failed(Some(&shown), refused).await), restarted);
                    }
                    // What a hand back could not close in this page is
                    // closed before this input reaches it, a workflow's
                    // steps included.
                    if mutates || input || runs_steps {
                        let raw = TabId(id.clone());
                        let drained = self.drain_stranded(&ws.id, &client, &context, &raw).await;
                        if presses && let Err(e) = drained {
                            let shown = Shown::new(ws, &context, epoch, &raw.0, hides);
                            return (Err(self.failed(Some(&shown), fail(e)).await), restarted);
                        }
                    }
                    if closes && *access == Access::Host {
                        person_closes = Some(client);
                    }
                    *tab = id;
                }
                None => {
                    // The tab went with its browser, and its lease too.
                    ws.leases.remove(tab);
                    return (Err(retired_tab(tab)), restarted);
                }
            }
        }
        let page = match &op {
            Op::NoteAnswer { note, .. } | Op::NoteAnswerAt { note, .. } => {
                lock(&ws.notes).client_tab(epoch, note)
            }
            op => needs_page(op).map(|t| client_tab(t.to_owned(), epoch)),
        };
        let steps = receipts::acting_steps(&op);
        // The tab a joined agent's call acts in, and its grant.
        let acts = match access {
            Access::Paired(grant) | Access::Tab { grant, .. } if receipts::takes_action(&op) => {
                tab_of(&mut op).map(|tab| (client_tab(tab.clone(), epoch), grant))
            }
            _ => None,
        };
        // The operation itself reloads an unloaded tab (or the description
        // before it does); tell the client that its page state is gone.
        dispatched.reached.store(true, Ordering::Relaxed);
        if let (Op::RestoreTestSignIn { id }, Some(half)) = (&op, restoring) {
            let restored = self.restore_test_sign_in(ws, &context, half, &id.0).await;
            let restored = match restored {
                Ok(reply) => Ok(reply),
                Err(e) => Err(self.failed(None, e).await),
            };
            return (restored, restarted);
        }
        let grant = access.grant().map(str::to_owned);
        if let Some(grant) = &grant
            && !ws.events.marks.calls(grant, &ws.pairing)
        {
            ws.events.grant_ended(grant.clone());
        }
        let running = clast_browser_engine::reporting_reload(async {
            // Before the change, which can close the tab, and after it, which
            // can be what fills a field.
            let journaled = tab_of(&mut op).map(|tab| TabId(tab.clone()));
            if let Some(tab) = &journaled {
                dispatched.note_passwords(&*context, tab).await;
            }
            if dispatched.describe
                && let Some((tab, target)) = journal::target_ref(&op)
            {
                let tab = TabId(tab.to_owned());
                let read = context.describe(&tab, target);
                if let Ok(Ok(described)) = tokio::time::timeout(DESCRIBE_DEADLINE, read).await {
                    *lock(&dispatched.described) = Some(described);
                }
                // A change that fails to say so does not run either: both
                // need the ref.
                *lock(&dispatched.frame) = context.frame_of(&tab, target).await.ok().flatten();
            }
            let tracks_brief = caps.contains(&Capability::Traffic);
            let action = dispatched.action.as_deref().filter(|_| tracks_brief);
            let kind = tracks_brief.then(|| site_brief::action_kind(&op)).flatten();
            let agent = matches!(access, Access::Agent | Access::Resumed | Access::Paired(_));
            if let Some(kind) = kind
                && let Some(raw) = tab_of(&mut op)
            {
                let tab = client_tab(raw.clone(), epoch);
                let registered = lock(&ws.tabs).is_open(&tab);
                if registered {
                    site_brief::before_action(
                        &*context,
                        &ws.events,
                        access,
                        &tab,
                        &TabId(raw.clone()),
                    )
                    .await;
                }
                if agent || action.is_some() {
                    let raw = TabId(raw.clone());
                    let point = context.traffic_point(&raw);
                    // A tab that is still opening says it only then, and a
                    // close must not wait for that.
                    let point = match kind {
                        "close" => tokio::time::timeout(site_brief::SHORT_READ, point)
                            .await
                            .ok()
                            .and_then(Result::ok),
                        _ => point.await.ok(),
                    };
                    if let (Some(action), Some(point)) = (action, point) {
                        ws.receipts.starts(action, tab.clone(), point);
                    }
                    if agent {
                        lock(&ws.events.brief).action(&tab, kind, action, point);
                    }
                }
            }
            let inspected = matches!(op, Op::Inspect { .. });
            // The person can take the tab after the check above.
            let changes = tab_of(&mut op)
                .filter(|_| mutates)
                .map(|tab| client_tab(tab.clone(), epoch))
                .zip(mark);
            let executing = self.executing(ws, &context, epoch, conn, access, op, dispatched);
            let result = match changes {
                Some((tab, mark)) => {
                    let (entry, refused) = (ws.clone(), Arc::new(AtomicBool::new(false)));
                    let refuses = refused.clone();
                    let check = move || {
                        let checked = entry.leases.check_since(conn, &tab, mark);
                        let checked = checked.map_err(taken);
                        refuses.store(checked.is_err(), Ordering::Relaxed);
                        checked
                    };
                    let result = clast_browser_engine::checking_start(check, executing).await;
                    if refused.load(Ordering::Relaxed) {
                        dispatched.reached.store(false, Ordering::Relaxed);
                    }
                    result
                }
                None => executing.await,
            };
            let result = match (result, &journaled) {
                (Err(e), Some(tab)) => Err(cut_short(&*context, tab, epoch, e).await),
                (result, _) => result,
            };
            if let Some(tab) = &journaled {
                dispatched.note_passwords(&*context, tab).await;
            }
            if inspected && let (Some(tab), Ok(Reply::Inspected(found))) = (&page, &result) {
                lock(&ws.events.brief).inspected(access, tab, found);
            }
            // All the traffic of a tab came after the action that opened it.
            if tracks_brief && let Ok(Reply::Tab { tab }) = &result {
                let tab_id = client_tab(tab.clone(), epoch);
                let tab = TabId(tab.clone());
                let now = if agent || action.is_some() {
                    context.traffic_point(&tab).await.ok()
                } else {
                    None
                };
                let start = now.map(|now| TrafficPoint {
                    requests: 0,
                    messages: 0,
                    ..now
                });
                if let (Some(action), Some(start)) = (action, start) {
                    ws.receipts.starts(action, tab_id.clone(), start);
                }
                if agent {
                    let origin = site_brief::committed_origin(&*context, &tab).await;
                    let mut brief = lock(&ws.events.brief);
                    brief.opened(access, tab_id.clone(), origin);
                    brief.action(&tab_id, "open", action, start);
                } else {
                    lock(&ws.events.brief).opened(access, tab_id, None);
                }
            }
            result
        });
        let (result, mut reload) = clast_browser_engine::acting_for(grant, running).await;
        if let Some((tab, grant)) = acts
            && receipts::acted(&result, steps.as_deref())
        {
            mark_tab(ws, &tab, grant, marks::Use::Acted);
        }
        let crashed = match &result {
            Err(e) => Some(e),
            Ok(Reply::Workflow(report)) => report.failed.as_ref().map(|f| &f.error),
            Ok(_) => None,
        };
        if let Some(generation) = generation
            && crashed.is_some_and(|e| e.code == ErrorCode::BrowserCrashed)
        {
            self.crash_reported(ws, generation).await;
            self.mark_crashed(generation).await;
        }
        if let (Ok(_), Some(tab)) = (&result, person_closes) {
            lock(&ws.tabs).closed_by_person(&tab);
        }
        let result = result.map(|reply| marked(ws, access, client_tabs(reply, epoch, &ws.id)));
        if let (Access::Paired(grant), Ok(Reply::Tab { tab })) = (access, &result)
            && let Some(name) = ws.pairing.name(grant)
        {
            ws.events.send(Event::PairedTabOpened {
                tab: tab.clone(),
                grant: grant.clone(),
                name,
            });
            mark_tab(ws, tab, grant, marks::Use::Opened);
        }
        if let (Some(url), Some(client)) = (&mut reload, &page)
            && Self::hides_passwords(ws, access)
            && let Some(tab) = engine_tab(client, epoch)
        {
            let known = ws.events.tab_secrets.typed(client);
            let tab = TabId(tab);
            let hidden = held::address(&*context, &tab, known.as_deref(), url);
            // Closed since: its address says nothing now.
            if hidden.await.is_err() {
                reload = None;
            }
        }
        let reloaded = page
            .zip(reload)
            .map(|(tab, url)| Notice::Reloaded { tab, url });
        (result, restarted.or(reloaded))
    }

    /// Restores the saved sign-in `id`, whole or not at all. `half` is the
    /// workspace's [`WorkspaceEntry::half_restored`], held until that is so.
    async fn restore_test_sign_in(
        &self,
        entry: &Arc<WorkspaceEntry<Ctx<DynContext>>>,
        ws: &Arc<Ctx<DynContext>>,
        mut half: tokio::sync::OwnedRwLockWriteGuard<bool>,
        id: &str,
    ) -> Result<Reply, Failure> {
        // Another restore can have ended since the check in `run`.
        if *half {
            return Err(err(ErrorCode::BadRequest, test_sign_in::HALF).into());
        }
        let (state, saved) = test_sign_in::load(&self.files_dir, self.engine_name, id)?;
        // Run by the service, not this request: a client that hangs up
        // meanwhile must not leave a part of it, nor let the browser sleep on
        // one.
        let running = (Active::enter(&self.activity), OwnCall::enter(entry));
        let (ws, entry) = (ws.clone(), entry.clone());
        let restored = tokio::spawn(async move {
            let _running = running;
            // Stays so if this panics.
            *half = true;
            let restored = ws.restore_sign_in(&state).await;
            *half = restored.is_err();
            if matches!(restored, Ok(Ok(()))) {
                // Before a page can show them.
                entry.events.journal.remember_sign_in(&state);
            }
            restored
        });
        let restored = restored
            .await
            .unwrap_or_else(|_| Err(EngineError::Engine(test_sign_in::HALF.into())));
        (restored.map_err(fail)?).map_err(|why| {
            let e = format!("nothing was restored: {why}; restore into a new private test workspace before opening a tab");
            err(ErrorCode::BadRequest, &e)
        })?;
        Ok(Reply::TestSignIn(saved))
    }

    /// Changes or lists the tab's request rules. The reply hides what is known
    /// to be secret in the tab, as replies about its traffic do.
    async fn request_rules(
        &self,
        entry: &WorkspaceEntry<Ctx<DynContext>>,
        ws: &Ctx<DynContext>,
        (tab, client): (&TabId, &str),
        change: RuleChange,
    ) -> Result<Reply, Failure> {
        let changed = ws.change_request_rules(tab, change).await.map_err(fail)?;
        let rules = changed.map_err(|why| err(ErrorCode::BadRequest, &why))?;
        let passwords = ws.typed_passwords(tab).await.map_err(fail)?;
        let known = (&entry.events.tab_secrets, client);
        let reply = Reply::RequestRules(rules);
        Ok(traffic::show(
            reply,
            known,
            passwords,
            &traffic::Asked::default(),
        ))
    }

    /// The point a request's `since` names in `tab`: a cursor's, or where an
    /// action started. `None` for all of the tab's traffic. Refuses a point
    /// that is not in the tab's record, which stays the same one for the
    /// rest of the call: it lives as long as `ws`.
    async fn since(
        &self,
        entry: &WorkspaceEntry<Ctx<DynContext>>,
        ws: &Ctx<DynContext>,
        (tab, client): (&TabId, &str),
        since: Option<&str>,
    ) -> Result<Option<TrafficPoint>, Failure> {
        let Some(since) = since else {
            return Ok(None);
        };
        let limits = *lock(&self.receipt_limits);
        let point = match traffic::point(since) {
            Some(point) => point,
            None => entry.receipts.started(since, client, limits)?,
        };
        if ws.traffic_point(tab).await.map_err(fail)?.log != point.log {
            let message = format!(
                "since is not from what tab {client} records now: it is another tab's, or the tab's record started over with its browser; call network without since for a cursor"
            );
            return Err(err(ErrorCode::UnknownCursor, &message).into());
        }
        Ok(Some(point))
    }

    /// [`Service::execute`] with its dialog outcomes made replies: a call
    /// that opened a dialog ran, so it answers [`Reply::DialogOpen`], and a
    /// call a dialog refused answers the error that names it.
    #[allow(clippy::too_many_arguments)]
    async fn executing(
        &self,
        entry: &Arc<WorkspaceEntry<Ctx<DynContext>>>,
        ws: &Arc<Ctx<DynContext>>,
        epoch: u32,
        conn: u64,
        access: &Access,
        mut op: Op,
        dispatched: &Dispatch,
    ) -> Result<Reply, ErrorBody> {
        let hides = Self::hides_in(entry, access, &op);
        let shown = tab_of(&mut op).map(|tab| Shown::new(entry, ws, epoch, tab, hides));
        // Boxed: its future is large, and a workflow nests more under it.
        let mut reply =
            match Box::pin(self.execute(entry, ws, epoch, conn, access, op, dispatched)).await {
                Ok(reply) => reply,
                Err(Failure::Opened(dialog)) => Reply::DialogOpen {
                    dialog: wire_dialog(dialog, &self.nonce),
                },
                Err(failure) => return Err(self.failed(shown.as_ref(), failure).await),
            };
        if hides {
            hide_held(shown.as_ref(), &mut reply).await;
        }
        Ok(reply)
    }

    /// The error a failure in the tab `shown` is, outside the one place a
    /// dialog is a reply.
    async fn failed(&self, shown: Option<&Shown<'_>>, failure: Failure) -> ErrorBody {
        let dialog = match failure {
            Failure::Error(e) | Failure::Moved(e) => {
                return match shown {
                    Some(shown) => shown.error(e).await,
                    None => e,
                };
            }
            // A workflow step that opened one failed there, and says why.
            Failure::Refused(dialog) | Failure::Opened(dialog) => dialog,
        };
        // It names the dialog, its text marked as the page's.
        let kind = dialog.kind.name();
        let mut view = wire_dialog(dialog, &self.nonce);
        if let Some(shown) = shown {
            shown.dialog(&mut view).await;
        }
        let mut message =
            format!("a {kind} dialog is open in this tab; answer it with answer_dialog\n");
        message += &view.message.marked();
        if let Some(prompt) = &view.default_prompt {
            message += &format!("\nits default prompt text:\n{}", prompt.marked());
        }
        err(ErrorCode::DialogOpen, &message)
    }

    /// [`Op::JournalSave`]: the retained events of `session` from `from` to
    /// `to`, written as the saved workflow `name`.
    async fn journal_save(
        &self,
        session: &str,
        from: &str,
        to: &str,
        name: &str,
        force: bool,
    ) -> Result<Reply, ErrorBody> {
        let bad = |message: &str| err(ErrorCode::BadRequest, message);
        if !saved::valid_name(name) {
            return Err(bad(
                "a workflow name is 1 to 64 of a-z, 0-9, _ and -, not starting with _ or -",
            ));
        }
        let events = self.journal.events(session).await?;
        let find = |id: &str| {
            events
                .iter()
                .position(|e| e.id == id)
                .ok_or_else(|| bad(&format!("no retained event {id} in session {session}")))
        };
        let (first, last) = (find(from)?, find(to)?);
        if last < first {
            return Err(bad("the --to event comes before the --from event"));
        }
        let saved = saved::convert(&events[first..=last], &events[last + 1..], name, session)
            .map_err(|why| bad(&why))?;
        let state = self.files_dir.clone();
        let written = tokio::task::spawn_blocking(move || {
            let path = saved::write(&state, &saved, force);
            (path, saved)
        })
        .await
        .map_err(|_| err(ErrorCode::Engine, "the workflow could not be written"))?;
        match written {
            (Ok(path), saved) => Ok(saved::saved_reply(&saved, &path)),
            (Err(e), _) if e.kind() == std::io::ErrorKind::AlreadyExists => Err(bad(&format!(
                "a saved workflow named {name} exists; replace it with force"
            ))),
            (Err(e), _) => Err(err(
                ErrorCode::Engine,
                &format!("the workflow could not be written: {e}"),
            )),
        }
    }

    /// Runs `items` on the tab as one workflow, with its secrets redacted
    /// from everything it answers and emits meanwhile.
    #[allow(clippy::too_many_arguments)]
    async fn run_steps(
        &self,
        entry: &Arc<WorkspaceEntry<Ctx<DynContext>>>,
        ws: &Arc<Ctx<DynContext>>,
        epoch: u32,
        conn: u64,
        access: &Access,
        tab: String,
        items: Vec<saved::Planned>,
        secrets: BTreeMap<String, SecretValue>,
        observe_selectors: bool,
        dispatched: &Dispatch,
    ) -> Result<Reply, Failure> {
        let _counted = Counted::enter(&entry.workflows);
        // A sleep step runs no call, and the page must run meanwhile.
        let _ = ws.wake(&TabId(tab.clone())).await;
        let redactor = secrets::Redactor::new(&secrets);
        // Held until the report is built: events meanwhile, and a
        // moment after, are redacted too.
        let _redacting = redactor.clone().map(|r| entry.events.secrets.hold(r));
        let client = client_tab(tab.clone(), epoch);
        let caps = self.caps(entry);
        // Not while the tab is recorded, nor while a recording starts
        // or stops; and its logs stay redacted.
        let _running = match &redactor {
            None => None,
            Some(r) => {
                let _ordered = entry.events.tab_secrets.recording.lock().await;
                let brief = caps.contains(&Capability::Traffic);
                Some(entry.events.secret_workflow(access, &client, r, brief)?)
            }
        };
        let untaken = {
            let (entry, client) = (entry.clone(), client.clone());
            let now = || entry.leases.arrive(conn, &client);
            let arrived = dispatched.arrived.unwrap_or_else(now);
            move || entry.leases.check_since(conn, &client, arrived)
        };
        // Input steps also wait for a hold or a picker, as direct
        // calls do; reads and navigation do not.
        let held = |input: bool, press: Option<&Chord>| {
            untaken()?;
            if input {
                entry.check_input(conn, &client)?;
            }
            if let Some(chord) = press {
                entry.holds.check_press(conn, &client, chord)?;
            }
            Ok(())
        };
        let tab = TabId(tab);
        let snapshot = |snap: &clast_browser_engine::PageSnapshot, hidden: &[String], found| {
            if self.journal.recording() {
                let session = &entry.events.journal;
                let hidden = session.snapshot(&client, snap, hidden, false);
                let mut reads = lock(&dispatched.reads);
                // More hide the event whole.
                if found && reads.len() <= secrets::MAX_READS {
                    reads.insert(hidden);
                }
            }
        };
        let revealed = |text: &str| lock(&dispatched.revealed).push(text.to_owned());
        let hides = Self::hides_passwords(entry, access);
        let running = Box::pin(workflow::run_planned(
            ws.as_ref(),
            &caps,
            &tab,
            &held,
            &entry.holds,
            &client,
            items,
            &secrets,
            entry.events.tab_secrets.typed(&client),
            hides,
            &snapshot,
            observe_selectors,
            entry.show_revealed_passwords.then_some(&revealed),
        ));
        let check = {
            let untaken = untaken.clone();
            move || untaken().map_err(taken)
        };
        let ran = clast_browser_engine::checking_start(check, running).await;
        if !ran.selectors.is_empty() {
            lock(&entry.events.brief).workflow(&client, ran.selectors);
        }
        let shown = Shown::new(entry, ws, epoch, &tab.0, hides);
        let failed = match ran.failed {
            Some((step, failure)) => {
                let mut error = self.failed(Some(&shown), failure).await;
                if error.code == ErrorCode::UnknownTab
                    && lock(&entry.tabs).reason(&client).is_some()
                {
                    error.message = held::TAB_CLOSED.into();
                }
                Some(FailedStep { step, error })
            }
            None => None,
        };
        let skipped = ran
            .skipped
            .into_iter()
            .map(|(step, error)| FailedStep { step, error })
            .collect();
        let extracted = ran
            .extracted
            .into_iter()
            .map(|read| Extracted {
                step: read.step,
                text: self.untrusted(&read.url, read.text),
                truncated: read.truncated,
            })
            .collect();
        let mut info = ws.tab_info(&tab).await.ok();
        if Self::hides_passwords(entry, access)
            && let Some(i) = &mut info
        {
            let known = entry.events.tab_secrets.typed(&client);
            let hidden = held::page(&**ws, &tab, known.as_deref(), &mut i.url, &mut i.title);
            if hidden.await.is_err() {
                info = None;
            }
        }
        let evidence = self.capture(entry, ws, epoch, &tab, redactor.clone()).await;
        let report = WorkflowReport {
            passed: ran.passed,
            failed,
            skipped,
            not_executed: ran.not_executed,
            extracted,
            title: info
                .as_ref()
                .map(|i| self.untrusted(&i.url, i.title.clone())),
            url: info.map(|i| i.url),
            tab: None,
            evidence,
        };
        // Service::run redacts the report.
        Ok(Reply::Workflow(Box::new(report)))
    }

    #[allow(clippy::too_many_arguments)]
    async fn execute(
        &self,
        entry: &Arc<WorkspaceEntry<Ctx<DynContext>>>,
        ws: &Arc<Ctx<DynContext>>,
        epoch: u32,
        conn: u64,
        access: &Access,
        op: Op,
        dispatched: &Dispatch,
    ) -> Result<Reply, Failure> {
        let workspace = entry.id.as_str();
        let hides = Self::hides_in(entry, access, &op);
        let expected = match &op {
            Op::NoteAckAt {
                request_revision, ..
            }
            | Op::NoteAnswerAt {
                request_revision, ..
            } => Some(*request_revision),
            _ => None,
        };
        let keeps = matches!(&op, Op::NoteAnswerAt { keep: true, .. });
        let resolves = matches!(&op, Op::NoteResolve { .. });
        let scope = match access {
            Access::Tab { share, .. } => Some(TabScope {
                share,
                tabs: &entry.tabs,
                notes: &entry.notes,
            }),
            _ => None,
        };
        let reaches = |tab: &str, sent: notes::Sent| {
            scope
                .as_ref()
                .is_none_or(|scope| sent.reaches(scope.share.notes_after) && scope.reaches(tab))
        };
        let check_reach = |store: &notes::Notes, id: &str| {
            if scope
                .as_ref()
                .is_some_and(|scope| !scope.reaches_note_in(store, id))
            {
                return Err(forbidden(OUTSIDE_TAB_GRANT));
            }
            Ok(())
        };
        let project = |store: &notes::Notes, note: &mut Note| {
            if !access.writes_for_person() {
                store.project_group(note, |n, sent| reaches(&n.tab, sent), false);
            }
        };
        let note_reply = |store: &notes::Notes, mut note: Note| {
            project(store, &mut note);
            store.answer_with(note, hides)
        };
        // To an agent a draft of the person's is like no note at all.
        if !access.writes_for_person()
            && let Some(note) = named_note(&op)
        {
            lock(&entry.notes).check_sent(epoch, note)?;
        }
        match op {
            Op::CreateWorkspace { .. }
            | Op::CreatePrivateWorkspace { .. }
            | Op::CreateLentWorkspace { .. }
            | Op::CreatePersonWorkspace { .. }
            | Op::Settings
            | Op::Stats
            | Op::ListSessions
            | Op::ListWaiting
            | Op::ListSessionTabs { .. }
            | Op::WorkspaceCapabilities { .. }
            | Op::Watch { .. }
            | Op::WatchClip { .. }
            | Op::AttachProfile
            | Op::AttachApp { .. }
            | Op::AnswerAppRequest { .. }
            | Op::ListDownloads
            | Op::DetachApp
            | Op::JournalList
            | Op::JournalShow { .. }
            | Op::JournalSave { .. }
            | Op::HistoryList { .. }
            | Op::HistoryDelete { .. }
            | Op::HistoryClear { .. }
            | Op::ReportContext { .. }
            | Op::EndSession { .. }
            | Op::CancelEnd { .. }
            | Op::ListDevServers
            | Op::GetBrowserApp
            | Op::SetBrowserApp { .. }
            | Op::SiteBrief { .. }
            | Op::ReviveSession { .. }
            | Op::ResumeSession { .. }
            | Op::ListJoinable
            | Op::OpenBrowser
            | Op::RequestJoin { .. }
            | Op::ClaimTab { .. }
            | Op::ShareTab { .. }
            | Op::StopSharing { .. }
            | Op::SetJoinable { .. }
            | Op::Focused
            | Op::AnswerJoin { .. }
            | Op::ListGrants { .. }
            | Op::RevokeGrant { .. }
            | Op::IssueGrant { .. }
            | Op::RequestSiteSignin { .. }
            | Op::AnswerSiteSignin { .. }
            | Op::AnswerLoginFill { .. }
            | Op::ListSiteSignins
            | Op::RevokeSiteSignin { .. }
            | Op::RestoreTestSignIn { .. }
            | Op::DeleteTestSignIn { .. } => unreachable!("handled in run"),
            Op::SaveTestSignIn { origins } => {
                let origins = test_sign_in::origins(&origins)?;
                let state = ws.save_sign_in(&origins).await.map_err(fail)?;
                entry.events.journal.remember_sign_in(&state);
                let saved = test_sign_in::save(&self.files_dir, self.engine_name, state)?;
                Ok(Reply::TestSignIn(saved))
            }
            Op::OpenTab { url } => {
                let tab = ws.open_tab(url.as_deref()).await.map_err(fail)?;
                Ok(Reply::Tab { tab: tab.0 })
            }
            Op::TabInfo { tab } => {
                let tab = TabId(tab);
                let mut info = ws.tab_info(&tab).await.map_err(fail)?;
                if hides {
                    let hidden = held::page(&**ws, &tab, None, &mut info.url, &mut info.title);
                    hidden.await.map_err(fail)?;
                }
                Ok(Reply::TabInfo {
                    title: self.untrusted(&info.url, info.title),
                    url: info.url,
                    revision: info.revision,
                    can_go_back: info.can_go_back,
                    can_go_forward: info.can_go_forward,
                    crashed: ws.crashed(&tab).await.map_err(fail)?,
                })
            }
            Op::ListTabs => {
                let hides = Self::hides_passwords(entry, access);
                let listed = ws.list_tabs().await.map_err(fail)?.into_iter();
                // At once: an app is asked about each.
                let shown = futures_util::future::join_all(listed.map(async |(tab, mut info)| {
                    let (url, title) = (&mut info.url, &mut info.title);
                    if hides && held::page(&**ws, &tab, None, url, title).await.is_err() {
                        // One that closed meanwhile is not listed.
                        return None;
                    }
                    Some((tab, info))
                }));
                let entries = shown.await.into_iter().flatten();
                let mut tabs: Vec<_> = entries
                    .map(|(tab, info)| self.tab_entry(entry, epoch, tab, info))
                    .collect();
                mark_state(&**ws, &mut tabs).await;
                Ok(Reply::Tabs { tabs })
            }
            Op::Usage => {
                let usage = ws.usage().await.map_err(fail)?;
                Ok(Reply::Usage(Usage {
                    loaded_tabs: usage.loaded_tabs as u64,
                    unloaded_tabs: usage.unloaded_tabs as u64,
                    max_loaded_tabs: usage.max_loaded_tabs.map(|m| m as u64),
                }))
            }
            Op::CloseTab { tab } => {
                ws.close_tab(&TabId(tab.clone())).await.map_err(fail)?;
                let client = client_tab(tab, epoch);
                entry.events.release_closed(&client);
                entry.events.journal.close(&client);
                entry.leases.remove(&client);
                entry.holds.remove(&client);
                entry.holds.drop_gate(&client);
                entry.events.pickers.disarm(&client);
                Ok(Reply::Done)
            }
            Op::Navigate { tab, url } => {
                ws.navigate(&TabId(tab), &url).await.map_err(fail)?;
                Ok(Reply::Done)
            }
            Op::StartLoad { tab, url } => {
                let input = drive_input(&DriveInput::Navigate { url })?;
                ws.drive(&TabId(tab), &input).await.map_err(fail)?;
                Ok(Reply::Done)
            }
            Op::SetViewport { tab, viewport } => {
                ws.set_viewport(&TabId(tab), viewport).await.map_err(fail)?;
                Ok(Reply::Done)
            }
            Op::AddCertificateHost { host } => {
                certificate_hosts(&**ws, CertificateHostChange::Add(host)).await
            }
            Op::RemoveCertificateHosts { host } => {
                certificate_hosts(&**ws, CertificateHostChange::Remove(host)).await
            }
            Op::ListCertificateHosts => certificate_hosts(&**ws, CertificateHostChange::List).await,
            Op::EmulateMedia { tab, features } => {
                ws.emulate_media(&TabId(tab), features)
                    .await
                    .map_err(fail)?;
                Ok(Reply::Done)
            }
            Op::RunPageScript {
                tab,
                source,
                timeout_ms,
            } => {
                let client = client_tab(tab.clone(), epoch);
                let tab = TabId(tab);
                let gate = entry.holds.gate(&client);
                let _gate = gate.lock().await;
                entry.check_lease(conn, &client)?;
                let timeout =
                    Duration::from_millis(timeout_ms.unwrap_or(PAGE_SCRIPT_DEFAULT_TIMEOUT_MS));
                let call = ws.run_page_script(&tab, &source.0, timeout);
                let Some(done) = entry.holds.gestures.run(&client, call).await else {
                    // Finish any renderer interruption before the person can drive it.
                    let _ = ws.wait_page_script_idle(&tab).await;
                    return Err(lease::interrupted(&client).into());
                };
                let (url, value) = done.map_err(fail)?;
                let passwords = ws.typed_passwords(&tab).await.map_err(fail)?;
                let mut origin = crate::origin(&url);
                let redactor = entry.events.tab_secrets.known(&client, &passwords);
                if let Some(redactor) = &redactor {
                    redactor.str(&mut origin);
                }
                redact::text(&mut origin);
                let (outcome, mut text) = match value {
                    PageScriptValue::Returned(mut json) => {
                        if let Some(redactor) = &redactor {
                            redactor.json(&mut json);
                        }
                        (PageScriptOutcome::Returned, json.to_string())
                    }
                    PageScriptValue::Undefined => (PageScriptOutcome::Undefined, String::new()),
                    PageScriptValue::Threw(text) => (PageScriptOutcome::Threw, text),
                    PageScriptValue::Rejected(text) => (PageScriptOutcome::Rejected, text),
                };
                if outcome.is_error()
                    && let Some(redactor) = &redactor
                {
                    redactor.str(&mut text);
                }
                redact::text(&mut text);
                if outcome == PageScriptOutcome::Returned
                    && serde_json::from_str::<serde_json::Value>(&text).is_err()
                {
                    text = serde_json::Value::String(clast_browser_protocol::REDACTED.into())
                        .to_string();
                }
                if text.len() > 64 << 10 {
                    return Err(fail(EngineError::Engine(
                        "page script result is too large".into(),
                    )));
                }
                Ok(Reply::PageScript(PageScriptResult {
                    outcome,
                    content: Untrusted {
                        origin,
                        nonce: self.nonce.clone(),
                        text,
                    },
                }))
            }
            Op::EmulateDevice {
                tab,
                preset,
                device,
            } => {
                let tab = TabId(tab);
                let (size, device) = device
                    .with_preset(preset.as_deref())
                    .map_err(|why| err(ErrorCode::BadRequest, &why))?;
                ws.emulate_device(&tab, size, device).await.map_err(fail)?;
                Ok(Reply::Done)
            }
            Op::EmulateNetwork { tab, network } => {
                let changed = ws.emulate_network(&TabId(tab), network).await;
                changed.map_err(fail)?;
                Ok(Reply::Done)
            }
            Op::AddTestSetup { tab, item } => {
                // Before a page can show it; a refusal leaves no trace.
                let kept = entry.events.journal.remember_setup(&item);
                let added = ws.change_setup(&TabId(tab), SetupChange::Add(item)).await;
                if matches!(added, Ok(Err(_)) | Err(EngineError::UnknownTab(_))) {
                    entry.events.journal.forget_setup(kept);
                }
                Ok(setup_reply(added.map_err(fail)?)?)
            }
            Op::RemoveTestSetup { tab, id } => {
                let removed = ws.change_setup(&TabId(tab), SetupChange::Remove(id)).await;
                Ok(setup_reply(removed.map_err(fail)?)?)
            }
            Op::ListTestSetup { tab } => {
                let listed = ws.change_setup(&TabId(tab), SetupChange::List).await;
                Ok(setup_reply(listed.map_err(fail)?)?)
            }
            Op::AddRequestRule { tab, rule } => {
                let client = client_tab(tab.clone(), epoch);
                let tab = (&TabId(tab), &*client);
                self.request_rules(entry, ws, tab, RuleChange::Add(rule))
                    .await
            }
            Op::RemoveRequestRules { tab, id } => {
                let client = client_tab(tab.clone(), epoch);
                let tab = (&TabId(tab), &*client);
                self.request_rules(entry, ws, tab, RuleChange::Remove(id))
                    .await
            }
            Op::ListRequestRules { tab } => {
                let client = client_tab(tab.clone(), epoch);
                let tab = (&TabId(tab), &*client);
                self.request_rules(entry, ws, tab, RuleChange::List).await
            }
            Op::Back { tab } => {
                ws.back(&TabId(tab)).await.map_err(fail)?;
                Ok(Reply::Done)
            }
            Op::Forward { tab } => {
                ws.forward(&TabId(tab)).await.map_err(fail)?;
                Ok(Reply::Done)
            }
            Op::Reload { tab } => {
                ws.reload(&TabId(tab)).await.map_err(fail)?;
                Ok(Reply::Done)
            }
            Op::Stop { tab } => {
                ws.stop(&TabId(tab)).await.map_err(fail)?;
                Ok(Reply::Done)
            }
            Op::Snapshot { tab, mut scope } => {
                let tab = TabId(tab);
                let root = match &scope.root {
                    None => None,
                    Some(Target::Ref(r)) => Some(r.clone()),
                    Some(Target::Selector(s)) => {
                        if !self.caps(entry).contains(&Capability::Locate) {
                            return Err(error(EngineError::Unsupported(Capability::Locate)).into());
                        }
                        let found = ws.locate(&tab, s).await.map_err(fail)?;
                        Some(found.map(|found| found.r#ref).ok_or_else(|| ErrorBody {
                            code: ErrorCode::NoMatch,
                            message: format!("no element matches the selector {s}"),
                        })?)
                    }
                };
                let before = match scope.since {
                    Some(_) => ws.typed_passwords(&tab).await.map_err(fail)?,
                    None => Vec::new(),
                };
                let root = root.as_deref();
                let (snap, hidden) = if entry.show_revealed_passwords {
                    let shown = ws.snapshot_with_revealed_passwords(&tab, root).await;
                    shown.map(|snap| (snap, Vec::new()))
                } else {
                    ws.snapshot_and_hidden(&tab, root).await
                }
                .map_err(fail)?;
                // Revealed values belong only in the explicit test reply.
                if self.journal.recording() && !entry.show_revealed_passwords {
                    let client = client_tab(tab.0.clone(), epoch);
                    entry
                        .events
                        .journal
                        .snapshot(&client, &snap, &hidden, root.is_some());
                }
                let scoped = scope::apply(&snap.text, &scope);
                let (omitted, engine_cut) = (scoped.omitted, scoped.engine_cut);
                let revision = snap.revision;
                let mut url = snap.shown_url().to_owned();
                let mut passwords = Vec::new();
                if !entry.show_revealed_passwords {
                    passwords = ws.typed_passwords(&tab).await.map_err(fail)?;
                    secrets::hide_address(&passwords, None, &mut url);
                }
                let answer = match scope.since.take() {
                    None => baselines::Answer {
                        text: scoped.text,
                        baseline: None,
                        compared: None,
                    },
                    Some(since) => {
                        let of = baselines::Shown {
                            client: access.client().map(str::to_owned),
                            tab: client_tab(tab.0, epoch),
                            scope,
                            revision,
                        };
                        let events = entry.events.clone();
                        let comparing = tokio::task::spawn_blocking(move || {
                            let hidden = baselines::hidden([&before, &passwords], &snap);
                            events.baselines.answer(&since, of, scoped, hidden)
                        });
                        comparing.await.map_err(|e| {
                            err(ErrorCode::Engine, &format!("comparing snapshots: {e}"))
                        })?
                    }
                };
                Ok(Reply::Snapshot(Snapshot {
                    content: self.untrusted(&url, answer.text),
                    url,
                    revision,
                    omitted,
                    engine_cut,
                    baseline: answer.baseline,
                    compared: answer.compared,
                }))
            }
            Op::Inspect {
                tab,
                target,
                depth,
                max_bytes,
            } => {
                let tab = TabId(tab);
                let depth = depth
                    .unwrap_or(inspect::DEFAULT_DEPTH)
                    .min(inspect::MAX_DEPTH);
                let max = max_bytes
                    .unwrap_or(inspect::DEFAULT_HTML)
                    .min(inspect::MAX_HTML);
                let (wanted, selector) = match target {
                    Target::Ref(r) => (InspectTarget::Ref(r), None),
                    Target::Selector(s) => (InspectTarget::Selector(s.clone()), Some(s)),
                };
                let found = inspect::read(&**ws, &tab, &wanted, depth).await;
                let (found, role) = found.map_err(fail)?.ok_or_else(|| ErrorBody {
                    code: ErrorCode::NoMatch,
                    message: format!(
                        "no element matches the selector {}",
                        selector.as_deref().unwrap_or_default()
                    ),
                })?;
                let passwords = ws.typed_passwords(&tab).await.map_err(fail)?;
                let secrets = &entry.events.tab_secrets;
                let client = client_tab(tab.0.clone(), epoch);
                // Next to what an app hid can be the rest of a workflow's secret.
                let marked = secrets.typed(&client).is_some()
                    && ws.hidden_by_app(&tab, &[]).await.map_err(fail)?.is_some();
                let known = secrets.known(&client, &passwords);
                Ok(Reply::Inspected(Box::new(inspect::reply(
                    found,
                    role,
                    selector,
                    (known.as_deref(), marked),
                    self.nonce.clone(),
                    max as usize,
                ))))
            }
            Op::CheckAccessibility { tab } => {
                let report = ws.check_accessibility(&TabId(tab)).await.map_err(fail)?;
                Ok(Reply::Accessibility(Box::new(report)))
            }
            Op::Click { tab, r#ref } => {
                let client = client_tab(tab.clone(), epoch);
                let _gate = entry.input_gate(conn, &client).await?;
                entry.holds.check_button_up(&client)?;
                ws.click(&TabId(tab), &r#ref).await.map_err(fail)?;
                Ok(Reply::Done)
            }
            Op::Type { tab, r#ref, text } => {
                let _gate = entry
                    .input_gate(conn, &client_tab(tab.clone(), epoch))
                    .await?;
                ws.type_text(&TabId(tab), &r#ref, &text)
                    .await
                    .map_err(fail)?;
                Ok(Reply::Done)
            }
            Op::Press { tab, r#ref, key } => {
                let chord = chord(&key)?;
                let client = client_tab(tab.clone(), epoch);
                let _gate = entry.input_gate(conn, &client).await?;
                entry.holds.check_press(conn, &client, &chord)?;
                ws.press(&TabId(tab), r#ref.as_deref(), &chord)
                    .await
                    .map_err(fail)?;
                Ok(Reply::Done)
            }
            Op::Fill { tab, r#ref, text } => {
                let _gate = entry
                    .input_gate(conn, &client_tab(tab.clone(), epoch))
                    .await?;
                let tab = TabId(tab);
                // Read before the change, so no error follows a fill that
                // ran. A fill that saw its document change fails stale, so
                // this is the readback's origin.
                let mut url = ws.tab_info(&tab).await.map_err(fail)?.url;
                if Self::hides_passwords(entry, access) {
                    let hidden = held::address(&**ws, &tab, None, &mut url);
                    hidden.await.map_err(fail)?;
                }
                let value = ws.fill(&tab, &r#ref, &text).await.map_err(fail)?;
                Ok(Reply::Filled {
                    value: self.untrusted(&url, value),
                })
            }
            Op::FillLogin { tab, r#ref } => {
                let Access::Paired(grant) = access else {
                    return Err(forbidden("only a join grant fills logins").into());
                };
                let client = client_tab(tab.clone(), epoch);
                self.fill_login(entry, ws, conn, grant, (TabId(tab), &client), &r#ref)
                    .await
            }
            Op::SelectOption { tab, r#ref, option } => {
                let _gate = entry
                    .input_gate(conn, &client_tab(tab.clone(), epoch))
                    .await?;
                let tab = TabId(tab);
                // Read before the change, as for a fill.
                let mut url = ws.tab_info(&tab).await.map_err(fail)?.url;
                if Self::hides_passwords(entry, access) {
                    let hidden = held::address(&**ws, &tab, None, &mut url);
                    hidden.await.map_err(fail)?;
                }
                let selected = ws
                    .select_option(&tab, &r#ref, &option)
                    .await
                    .map_err(fail)?;
                Ok(Reply::Selected {
                    value: self.untrusted(&url, selected.value),
                    label: self.untrusted(&url, selected.label),
                })
            }
            Op::Paste { tab, r#ref, text } => {
                let _gate = entry
                    .input_gate(conn, &client_tab(tab.clone(), epoch))
                    .await?;
                ws.paste(&TabId(tab), r#ref.as_deref(), &text)
                    .await
                    .map_err(fail)?;
                Ok(Reply::Done)
            }
            Op::Upload {
                tab,
                r#ref,
                uploads,
            } => {
                let _gate = entry
                    .input_gate(conn, &client_tab(tab.clone(), epoch))
                    .await?;
                let files = entry.uploads.files(conn, &uploads)?;
                let asked = client_tab(tab.clone(), epoch);
                // A failed call leaves them staged, for a retry.
                ws.upload(&TabId(tab), &r#ref, &files).await.map_err(fail)?;
                entry.events.apps.uploaded(&asked);
                // Ours first, so only bytes an engine still holds stay counted.
                drop(files);
                entry.uploads.remove(&uploads);
                Ok(Reply::Done)
            }
            Op::UploadStart { .. }
            | Op::UploadChunk { .. }
            | Op::UploadDiscard { .. }
            | Op::Receipt { .. } => {
                unreachable!("handled in run")
            }
            Op::AnswerDialog { tab, accept, text } => {
                // Input like the rest (lease, hold and picker checks), but
                // the one change a dialog does not refuse.
                let client = client_tab(tab.clone(), epoch);
                let _gate = entry.input_gate(conn, &client).await?;
                let tab = TabId(tab);
                ws.answer_dialog(&tab, accept, text.as_deref())
                    .await
                    .map_err(fail)?;
                // Hand back may have happened while the dialog was blocking
                // a release. The page can take that release now.
                let _ = self.drain_stranded(&entry.id, &client, ws, &tab).await;
                Ok(Reply::Done)
            }
            Op::Pointer {
                tab,
                r#ref,
                gesture,
                origin,
                unit,
                observation,
            } => {
                let pointer = pointer(&gesture)?;
                let observed = observation.as_deref().map(observed).transpose()?;
                let client = client_tab(tab.clone(), epoch);
                let _gate = entry.input_gate(conn, &client).await?;
                entry.holds.check_gesture(conn, &client, &gesture)?;
                let frame = PointFrame {
                    observed,
                    ..point_frame(origin, unit)
                };
                // The button joins the tab's hold before the press, so no
                // other connection's input slips in between.
                if matches!(gesture, Gesture::Down { .. }) {
                    entry.holds.claim_button(conn, &client)?;
                }
                let pointed = point(
                    ws.as_ref(),
                    &entry.holds.gestures,
                    &client,
                    &TabId(tab),
                    &r#ref,
                    &pointer,
                    frame,
                )
                .await;
                match (&gesture, &pointed) {
                    // A refused or failed press left the button up.
                    (Gesture::Down { .. }, Err(_)) => entry.holds.forget_button(&client),
                    // An up that opened a dialog ran: the engine released the
                    // button, or does once the dialog is gone.
                    (Gesture::Up { .. }, Ok(()) | Err(Failure::Opened(_))) => {
                        entry.holds.forget_button(&client)
                    }
                    (
                        Gesture::Move { .. } | Gesture::Up { .. } | Gesture::Wheel { .. },
                        Err(Failure::Error(ErrorBody {
                            code: ErrorCode::Interrupted,
                            ..
                        })),
                    ) => entry.holds.forget_button(&client),
                    _ => {}
                }
                pointed?;
                // Pointer input counts as hold input, like a key press.
                self.hold_timer(entry, &client);
                Ok(Reply::Pointed {
                    input: input_path(ws.input_path()),
                })
            }
            Op::KeyDown { tab, key } => {
                let client = client_tab(tab.clone(), epoch);
                let _gate = entry.input_gate(conn, &client).await?;
                let held = entry.holds.claim(conn, &client, &key)?;
                if let Err(e) = ws.key_down(&TabId(tab), &held).await {
                    entry.holds.forget(&client, &held);
                    return Err(fail(e));
                }
                self.hold_timer(entry, &client);
                Ok(Reply::Done)
            }
            Op::KeyUp { tab, key } => {
                let client = client_tab(tab.clone(), epoch);
                let _gate = entry.input_gate(conn, &client).await?;
                let held = entry.holds.find(conn, &client, &key)?;
                ws.key_up(&TabId(tab), &held).await.map_err(fail)?;
                entry.holds.forget(&client, &held);
                self.hold_timer(entry, &client);
                Ok(Reply::Done)
            }
            Op::SelectTab { tab } => {
                // The service does not know which tab the host shows, so a
                // person's lease or picker on any tab keeps the window as
                // the person left it. Held until the host answers.
                let selecting = entry.selecting.clone().lock_owned().await;
                let Ok(taking_over) = entry.taking_over.clone().try_write_owned() else {
                    let taken = "a person is taking a tab of this workspace; try again";
                    return Err(err(ErrorCode::Busy, taken).into());
                };
                let open: HashSet<String> = ws
                    .list_tabs()
                    .await
                    .map_err(fail)?
                    .into_iter()
                    .map(|(t, _)| client_tab(t.0, epoch))
                    .collect();
                entry.leases.check_none_held(conn, |t| open.contains(t))?;
                entry.events.pickers.check_none_armed(conn)?;
                // The host keeps a sent selection even when this caller goes
                // away, so the gate stays held until the host answers.
                let ws = ws.clone();
                let selected = tokio::spawn(clast_browser_engine::reporting_reload(async move {
                    let selected = ws.select_tab(&TabId(tab)).await;
                    drop((selecting, taking_over));
                    selected
                }));
                let (selected, reload) = selected.await.map_err(|e| ErrorBody {
                    code: ErrorCode::Engine,
                    message: format!("select_tab: {e}"),
                })?;
                if let Some(url) = reload {
                    clast_browser_engine::report_reload(url);
                }
                selected.map_err(fail)?;
                Ok(Reply::Done)
            }
            Op::Screenshot { tab, area } => {
                let area = match area {
                    Area::Viewport => clast_browser_engine::Area::Viewport,
                    Area::FullPage => clast_browser_engine::Area::FullPage,
                    Area::Element(r) => clast_browser_engine::Area::Element(r),
                    Area::Recording(r) => clast_browser_engine::Area::Recording(r),
                };
                if matches!(area, clast_browser_engine::Area::Recording(_)) {
                    let _ordered = entry.events.tab_secrets.recording.lock().await;
                    entry
                        .events
                        .tab_secrets
                        .clip(conn, &client_tab(tab.clone(), epoch))?;
                }
                let tab = TabId(tab);
                let shot = match area {
                    clast_browser_engine::Area::Viewport if *access == Access::Owner => {
                        ws.watch_frame(&tab).await
                    }
                    area => ws.screenshot(&tab, &area).await,
                };
                Ok(screenshot_reply(shot.map_err(fail)?))
            }
            Op::Console { tab, min_level } => {
                let client = client_tab(tab.clone(), epoch);
                let tab = TabId(tab);
                let all = ws.console(&tab).await.map_err(fail)?;
                let min = min_level.unwrap_or(Level::Debug);
                let messages = all
                    .entries
                    .into_iter()
                    .map(|m| (level(m.level), m))
                    .filter(|(l, _)| *l >= min)
                    .map(|(level, m)| ConsoleMessage {
                        level,
                        text: self.untrusted(m.url.as_deref().unwrap_or("unknown"), m.text),
                        url: m.url,
                    })
                    .collect();
                let mut reply = Reply::Console(ConsoleLog {
                    messages,
                    missed_events: all.missed_events,
                });
                if Self::hides_passwords(entry, access) {
                    let passwords = ws.typed_passwords(&tab).await.map_err(fail)?;
                    let secrets = &entry.events.tab_secrets;
                    secrets.hide(&client, &passwords, &mut reply);
                }
                Ok(reply)
            }
            Op::Network {
                tab,
                url_contains,
                failed_only,
                since,
            } => {
                let client = client_tab(tab.clone(), epoch);
                let tab = TabId(tab);
                let since = self.since(entry, ws, (&tab, &client), since.as_deref());
                let since = since.await?;
                let traffic = ws.network_since(&tab, since).await.map_err(fail)?;
                let reply = Reply::Network(traffic::list(traffic, failed_only));
                let passwords = ws.typed_passwords(&tab).await.map_err(fail)?;
                let asked = traffic::Asked {
                    url_contains,
                    ..Default::default()
                };
                let known = (&entry.events.tab_secrets, &*client);
                Ok(traffic::show(reply, known, passwords, &asked))
            }
            Op::NetworkMessages {
                tab,
                request,
                since,
                limit,
                max_bytes,
            } => {
                let client = client_tab(tab.clone(), epoch);
                let tab = TabId(tab);
                let since = self.since(entry, ws, (&tab, &client), since.as_deref());
                let since = since.await?;
                let read = ws.network_messages(&tab, &request, since).await;
                let read = read.map_err(fail)?;
                let limit = limit.unwrap_or(DEFAULT_MESSAGES).min(MAX_MESSAGES) as usize;
                let messages = traffic::messages(request, self.nonce.clone(), read, limit);
                let reply = Reply::NetworkMessages(messages);
                let passwords = ws.typed_passwords(&tab).await.map_err(fail)?;
                let asked = traffic::Asked {
                    max_bytes: max_bytes.unwrap_or(DEFAULT_BODY).min(MAX_BODY) as usize,
                    ..Default::default()
                };
                let known = (&entry.events.tab_secrets, &*client);
                Ok(traffic::show(reply, known, passwords, &asked))
            }
            Op::ResponseBody {
                tab,
                request,
                max_bytes,
            } => {
                let tab = TabId(tab);
                let max = max_bytes.unwrap_or(DEFAULT_BODY).min(MAX_BODY) as usize;
                // Text is cut to `max` once its credentials are hidden.
                let body = ws
                    .response_body(&tab, &request, MAX_BODY as usize)
                    .await
                    .map_err(fail)?;
                // Text the server gave a binary type is text, so that its
                // credentials are hidden like any other's.
                let content = match body.content {
                    BodyContent::Text(t) => Ok(t),
                    BodyContent::Binary(b) => traffic::plain_text(b),
                };
                let mut truncated = body.truncated;
                let (text, base64) = match content {
                    Ok(text) => (Some(self.untrusted(&body.url, text)), None),
                    Err(mut bytes) => {
                        truncated |= bytes.len() > max;
                        bytes.truncate(max);
                        let base64 = base64::engine::general_purpose::STANDARD.encode(bytes);
                        (None, Some(base64))
                    }
                };
                let reply = Reply::ResponseBody(ResponseBody {
                    text,
                    base64,
                    truncated,
                });
                let passwords = ws.typed_passwords(&tab).await.map_err(fail)?;
                let known = (&entry.events.tab_secrets, &*client_tab(tab.0, epoch));
                let asked = traffic::Asked {
                    max_bytes: max,
                    ..Default::default()
                };
                Ok(traffic::show(reply, known, passwords, &asked))
            }
            Op::RequestDetails {
                tab,
                request,
                max_bytes,
            } => {
                let tab = TabId(tab);
                let details = ws.request_details(&tab, &request).await.map_err(fail)?;
                let details = traffic::details(request, self.nonce.clone(), details);
                let reply = Reply::RequestDetails(Box::new(details));
                let passwords = ws.typed_passwords(&tab).await.map_err(fail)?;
                let known = (&entry.events.tab_secrets, &*client_tab(tab.0, epoch));
                let asked = traffic::Asked {
                    max_bytes: max_bytes.unwrap_or(DEFAULT_BODY).min(MAX_BODY) as usize,
                    ..Default::default()
                };
                Ok(traffic::show(reply, known, passwords, &asked))
            }
            Op::Scripts { tab, query } => {
                let refuse = |message| {
                    Failure::Error(ErrorBody {
                        code: ErrorCode::BadRequest,
                        message,
                    })
                };
                let wanted = scripts::check(&query).map_err(refuse)?;
                let tab = TabId(tab);
                let until = Instant::now() + scripts::READ_TIME;
                let found = ws.scripts(&tab, &wanted, until).await.map_err(fail)?;
                let passwords = ws.typed_passwords(&tab).await.map_err(fail)?;
                let tab = client_tab(tab.0, epoch);
                let known = entry.events.tab_secrets.known(&tab, &passwords);
                let nonce = self.nonce.clone();
                let reply = tokio::task::spawn_blocking(move || {
                    scripts::reply(&query, found, nonce, known.as_deref())
                });
                let reply = reply
                    .await
                    .map_err(|e| fail(EngineError::Engine(format!("reading the scripts: {e}"))))?;
                Ok(Reply::Scripts(Box::new(reply.map_err(refuse)?)))
            }
            Op::PickStart { tab } => {
                // The pick interrupts agent input like a takeover: the hold
                // ends first, and only then does the picker take events.
                let client = client_tab(tab.clone(), epoch);
                // Release and arm under the tab's gate, so no key press
                // claims between them. A requester that goes away mid-start
                // leaves the tab armed in its name; its disconnect cancels
                // the pick ([`Service::release_pickers`]), whatever the
                // engine's start then did. A selection in flight finishes
                // first; none starts until the picker is armed.
                let _taking_over = entry.taking_over.read().await;
                // A drag stops after its event in flight, unless a start
                // that is refused below would be what stopped it: a second
                // pick, or one a takeover meanwhile refuses.
                let now = || entry.leases.arrive(conn, &client);
                let arrived = dispatched.arrived.unwrap_or_else(now);
                let goes_ahead = entry.check_lease(conn, &client).is_ok()
                    && !entry.events.pickers.is_armed(&client);
                let _stopping = goes_ahead.then(|| entry.holds.gestures.stop(&client));
                let gate = entry.holds.gate(&client);
                let _gate = gate.lock().await;
                // Not `check_lease`: its receipt would say that nothing
                // happened, also when this stopped a drag.
                entry.leases.check_since(conn, &client, arrived)?;
                // A running pick refuses a second start, as the engine
                // would, before anyone's keys are released.
                if entry.events.pickers.is_armed(&client) {
                    return Err(fail(EngineError::Busy(format!(
                        "a pick is already running in tab {client}"
                    ))));
                }
                ws.wait_page_script_idle(&TabId(tab.clone()))
                    .await
                    .map_err(fail)?;
                let live = Some((ws, TabId(tab.clone())));
                release_locked(entry, live, &client, holds::Only::Any).await;
                let armed = entry.events.pickers.arm(conn, &client);
                // Armed before it starts: a pick that ends at once sends
                // its end event, which disarms, before this call returns.
                let tab = TabId(tab);
                let started = match entry.show_revealed_passwords {
                    true => ws.pick_start_with_revealed_passwords(&tab).await,
                    false => ws.pick_start(&tab).await,
                };
                if let Err(e) = started {
                    if let Some(id) = armed {
                        entry.events.pickers.disarm_if(&client, id);
                    }
                    return Err(fail(e));
                }
                if let Some(id) = armed {
                    entry.events.pickers.started(&client, id);
                }
                Ok(Reply::Done)
            }
            Op::PickCancel { tab } => {
                let client = client_tab(tab.clone(), epoch);
                // Under the gate `PickStart` takes, so a pick started while
                // this one ends is not disarmed with it.
                let gate = entry.holds.gate(&client);
                let _gate = gate.lock().await;
                entry.check_lease(conn, &client)?;
                cancel_pick(entry, ws.as_ref(), &TabId(tab), &client)
                    .await
                    .map_err(fail)?;
                Ok(Reply::Done)
            }
            Op::PickedAnchor { tab, r#ref } => {
                let tab = TabId(tab);
                let info = ws.tab_info(&tab).await.map_err(fail)?;
                let dom = ws
                    .picked_anchor(&tab, &r#ref, info.revision)
                    .await
                    .map_err(fail)?
                    .ok_or_else(|| {
                        err(
                            ErrorCode::UnknownRef,
                            "the ref has no picked anchor at this revision",
                        )
                    })?;
                let shown = Shown::new(entry, ws, epoch, &tab.0, hides);
                let (real, url) = shown.address(&info.url).await;
                let hidden = url != real;
                let page = secrets::page_id(&self.page_key, &real);
                let dom = if hides {
                    let mut texts = anchors::texts(&dom);
                    shown.texts(&mut texts).await;
                    entry.anchors.hide(&page, dom, texts)
                } else {
                    dom
                };
                let dom = self.untrusted(&url, dom);
                let mut anchor = ElementAnchor::from_pick(url, dom);
                if hidden {
                    anchor = anchor.on_page(page);
                }
                Ok(Reply::Anchor { anchor })
            }
            Op::LookupAnchor { tab, anchor } => {
                let tab = TabId(tab);
                let before = ws.tab_info(&tab).await.map_err(fail)?;
                let (url, dom) = anchor.parts();
                let there = |now: &str| match anchor.page() {
                    Some(page) => page == secrets::page_id(&self.page_key, now),
                    None => secrets::same_page(url, now),
                };
                if !there(&before.url) {
                    let shown = Shown::new(entry, ws, epoch, &tab.0, hides);
                    let (_, url) = shown.address(&before.url).await;
                    return Ok(Reply::AnchorLookup {
                        outcome: AnchorLookup::OtherPage { url },
                    });
                }
                let page = secrets::page_id(&self.page_key, &before.url);
                let Some(dom) = entry.anchors.whole(&page, dom) else {
                    return Ok(Reply::AnchorLookup {
                        outcome: AnchorLookup::Missing,
                    });
                };
                let matched = ws.lookup_anchor(&tab, &dom).await.map_err(fail)?;
                let after = ws.tab_info(&tab).await.map_err(fail)?;
                if after.revision != before.revision || !there(&after.url) {
                    return Err(fail(EngineError::StaleRevision(
                        "page changed while looking up the anchor; retry".into(),
                    )));
                }
                let outcome = match matched {
                    AnchorMatch::Found { r#ref } => AnchorLookup::Found {
                        r#ref,
                        revision: before.revision,
                    },
                    AnchorMatch::Ambiguous => AnchorLookup::Ambiguous,
                    AnchorMatch::Missing => AnchorLookup::Missing,
                };
                Ok(Reply::AnchorLookup { outcome })
            }
            op @ (Op::SetOverlay { .. } | Op::ClearOverlay { .. }) => {
                let (tab, set) = match op {
                    Op::SetOverlay {
                        tab,
                        revision,
                        items,
                    } => (tab, Some((revision, items))),
                    Op::ClearOverlay { tab } => (tab, None),
                    _ => unreachable!(),
                };
                let grant = access
                    .overlay_grant()
                    .expect("checked overlay access")
                    .to_owned();
                let (entry, ws) = (entry.clone(), ws.clone());
                finish(&self.activity, async move {
                    entry
                        .overlays
                        .apply(&grant, conn, &ws, TabId(tab), set)
                        .await
                })
                .await
                .map_err(Into::into)
            }
            Op::ChromiumTraceStart { tab } => {
                ws.trace_start(&TabId(tab)).await.map_err(fail)?;
                Ok(Reply::Done)
            }
            Op::ChromiumTraceStop { tab } => {
                let client = client_tab(tab.clone(), epoch);
                let dir = self.files_dir.join(Kind::Trace.dir());
                let file = new_file(&dir, Kind::Trace, workspace).map_err(dir_error(&dir))?;
                let (ws, workspace, out) = (ws.clone(), workspace.to_owned(), file.clone());
                let summary = finish(&self.activity, async move {
                    let summary = ws.trace_stop(&TabId(tab), &out).await.map_err(error)?;
                    prune(&dir, Kind::Trace, &workspace).map_err(dir_error(&dir))?;
                    Ok(summary)
                })
                .await?;
                let known = hides.then(|| match &summary.passwords {
                    Some(held) => {
                        let held: Vec<_> = held.iter().map(|p| p.0.clone()).collect();
                        entry.events.tab_secrets.known(&client, &held)
                    }
                    None => Some(secrets::Redactor::everything()),
                });
                let mut trace = self.trace_summary(summary, &file);
                if let Some(known) = known.flatten() {
                    known.trace(&mut trace);
                }
                Ok(Reply::Trace(trace))
            }
            Op::ChromiumRecordStart { tab } => {
                let dir = self.files_dir.join(Kind::Recording.dir());
                let file = new_file(&dir, Kind::Recording, workspace).map_err(dir_error(&dir))?;
                // In order with the tab's other recording steps and secret
                // workflows, and to the end even when the caller leaves: the
                // tab is marked recorded exactly when the engine records it.
                let client = client_tab(tab.clone(), epoch);
                let (ws, events) = (ws.clone(), entry.events.clone());
                finish(&self.activity, async move {
                    let _ordered = events.tab_secrets.recording.lock().await;
                    events.tab_secrets.may_record(&client)?;
                    ws.record_start(&TabId(tab), &file).await.map_err(error)?;
                    events.tab_secrets.started(&client);
                    Ok(())
                })
                .await?;
                Ok(Reply::Done)
            }
            Op::ChromiumRecordStop { tab } => {
                let dir = self.files_dir.join(Kind::Recording.dir());
                let client = client_tab(tab.clone(), epoch);
                let (ws, events) = (ws.clone(), entry.events.clone());
                let workspace = workspace.to_owned();
                let r = finish(&self.activity, async move {
                    let ordered = events.tab_secrets.recording.lock().await;
                    let r = ws.record_stop(&TabId(tab)).await;
                    // The engine ends the recording even when it fails to
                    // save it.
                    events.tab_secrets.stopped(&client);
                    drop(ordered);
                    let r = r.map_err(error)?;
                    prune(&dir, Kind::Recording, &workspace).map_err(dir_error(&dir))?;
                    Ok(r)
                })
                .await?;
                Ok(Reply::Recording(Recording {
                    duration_ms: r.duration_ms,
                    frames: r.frames,
                    truncated: r.truncated,
                    file: r.file.display().to_string(),
                }))
            }
            Op::Workflow {
                tab,
                steps,
                secrets,
            } => {
                workflow::check(&steps, &secrets)?;
                let items = steps.into_iter().map(saved::Planned::from).collect();
                self.run_steps(
                    entry, ws, epoch, conn, access, tab, items, secrets, true, dispatched,
                )
                .await
            }
            Op::RunSaved {
                tab,
                name,
                vars,
                secrets,
                ..
            } => {
                let saved = saved::load(&self.files_dir, &name)?;
                let items = saved::plan(saved, &vars, &secrets)?;
                let tab = match tab {
                    Some(tab) => tab,
                    None => ws.open_tab(None).await.map_err(fail)?.0,
                };
                let shown = client_tab(tab.clone(), epoch);
                let ran = self
                    .run_steps(
                        entry, ws, epoch, conn, access, tab, items, secrets, false, dispatched,
                    )
                    .await?;
                Ok(match ran {
                    Reply::Workflow(mut report) => {
                        report.tab = Some(shown);
                        Reply::Workflow(report)
                    }
                    other => other,
                })
            }
            Op::Evidence { handle, .. } => lock(&entry.evidence)
                .get(epoch, &handle)
                .map_err(Failure::from),
            // The connection serves it before it gets here, when the
            // engine has events at all ([`capability`] refuses it otherwise).
            Op::Subscribe => Err(fail(EngineError::Unsupported(Capability::Events))),
            Op::Takeover { tab } => {
                take_tab(entry, ws, epoch, conn, tab, access).await?;
                Ok(Reply::Done)
            }
            Op::HandBack { tab } | Op::DriveEnd { tab, .. } => {
                let client = client_tab(tab.clone(), epoch);
                // With the tab's drives: another driver's takeover cannot end
                // this one's cleanup, nor this release a newer holder.
                let state = self.driven_tab(entry, &client);
                let _input = state.input.lock().await;
                match entry.leases.holder(&client) {
                    None => return Ok(Reply::Done),
                    Some(holder) if holder != conn => {
                        return Err(lease::under_control(&client).into());
                    }
                    Some(_) => {}
                }
                let held = entry.leases.mark(&client);
                let driven = Driven {
                    session: entry.id.clone(),
                    tab: client.clone(),
                    conn,
                };
                self.settle_driven(&driven, &state, ws, &TabId(tab.clone()))
                    .await;
                let owner = Some((conn, held));
                hand_back(entry, Some((ws, TabId(tab))), client, false, owner).await?;
                self.forget_drive(&driven);
                Ok(Reply::Done)
            }
            Op::Drive {
                tab,
                input,
                popups,
                press,
                ..
            } => {
                let asked = dispatched.came.unwrap_or_else(Instant::now);
                Box::pin(self.drive(
                    entry, ws, epoch, conn, tab, &input, press, popups, access, asked,
                ))
                .await
            }
            Op::WatchedDialog { tab, answer, .. } => {
                let driven = Driven {
                    session: entry.id.clone(),
                    tab: client_tab(tab.clone(), epoch),
                    conn,
                };
                Box::pin(self.watched_dialog(entry, ws, &driven, &TabId(tab), answer)).await
            }
            Op::NoteCreate {
                tab,
                r#ref,
                revision,
                text,
                screenshot,
                group,
            } => {
                // The text is checked first, as `note_create` does.
                check_text(&text)?;
                if screenshot && !self.caps(entry).contains(&Capability::Screenshot) {
                    return Err(fail(EngineError::Unsupported(Capability::Screenshot)));
                }
                let pinned = self
                    .note_pin(ws.as_ref(), &tab, r#ref, revision, screenshot)
                    .await?;
                // Also for a draft of the person's: an agent reads it later.
                let shown = Shown::new(entry, ws, epoch, &tab, !entry.show_revealed_passwords);
                let hidden = pinned_texts(&shown, &pinned).await;
                let note = Note {
                    note: String::new(),
                    history: vec![],
                    round: None,
                    linked_to: None,
                    group,
                    request_revision: None,
                    legacy_locked: false,
                    tab: client_tab(tab.clone(), epoch),
                    element: pinned.label,
                    url: pinned.url,
                    revision,
                    r#ref: pinned.r#ref,
                    text,
                    pick: None,
                    status: NoteStatus::Draft,
                    unreached: false,
                    screenshot,
                    answer: None,
                };
                let mut store = lock(&entry.notes);
                let note = store.create(
                    epoch,
                    note,
                    tab,
                    (pinned.element, pinned.dom),
                    pinned.png.map(Arc::new),
                    access.writes_for_person(),
                )?;
                store.shows(&note.note, hidden);
                Ok(note_reply(&store, note))
            }
            Op::NoteSend { tab } => {
                // Announced under the lock, so events keep the store's order.
                let mut store = lock(&entry.notes);
                let mut notes = store.send(
                    epoch,
                    tab.map(|t| canonical_tab(&t)).as_deref(),
                    access.writes_for_person(),
                );
                for n in &mut notes {
                    entry.events.send(note_changed(n));
                    project(&store, n);
                }
                Ok(store.answer_with_all(notes, hides))
            }
            Op::NoteList { drafts, revisions } => {
                let mut store = lock(&entry.notes);
                if !revisions && *access != Access::Host {
                    for note in store.deliver_legacy(epoch, conn, reaches) {
                        entry.events.send(Event::NoteLocked { note });
                    }
                }
                let mut notes = store.list(epoch, drafts, access.writes_for_person(), reaches);
                if access.writes_for_person() {
                    mark_unreached(entry, &store, &mut notes);
                }
                Ok(store.answer_with_all(notes, hides))
            }
            op @ (Op::NoteLink { .. } | Op::NoteUnlink { .. }) => {
                let mut store = lock(&entry.notes);
                let before = store.group_ids(epoch);
                let (mut members, changed) = match op {
                    Op::NoteLink { notes, .. } => store.link(epoch, &notes)?,
                    Op::NoteUnlink { note, .. } => store.unlink(epoch, &note, true)?,
                    _ => unreachable!("matched above"),
                };
                if changed {
                    let group = Arc::new(store.group_change(before, &members));
                    let _ = entry.events.sender.send(Recorded {
                        event: Event::NoteGroupChanged {
                            tab: group.tab.clone(),
                        },
                        exit: None,
                        group: Some(group),
                    });
                }
                mark_unreached(entry, &store, &mut members);
                Ok(store.answer_with_all(members, hides))
            }
            Op::NoteSendAgain { note } => {
                if !access.writes_for_person() {
                    return Err(forbidden("only the person sends a note again").into());
                }
                let mut store = lock(&entry.notes);
                let note = store.send_again(epoch, &note)?;
                entry.events.send(note_changed(&note));
                Ok(store.answer_with(note, hides))
            }
            Op::NoteEdit {
                note,
                request_revision,
                text,
            } => {
                check_text(&text)?;
                let mut store = lock(&entry.notes);
                let (saved, publish) = store.edit(
                    epoch,
                    &note,
                    request_revision,
                    text,
                    access.writes_for_person(),
                )?;
                if publish {
                    entry.events.send(note_changed(&saved));
                }
                Ok(note_reply(&store, saved))
            }
            Op::NotePick {
                note,
                tab,
                r#ref,
                revision,
            } => {
                let client = client_tab(tab.clone(), epoch);
                if lock(&entry.notes).client_tab(epoch, &note).as_ref() != Some(&client) {
                    return Err(Failure::from(ErrorBody {
                        code: ErrorCode::BadRequest,
                        message: format!("note {note} is not on tab {client}"),
                    }));
                }
                let pinned = self
                    .note_pin(ws.as_ref(), &tab, r#ref, revision, true)
                    .await?;
                let shown = Shown::new(entry, ws, epoch, &tab, !entry.show_revealed_passwords);
                let hidden = pinned_texts(&shown, &pinned).await.to_vec();
                let mut store = lock(&entry.notes);
                let pick = store.pick(epoch, &note, pinned, hidden, conn, hides)?;
                Ok(Reply::NotePick(pick))
            }
            Op::NotePickDiscard { note } => {
                lock(&entry.notes).discard_pick(epoch, &note, conn)?;
                Ok(Reply::Done)
            }
            Op::NotePickImage { note, pick } => {
                let png = lock(&entry.notes).pick_image(epoch, &note, pick, conn)?;
                Ok(note_image_reply(png))
            }
            Op::NoteReply {
                note,
                request_revision,
                text,
                pick,
            } => {
                check_text(&text)?;
                let mut store = lock(&entry.notes);
                let saved = store.reply(epoch, &note, request_revision, text, pick, conn)?;
                entry.events.send(note_changed(&saved));
                Ok(note_reply(&store, saved))
            }
            Op::NoteFollowUp { note, text, pick } => {
                check_text(&text)?;
                let writer = (conn, access.writes_for_person());
                let mut store = lock(&entry.notes);
                let draft = store.follow_up(epoch, &note, text, pick, writer)?;
                Ok(note_reply(&store, draft))
            }
            Op::SetNoteMarkers {
                tab,
                note_ids,
                outline,
            } => set_note_markers(
                ws.as_ref(),
                &entry.notes,
                epoch,
                TabId(tab),
                note_ids,
                outline,
                access.writes_for_person(),
            )
            .await
            .map_err(Failure::from),
            Op::NoteAck { note } | Op::NoteAckAt { note, .. } => {
                let mut store = lock(&entry.notes);
                check_reach(&store, &note)?;
                let revision = expected.or_else(|| store.delivered_revision(epoch, &note, conn));
                let (picked, changed) = store.acknowledge(epoch, &note, revision)?;
                if changed {
                    entry.events.send(note_changed(&picked));
                }
                Ok(note_reply(&store, picked))
            }
            Op::NoteResolve { note } | Op::NoteReopen { note } => {
                let (from, to): (&[_], _) = if resolves {
                    (&[S::Open, S::Acknowledged, S::Answered], S::Resolved)
                } else {
                    (&[S::Answered, S::Resolved], S::Open)
                };
                let mut store = lock(&entry.notes);
                let (note, changed) = store.step(epoch, &note, from, to)?;
                if changed {
                    entry.events.send(note_changed(&note));
                }
                Ok(note_reply(&store, note))
            }
            Op::NoteAnswer { note, text } | Op::NoteAnswerAt { note, text, .. } => {
                check_text(&text)?;
                let target = {
                    let mut store = lock(&entry.notes);
                    check_reach(&store, &note)?;
                    let revision =
                        expected.or_else(|| store.delivered_revision(epoch, &note, conn));
                    if keeps && let Some(kept) = store.answered(epoch, &note, revision, &text) {
                        return Ok(note_reply(&store, kept));
                    }
                    store.target(epoch, &note, revision)?
                };
                let mut shown = Shown::new(entry, ws, epoch, &target.tab, hides);
                let (answer, png) = note_capture(ws.as_ref(), &target, text, &shown).await?;
                // An agent reads the person's answer later.
                shown.hides = !entry.show_revealed_passwords;
                let hidden = shown.address(&answer.url).await;
                let mut store = lock(&entry.notes);
                let note = store.answer(epoch, &note, &target, answer, png)?;
                store.shows(&note.note, [hidden]);
                entry.events.send(note_changed(&note));
                Ok(note_reply(&store, note))
            }
            Op::NoteRoundImage { note, round } => {
                let png = lock(&entry.notes).round_image(epoch, &note, round)?;
                Ok(note_image_reply(png))
            }
            Op::NoteImage { note, image } => {
                let png = lock(&entry.notes).image(epoch, &note, image)?;
                Ok(note_image_reply(png))
            }
            // The connection serves it before it gets here, when the engine
            // has events at all.
            Op::NoteClaims { .. } => Err(fail(EngineError::Unsupported(Capability::Events))),
            // A tab that closes after this check sends `tab_closed` down
            // the claims connection, which ends the claim there.
            Op::NoteClaim { tab } => {
                let id = TabId(tab.clone());
                ws.tab_info(&id).await.map_err(fail)?;
                let client = client_tab(tab, epoch);
                let fresh = entry.events.claims.claim(conn, &client)?;
                // A close or crash recorded between the check and the claim
                // found no claim to end: look again, and undo a new claim, so
                // it fails as if it came after. A claim held before keeps the
                // end its close recorded, which its agent still hears.
                match ws.tab_info(&id).await {
                    Err(e @ (EngineError::UnknownTab(_) | EngineError::Crashed(_))) => {
                        if fresh {
                            entry.events.claims.forget(conn, &client);
                        }
                        Err(fail(e))
                    }
                    _ => {
                        if fresh {
                            let events = &entry.events;
                            events.claims.announce(conn, &client, |e| events.send(e));
                        }
                        Ok(Reply::Done)
                    }
                }
            }
            // Like a note claim, it needs the tab open, not loaded.
            Op::RequestHuman {
                tab,
                reason,
                detail,
                resolved,
            } => {
                let tab_id = tab.clone();
                ws.tab_info(&TabId(tab.clone())).await.map_err(fail)?;
                let client = client_tab(tab, epoch);
                let events = &entry.events;
                if resolved {
                    let end = clast_browser_protocol::HumanRequestEnd::Resolved;
                    events.human.end(&client, end, |e| events.send(e));
                    return Ok(Reply::Done);
                }
                // Under the tab's gate, which a takeover holds until it has
                // ended the tab's request: none starts between the check and
                // the open.
                let gate = entry.holds.gate(&client);
                let _gate = gate.lock().await;
                // The person has the tab already.
                entry.leases.check(conn, &client)?;
                let request = events
                    .human
                    .open(&client, reason, detail, |e| events.send(e))?;
                // A close recorded between the check and the open found no
                // request to end: look again, as a note claim does.
                let raw = TabId(tab_id);
                if let Err(e @ (EngineError::UnknownTab(_) | EngineError::Crashed(_))) =
                    ws.tab_info(&raw).await
                {
                    events.human.close_tab(&client);
                    return Err(fail(e));
                }
                // Held from here on, so no freeze pass freezes it again.
                let _ = ws.wake(&raw).await;
                Ok(Reply::HumanRequest { request })
            }
            Op::NoteRelease { tab } => {
                let events = &entry.events;
                events
                    .claims
                    .release(conn, &client_tab(tab, epoch), |e| events.send(e))?;
                Ok(Reply::Done)
            }
        }
    }

    /// [`Op::Drive`]: takes the tab for `conn` unless it drives it already,
    /// handing the machine's earlier drive back first, then sends `input`
    /// once, after any call running in the tab. With `popups`, the engine
    /// keeps the popups `input` would open closed and answers them. `asked` is
    /// when the input came.
    #[allow(clippy::too_many_arguments)]
    async fn drive(
        &self,
        entry: &Arc<WorkspaceEntry<Ctx<DynContext>>>,
        ws: &Arc<Ctx<DynContext>>,
        epoch: u32,
        conn: u64,
        tab: String,
        input: &DriveInput,
        press: Press,
        popups: bool,
        access: &Access,
        asked: Instant,
    ) -> Result<Reply, Failure> {
        use clast_browser_engine::DriveInput as D;

        let input = drive_input(input)?;
        if press.middle && !matches!(input, D::Click { .. }) {
            return Err(err(
                ErrorCode::BadRequest,
                "only a click takes the middle button",
            )
            .into());
        }
        let one_key = |text: &str| text.parse::<char>().is_ok_and(|c| !c.is_control());
        if press.key && !matches!(&input, D::Text(text) if one_key(text)) {
            return Err(err(
                ErrorCode::BadRequest,
                "a key types only a text of one character",
            )
            .into());
        }
        let client = client_tab(tab.clone(), epoch);
        let driven = Driven {
            session: entry.id.clone(),
            tab: client.clone(),
            conn,
        };
        // Held until the input is in: the tab is not handed back between the
        // check that this connection drives it and the dispatch.
        let state = self.driven_tab(entry, &client);
        let _input = state.input.lock().await;
        self.check_other_driver(conn, access).await?;
        let held = entry.leases.holder(&client) == Some(conn);
        let driving = held && self.drives(&driven);
        if driving && !continues(&input) {
            let mut newest = lock(&self.newest_drive);
            *newest = (*newest).max(Some(asked));
        }
        // The rest of a gesture, a scroll or a density belongs to whoever
        // drives the tab now: a driver that lost it (evicted, handed back)
        // must not take it again with a late move.
        if !driving && continues(&input) {
            entry.leases.check(conn, &client)?;
            return Err(err(
                ErrorCode::BadRequest,
                "this connection does not drive the tab; a press or a key takes it",
            )
            .into());
        }
        // A dialog poll can already have taken over this gesture's cleanup.
        let gesture = matches!(input, D::Up { .. } | D::Move { pressed: true, .. });
        if gesture && lock(&state.open).pressed.is_none() {
            return Ok(Reply::Done);
        }
        let drained = self
            .drain_stranded(&entry.id, &client, ws, &TabId(tab.clone()))
            .await;
        let presses = matches!(
            input,
            D::Down { .. } | D::Click { .. } | D::RightClick { .. }
        );
        if presses {
            drained.map_err(fail)?;
        }
        if !driving {
            // Another connection's hold on this tab refuses the drive before
            // anything is handed back.
            entry.leases.check(conn, &client)?;
            // Nor does a history button with nowhere to go take the tab. A
            // host that drives does not report its history: it is asked, and
            // the tab goes back when there is no entry.
            if matches!(input, D::Back | D::Forward) && entry.hosted.is_none() {
                let info = ws.tab_info(&TabId(tab.clone())).await.map_err(fail)?;
                let leads = match input {
                    D::Back => info.can_go_back,
                    _ => info.can_go_forward,
                };
                if !leads {
                    let none = EngineError::NavigationFailed("no history entry".into());
                    return Err(fail(none));
                }
            }
            let taking = Arc::new(());
            {
                let _replacing = self.replacing.lock().await;
                // Another connection may have taken a tab since.
                self.check_other_driver(conn, access).await?;
                // A tab without a browser takes no other tab from the person,
                // and no input holds it until the browser is back.
                entry.has_browser()?;
                self.declares(entry)?;
                {
                    // A person who went on to another tab while this waited
                    // does not expect this input any more.
                    let mut newest = lock(&self.newest_drive);
                    if *newest > Some(asked) {
                        return Err(replaced().into());
                    }
                    *newest = Some(asked);
                }
                let earlier = self.drive.borrow().clone();
                let elsewhere = |e: &Driven| e.session != driven.session || e.tab != driven.tab;
                if let Some(earlier) = earlier.filter(|d| elsewhere(&d.driven)) {
                    self.end_earlier_drive(earlier).await;
                }
                // A new drive picks from no popup of an earlier one.
                lock(&state.open).popup = None;
                // Before the takeover: should this call be dropped midway, the
                // connection's close still finds the tab to hand back.
                self.drive.send_replace(Some(Arc::new(Drive {
                    driven: driven.clone(),
                    tab: state.clone(),
                    taking: Arc::downgrade(&taking),
                })));
            }
            let mut drives = self.drive.subscribe();
            let gone_on = async {
                let other =
                    |now: &Option<Arc<Drive>>| now.as_ref().is_none_or(|now| now.driven != driven);
                let _ = drives.wait_for(other).await;
            };
            // The take can wait long for an agent's call.
            let taken = tokio::select! {
                biased;
                taken = take_tab(entry, ws, epoch, conn, tab.clone(), access) => taken,
                () = gone_on => Err(replaced().into()),
            };
            // That call can end just as the person goes on. The newer drive then
            // hands this tab back once this input is over.
            let taken = taken.and_then(|()| match self.drives(&driven) {
                true => Ok(()),
                false => Err(replaced().into()),
            });
            if let Err(e) = taken {
                self.forget_drive(&driven);
                return Err(e);
            }
        }
        let gate = entry.input_gate(conn, &client).await?;
        // Text commits a composition. A paste may not (the page can cancel
        // it), so it leaves the mark: a cancel with nothing composed is
        // harmless, an inherited composition is not.
        let composing = match &input {
            D::Compose { text, .. } => Some(!text.is_empty()),
            D::Text(_) => Some(false),
            _ => None,
        };
        let other_button = matches!(input, D::RightClick { .. }) || press.middle;
        if other_button && lock(&state.open).pressed.is_some() {
            return Ok(Reply::Done);
        }
        // A pick reaches only the popup this drive's last press opened: not
        // one an earlier driver left, nor one a newer press replaced.
        if let D::Choose { popup, .. } | D::Color { popup, .. } = &input
            && lock(&state.open).popup != Some(*popup)
        {
            let what = format!("popup {popup}");
            return Err(fail(EngineError::NotInteractable(
                what,
                "it is not open".into(),
            )));
        }
        // Recorded before it is sent: a press, a composition or a density that
        // fails midway may still have landed, and undoing it is harmless.
        // A cancel still owed from an earlier drive is this one's from here on:
        // sent later, it would end what the person composes now.
        if composing.is_some() && self.take_owed_cancel(&entry.id, &client).await {
            lock(&state.open).composing = true;
        }
        let composed = lock(&state.open).composing;
        match &input {
            D::Compose { text, .. } if !text.is_empty() => lock(&state.open).composing = true,
            D::Down { at, .. } | D::Move { at, pressed: true } => {
                lock(&state.open).pressed = Some(*at);
            }
            D::Scale(scale) => lock(&state.open).scaled = *scale != 1.0,
            _ => {}
        }
        // A press closes the popup of the one before.
        if presses {
            lock(&state.open).popup = None;
        }
        let hover = matches!(input, D::Move { pressed: false, .. });
        let press = engine_press(press);
        let reply = ws.drive_press(&TabId(tab), &input, press, popups).await;
        if let Ok(clast_browser_engine::Driven::Popup(popup)) = &reply {
            lock(&state.open).popup = Some(popup.id());
        }
        // Opening a dialog during dispatch still applies the input.
        let applied = matches!(reply, Ok(_) | Err(EngineError::DialogOpened(_)));
        // Nor does a page that crashed hold the button.
        let crashed = matches!(reply, Err(EngineError::PageCrashed));
        if matches!(input, D::Up { .. }) && (applied || crashed) {
            lock(&state.open).pressed = None;
        }
        // Wake a watch waiting on the snapshot timer or a quiet stream.
        // The driver stays the same, only its source of frames changes.
        if entry.hosted.is_some()
            || matches!(input, D::Down { .. } | D::Up { .. })
                && entry.events.tab_secrets.clipping(&client)
        {
            self.drive.send_modify(|_| {});
        }
        // An input whose page opened a dialog was still applied: the
        // composition it showed is the person's to cancel at Hand back.
        match composing {
            Some(composing) if applied => lock(&state.open).composing = composing,
            // One whose answer is late can still show.
            Some(true) if !matches!(reply, Err(EngineError::Timeout(_))) => {
                lock(&state.open).composing = composed;
            }
            _ => {}
        }
        if !driving
            && entry.hosted.is_some()
            && matches!(input, D::Back | D::Forward)
            && matches!(reply, Err(EngineError::NavigationFailed(_)))
        {
            drop(gate);
            self.end_drive(&driven, &state, false).await?;
        }
        let reply = reply.map_err(fail)?;
        use clast_browser_engine::Driven as R;
        Ok(match reply {
            R::Text(cursor) if hover => Reply::Cursor { cursor },
            _ if hover => Reply::Cursor {
                cursor: "default".into(),
            },
            R::Text(text) => Reply::Copied { text },
            R::Popup(popup) => Reply::Popup {
                popup: client_popup(popup),
            },
            R::Done => Reply::Done,
        })
    }

    async fn watched_dialog(
        &self,
        entry: &WorkspaceEntry<Ctx<DynContext>>,
        ws: &Arc<Ctx<DynContext>>,
        driven: &Driven,
        tab: &TabId,
        answer: Option<WatchedDialogAnswer>,
    ) -> Result<Reply, Failure> {
        // What the tab showed last says nothing about it now.
        entry.has_browser()?;
        self.declares(entry)?;
        let current = || async {
            let open = match ws.identified_dialog(tab).await {
                Err(EngineError::Unsupported(Capability::Dialogs)) => None,
                open => open.map_err(fail)?,
            };
            Ok::<_, Failure>(open.map(|(id, dialog)| WatchedDialog {
                id,
                dialog: wire_dialog(dialog, &self.nonce),
            }))
        };
        let ours = || self.drives(driven) && entry.leases.holder(&driven.tab) == Some(driven.conn);
        if answer.is_none() && !ours() {
            return Ok(Reply::WatchedDialog {
                dialog: current().await?,
                driving: false,
                right_click: true,
                middle_click: self.caps(entry).contains(&Capability::DrivePress),
                opening: ws.opening(tab).await.map_err(fail)?,
                loading: ws.loading(tab).await.map_err(fail)?,
            });
        }
        let state = self.driven_tab(entry, &driven.tab);
        let _input = state.input.lock().await;
        let answered = answer.is_some();
        if let Some(answer) = answer {
            let _gate = entry.input_gate(driven.conn, &driven.tab).await?;
            if !ours() {
                return Err(forbidden(
                    "only the tab's active driver may answer its watched dialog",
                )
                .into());
            }
            ws.answer_identified_dialog(tab, answer.id, answer.accept, answer.text.as_deref())
                .await
                .map_err(fail)?;
        }
        let dialog = current().await?;
        let driving = ours();
        if driving {
            if answered || dialog.is_some() {
                // The dialog interrupts the gesture and composition. The
                // display density still belongs to this driver.
                let input = {
                    let mut open = lock(&state.open);
                    open.popup = None;
                    Open {
                        composing: std::mem::take(&mut open.composing),
                        pressed: open.pressed.take(),
                        ..Open::default()
                    }
                };
                self.strand(&driven.session, &driven.tab, input);
            }
            let deadline = tokio::time::Instant::now() + WATCHED_DRAIN_WAIT;
            if dialog.is_none()
                && let Some(drain) =
                    self.start_stranded_drain(&driven.session, &driven.tab, ws, tab, Some(deadline))
                && let Ok(Ok((_, Some(url)))) = tokio::time::timeout_at(deadline, drain).await
            {
                clast_browser_engine::report_reload(url);
            }
        }
        Ok(Reply::WatchedDialog {
            dialog,
            driving,
            right_click: true,
            middle_click: self.caps(entry).contains(&Capability::DrivePress),
            opening: ws.opening(tab).await.map_err(fail)?,
            loading: ws.loading(tab).await.map_err(fail)?,
        })
    }

    fn driven_tab<C>(&self, entry: &WorkspaceEntry<C>, client: &str) -> Arc<DrivenTab> {
        let mut tabs = lock(&self.driven_tabs);
        let key = (entry.id.clone(), client.to_owned());
        if let Some(tab) = tabs.get(&key).and_then(std::sync::Weak::upgrade) {
            return tab;
        }
        tabs.retain(|_, tab| tab.strong_count() > 0);
        let tab = Arc::<DrivenTab>::default();
        tabs.insert(key, Arc::downgrade(&tab));
        tab
    }

    /// Whether `driven` is the drive now.
    fn drives(&self, driven: &Driven) -> bool {
        let drive = self.drive.borrow();
        drive.as_ref().is_some_and(|d| d.driven == *driven)
    }

    /// Refuses an app's drive while another connection drives a tab.
    async fn check_other_driver(&self, conn: u64, access: &Access) -> Result<(), ErrorBody> {
        let other = self.drive.borrow().clone();
        let (Access::App(_), Some(other)) = (access, other) else {
            return Ok(());
        };
        if other.driven.conn != conn && self.is_live(&other).await {
            return Err(err(ErrorCode::Busy, "another connection is driving a tab"));
        }
        Ok(())
    }

    /// Whether the drive still takes or holds its tab: a closed or
    /// handed-back tab leaves its record behind.
    async fn is_live(&self, drive: &Drive) -> bool {
        let driven = &drive.driven;
        let holder = match self.find_session(&driven.session).await {
            Ok(entry) => entry.leases.holder(&driven.tab),
            Err(_) => None,
        };
        drive.taking.strong_count() > 0 || holder == Some(driven.conn)
    }

    /// Hands back the tab of a drive that another replaces, once its input
    /// is over. Waits for that at most [`HAND_BACK_WAIT`].
    async fn end_earlier_drive(&self, earlier: Arc<Drive>) {
        let Some(service) = self.me.upgrade() else {
            return;
        };
        let ending = tokio::spawn(async move {
            let _input = earlier.tab.input.lock().await;
            // Its connection took the tab again meanwhile, in a newer drive.
            let now = service.drive.borrow().clone();
            if now.is_some_and(|d| d.driven == earlier.driven && !Arc::ptr_eq(&d, &earlier)) {
                return;
            }
            let (driven, tab) = (&earlier.driven, &earlier.tab);
            let disconnected = !lock(&service.peers).contains_key(&driven.conn);
            if (service.end_drive(driven, tab, disconnected).await).is_err() {
                // Nobody is left to try again, as after a disconnect.
                let _ = service.end_drive(driven, tab, true).await;
            }
        });
        let _ = tokio::time::timeout(HAND_BACK_WAIT, ending).await;
    }

    /// Hands back the tab `driven` names, when its connection still holds
    /// it, and forgets the drive. The caller holds the tab's input.
    async fn end_drive(
        &self,
        driven: &Driven,
        tab: &DrivenTab,
        disconnected: bool,
    ) -> Result<(), ErrorBody> {
        if let Ok(entry) = self.find_session(&driven.session).await
            && entry.leases.holder(&driven.tab) == Some(driven.conn)
        {
            let held = entry.leases.mark(&driven.tab);
            let live = live_tab(&entry, &driven.tab).await;
            let live = live.as_ref().map(|(ws, id)| (ws, id.clone()));
            if let Some((ws, id)) = &live {
                self.settle_driven(driven, tab, ws, id).await;
            }
            // The cleanup can wait for the page, and the connection close
            // meanwhile.
            let disconnected = disconnected || !lock(&self.peers).contains_key(&driven.conn);
            let owner = Some((driven.conn, held));
            hand_back(&entry, live, driven.tab.clone(), disconnected, owner).await?;
        }
        // Settled above, or gone with its tab or browser. The next drive
        // must not read what is left of the record as its own.
        *lock(&tab.open) = Open::default();
        self.forget_drive(driven);
        Ok(())
    }

    /// Closes what the person left open in the driven tab `id`. What cannot be
    /// closed now (not because the tab is gone) is kept for the tab, and closed
    /// before any other input reaches it.
    async fn settle_driven(
        &self,
        driven: &Driven,
        tab: &DrivenTab,
        ws: &Arc<Ctx<DynContext>>,
        id: &TabId,
    ) {
        let (session, client) = (&driven.session, &driven.tab);
        let mut open = std::mem::take(&mut *lock(&tab.open));
        open.popup = None;
        self.strand(session, client, open);
        let _ = self.drain_stranded(session, client, ws, id).await;
    }

    fn strand(&self, session: &str, client: &str, open: Open) {
        if open != Open::default() {
            let mut stranded = lock(&self.stranded);
            let cell = stranded
                .entry((session.to_owned(), client.to_owned()))
                .or_default();
            lock(&cell.pending).merge(open);
        }
    }

    /// Closes what an earlier hand back of `client` could not. Fails while
    /// the button is still down in the page: a press sent now would be ended
    /// by the owed release, or drop what the earlier one dragged.
    async fn drain_stranded(
        &self,
        session: &str,
        client: &str,
        ws: &Arc<Ctx<DynContext>>,
        id: &TabId,
    ) -> Result<(), EngineError> {
        let Some(drain) = self.start_stranded_drain(session, client, ws, id, None) else {
            return Ok(());
        };
        let Ok((drained, reloaded)) = drain.await else {
            return Ok(());
        };
        if let Some(url) = reloaded {
            clast_browser_engine::report_reload(url);
        }
        drained
    }

    /// Takes the cancel of a composition from what `client`'s tab is still
    /// owed; whether there was one. A drain that is about to send it goes first.
    async fn take_owed_cancel(&self, session: &str, client: &str) -> bool {
        let key = (session.to_owned(), client.to_owned());
        let Some(cell) = lock(&self.stranded).get(&key).cloned() else {
            return false;
        };
        let _drain = cell.draining.lock().await;
        std::mem::take(&mut lock(&cell.pending).composing)
    }

    fn start_stranded_drain(
        &self,
        session: &str,
        client: &str,
        ws: &Arc<Ctx<DynContext>>,
        id: &TabId,
        deadline: Option<tokio::time::Instant>,
    ) -> Option<tokio::task::JoinHandle<Drained>> {
        let key = (session.to_owned(), client.to_owned());
        let cell = lock(&self.stranded).get(&key).cloned()?;
        let (stranded, ws, id) = (self.stranded.clone(), ws.clone(), id.clone());
        // A timed-out caller drops its join handle, so an input already
        // sent can finish and record its result before anyone retries it.
        Some(tokio::spawn(clast_browser_engine::reporting_reload(
            async move {
                // Page input waits for cleanup. A dialog poll can reply while
                // another drain owns it, without queuing a duplicate release.
                let _drain = if deadline.is_none() {
                    cell.draining.lock().await
                } else if let Ok(guard) = cell.draining.try_lock() {
                    guard
                } else {
                    return Ok(());
                };
                let mut record = std::mem::take(&mut *lock(&cell.pending));
                let settled = settle(ws.as_ref(), &id, &mut record, deadline).await;
                let held = record.pressed.is_some();
                let mut stranded = lock(&stranded);
                let mut pending = lock(&cell.pending);
                record.merge(std::mem::take(&mut *pending));
                *pending = record;
                // A caller already queued on this cell may still need any
                // cleanup added before it gets the lock.
                if *pending == Open::default() && Arc::strong_count(&cell) == 2 {
                    stranded.remove(&key);
                }
                if held { settled } else { Ok(()) }
            },
        )))
    }

    /// Forgets the drive `driven` once it is handed back: its watches go
    /// back to the watch rate.
    fn forget_drive(&self, driven: &Driven) {
        self.drive.send_if_modified(|d| {
            let ends = d.as_ref().is_some_and(|d| d.driven == *driven);
            if ends {
                *d = None;
            }
            ends
        });
    }

    /// Hands back the tab the closed connection `conn` drove.
    async fn release_drive(&self, conn: u64) {
        let drive = self.drive.borrow().clone();
        if let Some(drive) = drive.filter(|d| d.driven.conn == conn) {
            let _input = drive.tab.input.lock().await;
            // Never fails for a disconnected holder.
            let _ = self.end_drive(&drive.driven, &drive.tab, true).await;
        }
    }

    /// Hands back every tab the closed connection `conn` held.
    async fn release_leases(&self, entry: &Arc<WorkspaceEntry<Ctx<DynContext>>>, conn: u64) {
        let tabs = entry.leases.held_by(conn);
        if tabs.is_empty() {
            return;
        }
        let Some(service) = self.me.upgrade() else {
            return;
        };
        // All at once: one tab busy with a long call must not keep the
        // others taken.
        let handed = tabs.into_iter().map(|client| {
            let (entry, service) = (entry.clone(), service.clone());
            tokio::spawn(async move {
                // After the hand back of a drive that another replaced, which
                // can still be cleaning up.
                let state = service.driven_tab(&entry, &client);
                let _input = state.input.lock().await;
                if entry.leases.holder(&client) != Some(conn) {
                    return;
                }
                // A tab of an earlier browser has no refs left to forget.
                let live = live_tab(&entry, &client).await;
                let live = live.as_ref().map(|(ws, id)| (ws, id.clone()));
                if let Some((ws, id)) = &live {
                    let driven = Driven {
                        session: entry.id.clone(),
                        tab: client.clone(),
                        conn,
                    };
                    service.settle_driven(&driven, &state, ws, id).await;
                }
                // Never fails for a disconnected holder.
                let _ = hand_back(&entry, live, client, true, None).await;
            })
        });
        for done in handed.collect::<Vec<_>>() {
            let _ = done.await;
        }
    }

    /// What a note keeps of the element behind `r` in `tab`, checked against
    /// the tab's current revision.
    async fn note_pin(
        &self,
        ws: &Ctx<DynContext>,
        tab: &str,
        r: String,
        revision: u64,
        screenshot: bool,
    ) -> Result<notes::Pinned, ErrorBody> {
        let id = TabId(tab.to_owned());
        let snap = ws.snapshot(&id).await.map_err(error)?;
        if snap.revision != revision {
            return Err(stale_note_ref(&r, revision, snap.revision));
        }
        let element = notes::locate(&snap.text, &r);
        if element.is_none() && !ws.has_picked_ref(&id, &r, revision).await.map_err(error)? {
            return Err(ErrorBody {
                code: ErrorCode::UnknownRef,
                message: format!(
                    "neither the snapshot nor the picker names ref {r} at revision {revision}"
                ),
            });
        }
        let dom = match element {
            Some(_) => None,
            None => ws.picked_anchor(&id, &r, revision).await.map_err(error)?,
        };
        let png = if screenshot {
            let area = clast_browser_engine::Area::Element(r.clone());
            let shot = ws.screenshot(&id, &area).await.map_err(error)?;
            if shot.revision != revision {
                return Err(stale_note_ref(&r, revision, shot.revision));
            }
            Some(notes::Png::new(
                shot,
                notes::capture_target(tab, revision, &r),
            ))
        } else {
            None
        };
        Ok(notes::Pinned {
            label: self.untrusted(
                &snap.url,
                match (&element, dom.as_deref().and_then(notes::dom_label)) {
                    (Some(e), _) => e.line.clone(),
                    (None, Some(label)) => label,
                    (None, None) => "Picked element".into(),
                },
            ),
            url: snap.url,
            revision,
            r#ref: r,
            element,
            dom,
            png,
        })
    }

    /// The tab's snapshot and viewport screenshot, kept as the workspace's
    /// evidence, as far as the engine can take them. With a workflow's
    /// secrets, only the snapshot, redacted: a screenshot could show them.
    async fn capture(
        &self,
        entry: &WorkspaceEntry<Ctx<DynContext>>,
        ws: &Ctx<DynContext>,
        epoch: u32,
        tab: &TabId,
        redactor: Option<Arc<secrets::Redactor>>,
    ) -> Vec<EvidenceHandle> {
        let mut captured = Vec::new();
        let caps = self.caps(entry);
        // A hung page must not hold the reply for two more call deadlines.
        let deadline = tokio::time::Instant::now() + CAPTURE_TIME;
        if caps.contains(&Capability::Snapshot)
            && let read = tokio::time::timeout_at(deadline, ws.snapshot_and_hidden(tab, None))
            && let Ok(Ok((snap, hidden))) = read.await
            // Not kept without them: its address could show one.
            && let Ok(passwords) = ws.typed_passwords(tab).await
        {
            if self.journal.recording() {
                let client = client_tab(tab.0.clone(), epoch);
                let session = &entry.events.journal;
                session.snapshot(&client, &snap, &hidden, false);
            }
            let mut url = snap.shown_url().to_owned();
            secrets::hide_address(&passwords, redactor.as_deref(), &mut url);
            let engine_cut = scope::engine_cut(&snap.text);
            let mut text = snap.text;
            if redactor.is_some() && snap.held.is_some() {
                text = scope::hide_marked(&text);
                url = scope::hide_marked_address(&url);
            }
            let reply = Reply::Snapshot(Snapshot {
                content: self.untrusted(&url, text),
                url,
                revision: snap.revision,
                omitted: 0,
                engine_cut,
                baseline: None,
                compared: None,
            });
            // Redacting a large snapshot takes a while: off the runtime's
            // threads and within the deadline, or the snapshot is not kept.
            let reply = match redactor.clone() {
                None => Some(reply),
                Some(r) => {
                    let redacting = tokio::task::spawn_blocking(move || {
                        let mut reply = reply;
                        r.over([&hidden[..]]).unwrap_or(r).evidence(&mut reply);
                        reply
                    });
                    tokio::time::timeout_at(deadline, redacting)
                        .await
                        .ok()
                        .and_then(Result::ok)
                }
            };
            captured.extend(reply.map(|reply| (EvidenceKind::Snapshot, reply)));
        }
        if redactor.is_none()
            && caps.contains(&Capability::Screenshot)
            && let Ok(Ok(shot)) = tokio::time::timeout_at(
                deadline,
                ws.screenshot(tab, &clast_browser_engine::Area::Viewport),
            )
            .await
        {
            captured.push((EvidenceKind::Screenshot, screenshot_reply(shot)));
        }
        let mut evidence = lock(&entry.evidence);
        let kept: Vec<EvidenceHandle> = captured
            .into_iter()
            .filter_map(|(kind, reply)| {
                let handle = evidence.keep(epoch, reply)?;
                Some(EvidenceHandle { handle, kind })
            })
            .collect();
        // A later item of the batch may have pushed out an earlier one.
        kept.into_iter()
            .filter(|e| evidence.holds(&e.handle))
            .collect()
    }

    fn trace_summary(&self, s: clast_browser_engine::TraceSummary, file: &Path) -> TraceSummary {
        let l = s.load;
        TraceSummary {
            duration_ms: s.duration_ms,
            load: LoadTimings {
                dom_content_loaded_ms: l.dom_content_loaded_ms,
                load_ms: l.load_ms,
                first_contentful_paint_ms: l.first_contentful_paint_ms,
                largest_contentful_paint_ms: l.largest_contentful_paint_ms,
            },
            long_tasks: s
                .long_tasks
                .into_iter()
                .map(|t| LongTask {
                    start_ms: t.start_ms,
                    duration_ms: t.duration_ms,
                    activity: t.activity,
                    function: t
                        .function
                        .map(|f| self.untrusted(t.url.as_deref().unwrap_or("unknown"), f)),
                    url: t.url,
                })
                .collect(),
            contributors: s
                .contributors
                .into_iter()
                .map(|c| Contributor {
                    activity: c.activity,
                    url: c.url,
                    total_ms: c.total_ms,
                })
                .collect(),
            slow_end_ms: s.slow_end_ms,
            incomplete: s.incomplete,
            file: file.display().to_string(),
        }
    }

    /// Unloads, in every workspace, the tabs no call has used for `idle`.
    /// Checks every quarter of `idle`, at least every minute; runs until
    /// dropped.
    pub async fn unload_idle_tabs(self: Arc<Self>, idle: Duration) {
        let mut tick = tokio::time::interval(check_period(idle));
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        loop {
            tick.tick().await;
            self.unload_idle_once(idle).await;
        }
    }

    /// One pass of [`Service::unload_idle_tabs`]. A workspace whose engine
    /// call fails keeps its tabs until the next pass. Never starts a browser.
    pub async fn unload_idle_once(&self, idle: Duration) {
        let live = self.live_generations().await;
        let workspaces = workspaces(&*self.grants.read().await);
        for w in workspaces {
            let context = match &w.binding.lock().await.context {
                Some((g, c)) if live.contains(g) => c.clone(),
                _ => continue,
            };
            let _ = context.unload_idle(idle).await;
        }
    }

    /// Freezes, in every workspace, the tabs no call has used for `idle`,
    /// so idle pages stop using CPU long before they unload. Checks every
    /// quarter of `idle`, at least every minute; runs until dropped.
    pub async fn freeze_idle_tabs(self: Arc<Self>, idle: Duration) {
        let ticks = || {
            let mut tick = tokio::time::interval(check_period(idle));
            tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
            tick
        };
        let freezing = async {
            let mut tick = ticks();
            loop {
                tick.tick().await;
                self.freeze_idle_once(idle).await;
            }
        };
        // Apart from the freezing, which a browser that hangs holds up.
        let keeping = async {
            let mut tick = ticks();
            loop {
                tick.tick().await;
                self.keep_awake_once().await;
            }
        };
        tokio::join!(freezing, keeping);
    }

    /// Tells each host that puts idle tabs to rest by itself (Firefox) which
    /// sessions keep theirs awake.
    async fn keep_awake_once(&self) {
        for w in workspaces(&*self.grants.read().await) {
            if w.keeps_awake()
                && let Some(hosted) = &w.hosted
            {
                hosted.keep_awake();
            }
        }
    }

    /// One pass of [`Service::freeze_idle_tabs`]; returns how many tabs it
    /// froze. A session that is held (a person controls a tab, a tab is
    /// recorded, its agent waits for the person) or runs a workflow keeps
    /// every tab awake. Never starts a browser.
    pub async fn freeze_idle_once(&self, idle: Duration) -> usize {
        let live = self.live_generations().await;
        let workspaces = workspaces(&*self.grants.read().await);
        let mut frozen = 0;
        for w in workspaces {
            if w.keeps_awake() {
                continue;
            }
            let context = match &w.binding.lock().await.context {
                Some((g, c)) if live.contains(g) => c.clone(),
                _ => continue,
            };
            let tabs = context.freeze_idle(idle).await.unwrap_or_default();
            // Held, or a workflow started, while the pass ran: what started
            // before this check missed the freeze and wakes nothing itself.
            if w.keeps_awake() {
                for tab in &tabs {
                    let _ = context.wake(tab).await;
                }
                continue;
            }
            frozen += tabs.len();
        }
        frozen
    }

    /// Whether a reply on this access hides what a tab's password fields held.
    /// Not from the person's app: its window shows the pages as they are.
    fn hides_passwords(ws: &WorkspaceEntry<Ctx<DynContext>>, access: &Access) -> bool {
        !ws.show_revealed_passwords && *access != Access::Host
    }

    /// The same for `op`. The person's window, also in an app of theirs, drives
    /// tabs, answers their dialogs and goes back to the page of a note.
    fn hides_in(ws: &WorkspaceEntry<Ctx<DynContext>>, access: &Access, op: &Op) -> bool {
        let shows = match op {
            Op::Drive { .. } | Op::DriveEnd { .. } | Op::WatchedDialog { .. } => true,
            // The watch window's ([`Self::watch_url`]).
            Op::TabInfo { .. } => *access == Access::Owner,
            Op::NoteCreate { .. }
            | Op::NoteSend { .. }
            | Op::NoteList { .. }
            | Op::NoteLink { .. }
            | Op::NoteUnlink { .. } => access.writes_for_person(),
            op => named_note(op).is_some() && access.writes_for_person(),
        };
        Self::hides_passwords(ws, access) && !shows
    }

    /// One tab as `list_tabs` answers it, before its id gets the epoch.
    fn tab_entry(
        &self,
        ws: &WorkspaceEntry<Ctx<DynContext>>,
        epoch: u32,
        tab: TabId,
        info: TabInfo,
    ) -> TabEntry {
        TabEntry {
            notes_claimed_by: ws.events.claims.holder(&client_tab(tab.0.clone(), epoch)),
            tab: tab.0,
            incarnation: None,
            title: self.untrusted(&info.url, info.title),
            url: info.url,
            revision: info.revision,
            can_go_back: info.can_go_back,
            can_go_forward: info.can_go_forward,
            agent: None,
            shared_with: Vec::new(),
            opener: info.opener.map(|opener| opener.0),
            crashed: false,
            opened_behind: false,
        }
    }

    /// One session's open tabs for the owner ([`Op::ListSessionTabs`]).
    /// Reads only what is there, like [`session_stats`]: it never starts,
    /// wakes or rehosts a browser, so the session's agent still meets a
    /// crash or restart on its own next call.
    async fn session_tabs(&self, ws: &WorkspaceEntry<Ctx<DynContext>>) -> Result<Reply, ErrorBody> {
        let mut context = None;
        let (tabs, epoch) = if let Some(h) = &ws.hosted {
            (h.list_tabs().await.map_err(error)?, 0)
        } else {
            let b = ws.binding.lock().await;
            let epoch = b.epoch;
            match b.context.as_ref().map(|(_, c)| c.clone()) {
                Some(c) => {
                    drop(b);
                    let tabs = c.list_tabs().await.map_err(error)?;
                    context = Some(c);
                    (tabs, epoch)
                }
                None => {
                    let asleep = b.asleep.iter().flat_map(|c| &c.tabs);
                    let tabs = asleep.map(|(t, info, _)| (t.clone(), info.clone()));
                    (tabs.collect(), epoch)
                }
            }
        };
        let mut tabs: Vec<_> = tabs
            .into_iter()
            .map(|(tab, info)| self.tab_entry(ws, epoch, tab, info))
            .collect();
        if let Some(h) = &ws.hosted {
            mark_state(&**h, &mut tabs).await;
        } else if let Some(context) = context {
            mark_state(&*context, &mut tabs).await;
        }
        Ok(client_tabs(Reply::Tabs { tabs }, epoch, &ws.id))
    }

    fn untrusted(&self, url: &str, text: String) -> Untrusted {
        Untrusted {
            origin: origin(url),
            nonce: self.nonce.clone(),
            text,
        }
    }

    /// The capabilities a workspace's engine has: the service's own, or the
    /// live host's. A hosted workspace without a host reports every one a
    /// host can have, so its calls answer `host_unavailable` rather than
    /// `unsupported`.
    fn caps(&self, ws: &WorkspaceEntry<Ctx<DynContext>>) -> Cow<'static, [Capability]> {
        self.declared_capabilities(ws)
            .unwrap_or(Cow::Borrowed(clast_browser_engine_hosted::CAPABILITIES))
    }

    fn declared_capabilities(
        &self,
        ws: &WorkspaceEntry<Ctx<DynContext>>,
    ) -> Option<Cow<'static, [Capability]>> {
        match &ws.hosted {
            None => Some(Cow::Borrowed(self.capabilities)),
            Some(h) => h.capabilities().map(Cow::Owned),
        }
    }

    fn workspace_capabilities(
        &self,
        ws: &WorkspaceEntry<Ctx<DynContext>>,
    ) -> Result<Reply, ErrorBody> {
        let caps = self.declares(ws)?.into_owned();
        Ok(Reply::WorkspaceCapabilities(WorkspaceCapabilities::new(
            caps,
        )))
    }

    /// The capabilities of the browser it has now.
    fn declares(
        &self,
        ws: &WorkspaceEntry<Ctx<DynContext>>,
    ) -> Result<Cow<'static, [Capability]>, ErrorBody> {
        self.declared_capabilities(ws).ok_or_else(|| {
            err(
                ErrorCode::HostUnavailable,
                "workspace has no connected host",
            )
        })
    }

    /// How long a host gets to answer a call, and how long one that missed
    /// a deadline may stay silent, for hosted workspaces created from now
    /// on.
    pub fn set_host_timing(&self, deadline: Duration, grace: Duration) {
        *lock(&self.host_timing) = Timing { deadline, grace };
    }

    /// How long a held key stays down without key input from its holder
    /// (30 seconds by default), for key presses from now on.
    /// How long receipts are kept and how many a workspace holds, instead
    /// of [`clast_browser_protocol::RECEIPT_TTL_MS`] and
    /// [`clast_browser_protocol::MAX_RECEIPTS`]; for tests.
    pub fn set_receipt_limits(&self, ttl: Duration, cap: usize) {
        *lock(&self.receipt_limits) = receipts::Limits { ttl, cap };
    }

    pub fn set_hold_timeout(&self, timeout: Duration) {
        *lock(&self.hold_timeout) = timeout;
    }

    /// Restarts the deadline that ends `client`'s hold.
    fn hold_timer(&self, entry: &Arc<WorkspaceEntry<Ctx<DynContext>>>, client: &str) {
        let Some(id) = entry.holds.id_of(client) else {
            return;
        };
        let after = *lock(&self.hold_timeout);
        let (entry2, client2) = (entry.clone(), client.to_owned());
        let task = tokio::spawn(async move {
            tokio::time::sleep(after).await;
            // This hold only: a later one on the tab is not its to end.
            release_hold(&entry2, &client2, holds::Only::Hold(id)).await;
        });
        entry.holds.set_timer(client, task.abort_handle());
    }

    /// Releases every key the closed connection `conn` held. Grant
    /// revocation calls this for the connections it closes.
    async fn release_holds(&self, entry: &Arc<WorkspaceEntry<Ctx<DynContext>>>, conn: u64) {
        for client in entry.holds.held_by(conn) {
            release_hold(entry, &client, holds::Only::Holder(conn)).await;
        }
    }

    /// Cancels the picks the closed connection `conn` armed: its owner is
    /// gone and no one else may complete them.
    async fn release_pickers(&self, entry: &Arc<WorkspaceEntry<Ctx<DynContext>>>, conn: u64) {
        for client in entry.events.pickers.armed_by(conn) {
            let _gate = entry.holds.gate(&client).lock_owned().await;
            if !entry.events.pickers.owned_by(conn, &client) {
                continue;
            }
            match live_tab(entry, &client).await {
                Some((ws, tab)) => {
                    if cancel_pick(entry, ws.as_ref(), &tab, &client)
                        .await
                        .is_err()
                    {
                        entry.events.pickers.disarm(&client);
                    }
                }
                None => entry.events.pickers.disarm(&client),
            }
        }
    }

    #[cfg(test)]
    async fn create_workspace(
        &self,
        engine: Option<WorkspaceEngine>,
        provenance: Option<Provenance>,
    ) -> Result<Reply, ErrorBody> {
        self.create_keyed_workspace(engine, provenance, None, false, Purpose::Agents, None)
            .await
    }

    async fn create_keyed_workspace(
        &self,
        engine: Option<WorkspaceEngine>,
        provenance: Option<Provenance>,
        session_key: Option<String>,
        show_revealed_passwords: bool,
        purpose: Purpose,
        wait_ms: Option<u64>,
    ) -> Result<Reply, ErrorBody> {
        let private_test = purpose == Purpose::PrivateTest;
        let wait = admission::session_wait(wait_ms)?;
        if private_test && engine == Some(WorkspaceEngine::Hosted) {
            let refused = "a private test workspace is the service's own, never hosted by an app";
            return Err(err(ErrorCode::BadRequest, refused));
        }
        let key = session_key
            .as_deref()
            .map(|key| private_key(key, private_test.then_some(engine)));
        if key.is_some() && engine == Some(WorkspaceEngine::Hosted) {
            let refused =
                "a session key names an agent's own workspace, which is not hosted by an app";
            return Err(err(ErrorCode::BadRequest, refused));
        }
        let engine = resolve_workspace_engine(
            engine.or_else(|| self.saved_agent_engine()),
            self.prefer_webkit,
        );
        let for_agents = engine != WorkspaceEngine::Hosted && purpose != Purpose::Person;
        let limited = for_agents && self.admission.limited();
        let mut place = None;
        // A keyed workspace is looked up and made under one write lock, so
        // two harness processes with the same key share one session. The
        // lock is not held while a request waits for its place, so the
        // look is repeated once it has one.
        let (keyed, _active) = loop {
            let active = Active::enter(&self.activity);
            let mut keyed = None;
            if let Some(key) = &key {
                let mut grants = self.grants.write().await;
                if let Some((reply, startup)) = resume(&mut grants, key, private_test) {
                    drop(grants);
                    drop(place);
                    started(startup).await?;
                    return Ok(reply);
                }
                keyed = Some(grants);
            }
            if !limited || place.is_some() {
                break (keyed, active);
            }
            drop((keyed, active));
            self.can_run(engine)?;
            place = self
                .take_place(key.as_ref().map(|key| (key, private_test)), wait)
                .await?;
        };
        let events = Stream::new();
        let tabs = Arc::new(std::sync::Mutex::new(tab_lifecycle::Tabs::default()));
        let (binding, hosted) = match engine {
            // Its context is made by its first call that needs the browser
            // ([`Service::context`]), which starts one if none runs.
            WorkspaceEngine::Chromium => {
                let binding = Binding {
                    context: None,
                    epoch: 0,
                    restart_owed: false,
                    asleep: None,
                    forwarder: None,
                };
                (binding, None)
            }
            WorkspaceEngine::Hosted | WorkspaceEngine::Firefox | WorkspaceEngine::Webkit => {
                self.can_run(engine)?;
                let (binding, context) = self.hosted_binding(&events, &tabs);
                (binding, Some(context))
            }
        };
        let mut grants = match keyed {
            Some(grants) => grants,
            None => self.grants.write().await,
        };
        // An ending session keeps no claim on the key: if its end is
        // cancelled, the new one still answers for it (codex review on
        // d943b04a).
        if let Some(key) = &key {
            for w in workspaces(&grants) {
                if w.session.holds_key(key) {
                    w.session.drop_key();
                }
            }
        }
        // Assigned under the write lock, so two new sessions never pick the
        // same glyph.
        let live: Vec<_> = workspaces(&grants)
            .iter()
            .map(|w| w.session.identity())
            .collect();
        let identity = identity::assign(&live, key.as_ref(), None, &mut lock(&self.recent_colors));
        let identity = Arc::new(std::sync::Mutex::new(identity));
        let session =
            sessions::Session::new(provenance.unwrap_or(Provenance::Explicit), key, identity);
        let entry = Arc::new(WorkspaceEntry {
            hosted,
            show_revealed_passwords,
            private_test,
            lent: purpose == Purpose::Lent,
            person: purpose == Purpose::Person,
            half_restored: Arc::default(),
            service_host: service_host(engine),
            webkit_store: (engine == WorkspaceEngine::Webkit).then(|| random_hex()[..32].into()),
            app: (engine == WorkspaceEngine::Webkit)
                .then(|| self.app.socket())
                .flatten(),
            startup: tokio::sync::watch::channel(match engine {
                WorkspaceEngine::Firefox | WorkspaceEngine::Webkit => None,
                _ => Some(Ok(())),
            })
            .0,
            ..self.new_entry(self.next_id(), events, tabs, binding, session)
        });
        let id = entry.id.clone();
        let (mut token, mut host_token) = (random_hex(), random_hex());
        // Also for the person's tabs: the grants list each workspace by it.
        grants.insert(
            digest(&token),
            Grant::Workspace(entry.clone(), Access::Agent),
        );
        if entry.person {
            // No agent works in it, so nobody learns the token.
            token.clear();
        }
        grants.insert(
            digest(&host_token),
            Grant::Workspace(entry.clone(), Access::Host),
        );
        // The grants list it now. Freed under their lock, so that no other
        // request counts it twice.
        drop(place);
        drop(grants);
        if service_host(engine) {
            // Also when this call is dropped mid-start (its client hung
            // up): nothing reached the client, so the workspace never was.
            let unstarted = {
                let (service, ws) = (self.me.clone(), entry.clone());
                Unstarted(Some(Box::new(move || {
                    let Ok(runtime) = tokio::runtime::Handle::try_current() else {
                        lock(&ws.host_process).take();
                        return;
                    };
                    runtime.spawn(async move {
                        if let Some(service) = service.upgrade() {
                            service.never_was(&ws).await;
                            service.forget_store(&ws).await;
                        }
                    });
                })))
            };
            // Declared after `unstarted`, so dropped first: a resume hears
            // the failure before the grants go.
            let guard = StartupGuard(&entry.startup);
            let started = if engine == WorkspaceEngine::Webkit {
                // Held from here: an end meanwhile forgets the store only
                // after the handoff.
                let one = entry.rehosting.clone().lock_owned().await;
                if entry.keeps_store()
                    && let Some(store) = &entry.webkit_store
                    && let Err(e) = self.spaces.add_workspace(store, entry.app.as_deref())
                {
                    eprintln!(
                        "clast-browserd: a WebKit workspace's store may outlive this service: {e}"
                    );
                }
                self.hand_off(&entry, one, host_token.clone()).await
            } else {
                self.host_firefox(&entry, &host_token).await
            };
            // Before the grants go: a resume that began meanwhile has its
            // token removed below, and none begins after.
            guard.finish(started.clone());
            if let Err(e) = started {
                // Nothing reached the client: the workspace never was.
                self.never_was(&entry).await;
                // An app the handoff reached may have opened the store.
                if let Some(service) = self.me.upgrade() {
                    let ws = entry.clone();
                    tokio::spawn(async move { service.forget_store(&ws).await });
                }
                return Err(e);
            }
            unstarted.disarm();
            // The service is this workspace's host; no client may be.
            host_token.clear();
        }
        Ok(Reply::Workspace {
            workspace: id,
            token,
            host_token,
        })
    }

    /// Ends the last workspace for the person's tabs, which an app that quit
    /// or crashed left, so that the next one's browser gets its profile.
    /// Refuses while an app is connected to it.
    async fn end_last_person_workspace(&self) -> Result<(), ErrorBody> {
        if self.session_browsers.get().is_none() {
            let why = "this service has no browser for each session, so it keeps no sign-ins";
            return Err(err(ErrorCode::Unsupported, why));
        }
        let mut last = workspaces(&*self.grants.read().await);
        last.retain(|ws| ws.person && !ws.session.is_closed());
        let deadline = Instant::now() + HOST_GONE_WITHIN;
        for ws in last {
            while ws.hosts.load(Ordering::Relaxed) > 0 {
                if Instant::now() >= deadline {
                    let why = "your tabs are open in another copy of the app; quit that one first";
                    return Err(err(ErrorCode::Busy, why));
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
            // Also ends the grace of one that was ending. Nobody can undo it
            // once closed; an undo that came before that does not count.
            while !ws.session.is_closed() {
                self.end_after(&ws, Duration::ZERO);
                if let Some(place) = self.begin_close(&ws).await
                    && let Some(service) = self.me.upgrade()
                {
                    // The next browser waits for the end of this one.
                    let ws = ws.clone();
                    tokio::spawn(async move { service.finish_close(&ws, place).await });
                }
            }
        }
        Ok(())
    }

    /// Removes a workspace whose start failed and ends its host. Its place
    /// goes from the grants to the host under one lock, so nobody counts it
    /// twice.
    async fn never_was(&self, ws: &Arc<WorkspaceEntry<Ctx<DynContext>>>) {
        let mut grants = self.grants.write().await;
        grants.retain(|_, g| !matches!(g, Grant::Workspace(w, _) if Arc::ptr_eq(w, ws)));
        let place = admission::for_agents(ws).then(|| self.admission.hold(ws));
        self.end_host(ws, place);
    }

    /// Whether this service can make workspaces on `engine`.
    fn can_run(&self, engine: WorkspaceEngine) -> Result<(), ErrorBody> {
        match engine {
            WorkspaceEngine::Firefox
                if !(cfg!(target_os = "linux") && lock(&self.firefox).is_some()) =>
            {
                let why = "Firefox workspaces run on Linux, in a service that can start one";
                Err(err(ErrorCode::Unsupported, why))
            }
            WorkspaceEngine::Webkit if lock(&self.webkit).is_none() => {
                let why = if cfg!(target_os = "macos") {
                    "this service cannot locate the Mac app"
                } else {
                    "WebKit workspaces require macOS"
                };
                Err(webkit_unavailable(ErrorCode::Unsupported, why))
            }
            _ => Ok(()),
        }
    }

    fn saved_agent_engine(&self) -> Option<WorkspaceEngine> {
        let file = settings::File::read(&self.files_dir).ok()?;
        match file.get(Key::AgentEngine)? {
            "chromium" => Some(WorkspaceEngine::Chromium),
            "webkit" => Some(WorkspaceEngine::Webkit),
            "firefox" => Some(WorkspaceEngine::Firefox),
            _ => None,
        }
    }

    /// The tabs of a workspace an app hosts, feeding `events` and `tabs`.
    fn hosted_binding(
        &self,
        events: &Arc<Stream>,
        tabs: &Arc<std::sync::Mutex<tab_lifecycle::Tabs>>,
    ) -> (Binding<Ctx<DynContext>>, Arc<HostedContext>) {
        let context = Arc::new(HostedContext::new(*lock(&self.host_timing)));
        let _ = events.hosted.set(Arc::downgrade(&context));
        tab_lifecycle::Tabs::observe(tabs, context.as_ref(), 0, 0);
        // Generation 0 is no browser's: only this context feeds it.
        let ctx = Arc::new(Ctx::Hosted(context.clone()));
        let forwarder = self.pipe(&ctx, events, (0, 0));
        let binding = Binding {
            context: None,
            epoch: 0,
            restart_owed: false,
            asleep: None,
            forwarder,
        };
        (binding, context)
    }

    /// The number in the next workspace's id.
    fn next_id(&self) -> u64 {
        self.next_workspace
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed)
    }

    /// Workspace `w<n>`, hosted by no app and started, for the caller to
    /// fill in and put in the grants.
    fn new_entry(
        &self,
        n: u64,
        events: Arc<Stream>,
        tabs: Arc<std::sync::Mutex<tab_lifecycle::Tabs>>,
        binding: Binding<Ctx<DynContext>>,
        session: Arc<sessions::Session>,
    ) -> WorkspaceEntry<Ctx<DynContext>> {
        let _ = events.identity.set(session.identity.clone());
        events.follow(&tabs);
        let id = format!("w{n}");
        events.history.start(self.history.clone(), id.clone());
        let pairing = Arc::new(pairing::Pairing::default());
        let weak = self.me.clone();
        let shares = pairing.clone();
        let stream = events.clone();
        lock(&tabs).on_close(Box::new(move |tab| {
            let ended = shares.stop_sharing(tab);
            if !ended.is_empty()
                && let Some(service) = weak.upgrade()
            {
                service.forget_tab_tokens(ended);
                // The shared tab's descendants lose the agent's mark too.
                // Marks lock before the tab lifecycle lock held here.
                let (stream, shares) = (stream.clone(), shares.clone());
                tokio::spawn(async move { stream.shares_ended(&shares) });
            }
        }));
        WorkspaceEntry {
            id,
            show_revealed_passwords: false,
            private_test: false,
            lent: false,
            person: false,
            hosts: AtomicUsize::default(),
            half_restored: Arc::default(),
            binding: tokio::sync::Mutex::new(binding),
            evidence: std::sync::Mutex::default(),
            notes: std::sync::Mutex::default(),
            anchors: anchors::Kept::default(),
            overlays: overlays::Overlays::default(),
            events,
            tabs,
            leases: Arc::default(),
            holds: holds::Holds::default(),
            selecting: Arc::default(),
            taking_over: Arc::default(),
            hosted: None,
            host_process: std::sync::Mutex::new(None),
            host_lost: AtomicBool::new(false),
            service_host: false,
            webkit_store: None,
            app: None,
            space: None,
            rehosting: Arc::default(),
            startup: tokio::sync::watch::channel(Some(Ok(()))).0,
            pairing,
            cookie_owners: tokio::sync::Mutex::default(),
            uploads: uploads::Uploads::default(),
            receipts: receipts::Receipts::default(),
            workflows: AtomicUsize::default(),
            calls: AtomicUsize::default(),
            watchers: AtomicUsize::default(),
            session,
        }
    }

    /// Starts the host for Firefox workspace `ws` and waits for installation
    /// followed by a bounded start and attach.
    async fn host_firefox(
        &self,
        ws: &Arc<WorkspaceEntry<Ctx<DynContext>>>,
        host_token: &str,
    ) -> Result<(), ErrorBody> {
        let launcher = lock(&self.firefox).clone();
        let (Some(launcher), Some(hosted)) = (launcher, ws.hosted.clone()) else {
            return Err(err(
                ErrorCode::Unsupported,
                "this service starts no Firefox",
            ));
        };
        let stopping = || err(ErrorCode::Engine, "the service is stopping");
        let runs = self.firefox_hosts_run.clone().read_owned().await;
        if *self.browsers_closed.borrow() {
            return Err(stopping());
        }
        let exited = Arc::new(AtomicBool::new(false));
        // The host's end is the workspace's: a gone Firefox leaves nothing
        // to serve, and its calls answer `host_unavailable` meanwhile.
        let (service, weak, flag) = (self.me.clone(), Arc::downgrade(ws), exited.clone());
        let (process, output) = launcher
            .spawn(
                host_token,
                move || {
                    flag.store(true, Ordering::SeqCst);
                    if let (Some(service), Some(ws)) = (service.upgrade(), weak.upgrade()) {
                        ws.host_lost.store(true, Ordering::SeqCst);
                        service.begin_end(&ws);
                    }
                },
                runs,
            )
            .await
            .map_err(|e| err(ErrorCode::Engine, &format!("start the Firefox host: {e}")))?;
        {
            let mut slot = lock(&ws.host_process);
            // Set before `close_browsers` looks into this slot.
            if *self.browsers_closed.borrow() {
                return Err(stopping());
            }
            // Closing the session takes the process from this same slot. If
            // that was before now, the failed start does ([`Self::end_host`]).
            *slot = Some(process);
            if ws.session.is_closed() {
                return Err(err(
                    ErrorCode::HostUnavailable,
                    "the Firefox workspace closed during startup",
                ));
            }
        }
        let pid =
            firefox_host::wait_for_start(output, &hosted, &exited, firefox_host::ATTACH_WITHIN)
                .await?;
        if let Some(host) = lock(&ws.host_process).as_mut() {
            host.browser = pid;
        }
        Ok(())
    }

    /// Hands WebKit workspace `ws` to its app and waits for the app to attach
    /// as its host.
    async fn host_webkit(
        &self,
        ws: &Arc<WorkspaceEntry<Ctx<DynContext>>>,
        host_token: &str,
    ) -> Result<(), ErrorBody> {
        let launcher = self.launcher(ws.app.as_deref());
        let (Some(launcher), Some(hosted)) = (launcher, ws.hosted.clone()) else {
            return Err(webkit_unavailable(
                ErrorCode::Unsupported,
                "this service cannot reach the Mac app",
            ));
        };
        launcher
            .hand(host_token, ws.webkit_store.as_deref())
            .await
            .map_err(|e| webkit_unavailable(ErrorCode::Engine, &e))?;
        let deadline = Instant::now() + launcher.attach_within;
        while hosted.capabilities().is_none() {
            if Instant::now() >= deadline {
                let why = "the app took the workspace but did not attach in time";
                return Err(webkit_unavailable(ErrorCode::Timeout, why));
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        // The Mac app hears of the stores it still has to remove when it
        // registers as the profile host, which another app need not do.
        if let Some(app) = ws.app.clone()
            && let Some(service) = self.me.upgrade()
        {
            tokio::spawn(async move { service.forget_held_by(&app).await });
        }
        Ok(())
    }

    /// Hands WebKit workspace `ws` to the Mac app again when its app went
    /// away (it quit or crashed), starting the app if none runs. The new
    /// host opens every tab again by its URL, with the workspace's cookies
    /// and site storage from its persistent store. A fresh host token
    /// replaces the old one, so the service never keeps a host token.
    async fn rehost_webkit(
        &self,
        ws: &Arc<WorkspaceEntry<Ctx<DynContext>>>,
    ) -> Result<(), ErrorBody> {
        let (Some(_), Some(hosted)) = (&ws.webkit_store, &ws.hosted) else {
            return Ok(());
        };
        if hosted.capabilities().is_some() {
            return Ok(());
        }
        let one = ws.rehosting.clone().lock_owned().await;
        let started = matches!(*ws.startup.borrow(), Some(Ok(())));
        if !started || hosted.capabilities().is_some() || ws.session.is_closed() {
            return Ok(());
        }
        let host_token = random_hex();
        {
            let mut grants = self.grants.write().await;
            if ws.session.is_closed() {
                return Ok(());
            }
            grants.retain(
                |_, g| !matches!(g, Grant::Workspace(w, Access::Host) if Arc::ptr_eq(w, ws)),
            );
            grants.insert(
                digest(&host_token),
                Grant::Workspace(ws.clone(), Access::Host),
            );
        }
        self.hand_off(ws, one, host_token).await
    }

    /// [`Service::host_webkit`] in a task of its own that holds `one`, the
    /// workspace's handoff lock: a call dropped mid-handoff (its client or
    /// the session hung up) must not let a `forget` overtake an app that is
    /// still opening the store.
    async fn hand_off(
        &self,
        ws: &Arc<WorkspaceEntry<Ctx<DynContext>>>,
        one: tokio::sync::OwnedMutexGuard<()>,
        host_token: String,
    ) -> Result<(), ErrorBody> {
        let (service, ws) = (self.me.clone(), ws.clone());
        let handoff = tokio::spawn(async move {
            let _one = one;
            match service.upgrade() {
                Some(service) => service.host_webkit(&ws, &host_token).await,
                None => Ok(()),
            }
        });
        handoff.await.unwrap_or_else(|_| {
            Err(webkit_unavailable(
                ErrorCode::Engine,
                "the app handoff failed",
            ))
        })
    }

    /// Tells the running app to delete WebKit workspace `ws`'s store, after
    /// any handoff under way: an app it reached has opened the store first.
    /// With no app running the next one is told. The removal runs on its
    /// own: a slow one holds up no session's end.
    async fn forget_store(&self, ws: &WorkspaceEntry<Ctx<DynContext>>) {
        let Some(store) = &ws.webkit_store else {
            return;
        };
        let _handoffs = ws.rehosting.lock().await;
        self.spaces.closed(store);
        let listed =
            ws.space.is_some() || ws.keeps_store() && self.spaces.end_workspace(store).is_ok();
        if listed {
            if let Some(service) = self.me.upgrade() {
                tokio::spawn(async move { service.forget_deleted(false).await });
            }
            return;
        }
        // Not written down, but no later service opens this store: the
        // running app can remove it now.
        let launcher = self.launcher(ws.app.as_deref());
        if let Some(launcher) = launcher {
            let store = store.clone();
            tokio::spawn(async move { launcher.forget(&store).await });
        }
    }

    /// Lets this service make WebKit workspaces, hosted by the Mac app
    /// `app` (`clast-browser-shell`) for the service on `socket`.
    pub fn set_webkit_host(&self, app: PathBuf, socket: PathBuf, state_dir: Option<PathBuf>) {
        *lock(&self.webkit) = Some(webkit_host::Launcher::new(app, socket, state_dir));
    }

    /// How long a started app gets to listen, and the app to attach once it
    /// took a WebKit workspace, instead of 20 s and 60 s; for tests. Call
    /// after [`Service::set_webkit_host`].
    pub fn set_webkit_host_timing(&self, listen: Duration, attach: Duration) {
        if let Some(launcher) = lock(&self.webkit).as_mut() {
            launcher.listen_within = listen;
            launcher.attach_within = attach;
        }
    }

    /// Lets this service start Firefox workspaces: `exe` is the binary
    /// that runs `firefox-host`, which connects back on `socket` and puts a
    /// tab to rest that no call has used for `freeze_after`.
    pub fn set_firefox_host(
        &self,
        exe: PathBuf,
        socket: PathBuf,
        cache_dir: PathBuf,
        freeze_after: Option<Duration>,
    ) {
        *lock(&self.firefox) = Some(firefox_host::Launcher {
            exe,
            socket,
            cache_dir,
            freeze_after,
        });
    }

    /// How long an ending session waits for [`Op::CancelEnd`] (10 s unless
    /// set), for sessions that start ending from now on.
    #[doc(hidden)]
    /// The build `status` reports; the daemon sets its own
    /// [`clast_browser_protocol::exe_build`].
    pub fn set_build(&self, build: String) {
        *lock(&self.build) = build;
    }

    pub fn set_end_grace(&self, grace: Duration) {
        *lock(&self.end_grace) = grace;
    }

    /// [`arrival`] of a saved workflow on the owner's connection, whose
    /// workspace has to be looked up.
    async fn replay_arrival(
        &self,
        grant: &Grant<Ctx<DynContext>>,
        conn: u64,
        op: &Op,
    ) -> Option<lease::Mark> {
        let (
            Grant::Owner,
            Op::RunSaved {
                session,
                tab: Some(tab),
                ..
            },
        ) = (grant, op)
        else {
            return None;
        };
        let ws = self.find_session(session).await.ok()?;
        Some(arrival_in(&ws, conn, tab))
    }

    async fn find_session(
        &self,
        id: &str,
    ) -> Result<Arc<WorkspaceEntry<Ctx<DynContext>>>, ErrorBody> {
        let found = workspaces(&*self.grants.read().await)
            .into_iter()
            .find(|w| w.id == id);
        found.ok_or_else(|| err(ErrorCode::UnknownSession, "no workspace has that id"))
    }

    async fn list_sessions(&self) -> Reply {
        let mut all = workspaces(&*self.grants.read().await);
        all.sort_by(|a, b| (a.id.len(), &a.id).cmp(&(b.id.len(), &b.id)));
        let keep = self
            .keep_settled_ms
            .load(std::sync::atomic::Ordering::Relaxed);
        let sessions = all
            .iter()
            .map(|w| {
                let (agents, last_call_ms, state) = w.session.report();
                // A held session is not ended while held (`settle_once`), so
                // it has no deadline to report.
                let ends_ms =
                    (w.session.provenance == Provenance::McpAuto && keep != u64::MAX && !w.held())
                        .then(|| w.session.ends_at_ms(keep))
                        .flatten();
                // Before the tabs: a hosted engine name takes the hosted
                // state's lock, whose tab events then lock the tabs.
                let browser = self.workspace_identity(w);
                // Tabs before requests, the order `held` takes them in.
                let tabs = lock(&w.tabs);
                let human_requests = w.events.human.list(|t| tabs.is_open(t));
                SessionInfo {
                    id: w.id.clone(),
                    created_ms: w.session.created_ms,
                    last_call_ms,
                    agents,
                    tabs: tabs.count() as u64,
                    provenance: w.session.provenance,
                    state,
                    identity: Some(w.session.identity()),
                    agent: w.session.agent(),
                    human_requests,
                    ends_ms,
                    engine: browser.engine,
                    mode: Some(browser.mode),
                    open_tabs: tabs.open().to_vec(),
                    space: w.space.clone(),
                    private_test: w.private_test,
                    person: w.person,
                }
            })
            .collect();
        Reply::Sessions { sessions }
    }

    /// What the running browser and every session cost ([`Op::Stats`]),
    /// without starting a browser or touching a tab.
    async fn stats(&self) -> Reply {
        let mut running = Vec::new();
        let slots: Vec<_> = lock(&self.browsers)
            .iter()
            .map(|(key, slot)| (key.clone(), slot.clone()))
            .collect();
        for (key, slot) in slots {
            if let Some(r) = slot.lock().await.running.clone()
                && !r.engine.exited()
            {
                running.push((key, r));
            }
        }
        running.sort_by_key(|(_, r)| r.generation);
        let mut owners = HashMap::new();
        let mut incomplete = false;
        let browser = async {
            if running.is_empty() {
                return None;
            }
            // Each browser's processes, sampled over the same second.
            let sampling: Vec<_> = (running.into_iter())
                .map(|(key, r)| {
                    (
                        key,
                        tokio::spawn(async move { r.engine.process_stats().await }),
                    )
                })
                .collect();
            // A browser that ended meanwhile has no rows; the others keep
            // theirs.
            let mut processes: Option<Vec<_>> = None;
            for (key, sample) in sampling {
                if let Ok(Ok(sampled)) = sample.await {
                    for p in &sampled {
                        usage::record_owner(&mut owners, p.pid, &key);
                    }
                    processes.get_or_insert_default().extend(sampled);
                } else {
                    incomplete = true;
                }
            }
            Some(BrowserStats {
                engine: self.engine_name.to_owned(),
                processes: processes.map(|p| {
                    p.into_iter()
                        .map(|p| ProcessStats {
                            pid: p.pid,
                            kind: p.kind,
                            cpu_percent: p.cpu_percent,
                            memory_bytes: p.memory_bytes,
                        })
                        .collect()
                }),
            })
        };
        let mut all = workspaces(&*self.grants.read().await);
        all.sort_by(|a, b| (a.id.len(), &a.id).cmp(&(b.id.len(), &b.id)));
        let mut host_owners = HashMap::new();
        let hosts = all
            .iter()
            .filter_map(|w| {
                let slot = lock(&w.host_process);
                let host = slot.as_ref()?;
                usage::record_owner(&mut host_owners, host.pid, &w.id);
                Some((host.pid, host.browser))
            })
            .collect::<Vec<_>>();
        let sessions = async {
            let mut sessions = Vec::with_capacity(all.len());
            for w in &all {
                sessions.push(session_stats(w).await);
            }
            sessions
        };
        // The CPU sample's second runs while the sessions are read.
        let (browser, sessions, firefox_processes, service) = tokio::join!(
            browser,
            sessions,
            firefox_stats::sample(&hosts),
            usage::service()
        );
        let firefox_processes = firefox_processes
            .into_iter()
            .filter_map(|(host, row)| {
                usage::record_owner(&mut owners, row.pid, host_owners.get(&host)?);
                Some(row)
            })
            .collect();
        let mut stats = Stats {
            service: Some(service),
            coverage_notes: Vec::new(),
            browser,
            sessions,
            firefox_processes,
        };
        usage::finish(
            &mut stats,
            owners,
            incomplete,
            all.iter().any(|w| w.webkit_store.is_some()),
            !hosts.is_empty(),
        );
        Reply::Stats(stats)
    }

    /// Stores what an agent says of itself, checked against its
    /// connection's peer, and names the session's glyph after its label or
    /// worktree. Under the write lock, so glyphs stay unique.
    async fn report_context(
        &self,
        ws: &Arc<WorkspaceEntry<Ctx<DynContext>>>,
        conn: u64,
        context: clast_browser_protocol::AgentContext,
    ) {
        let peer = lock(&self.peers).get(&conn).cloned().unwrap_or_default();
        let source = identity::glyph_source(&context);
        let grants = self.grants.write().await;
        let glyph = source.map(|source| {
            let others: Vec<_> = workspaces(&grants)
                .iter()
                .filter(|w| !Arc::ptr_eq(w, ws))
                .map(|w| w.session.identity().glyph)
                .collect();
            identity::glyph(others.iter().map(String::as_str), Some(&source))
        });
        ws.session.reported(identity::check(context, peer), glyph);
    }

    async fn end_session(&self, id: &str, delete_space: bool) -> Result<(), ErrorBody> {
        let ws = self.find_session(id).await?;
        if let Some(project) = ws.space.as_ref().filter(|_| !delete_space) {
            let tabs = lock(&ws.tabs).count();
            let e = format!(
                "{id} is the own space of {project}: ending it deletes its logins and its {tabs} open tabs for good; ask the person, then delete the space"
            );
            return Err(err(ErrorCode::BadRequest, &e));
        }
        self.begin_end(&ws);
        Ok(())
    }

    async fn cancel_end(&self, id: &str) -> Result<(), ErrorBody> {
        let ws = self.find_session(id).await?;
        if ws.host_lost.load(Ordering::SeqCst) {
            let why = "that session's Firefox host is gone; it can only end";
            return Err(err(ErrorCode::BadRequest, why));
        }
        ws.session
            .cancel_end()
            .map_err(|_| err(ErrorCode::BadRequest, "that session is not ending"))
    }

    async fn revive_session(&self, id: &str) -> Result<(), ErrorBody> {
        let ws = self.find_session(id).await?;
        if ws.space.is_some() {
            // Also when it is active: the app that hosted it may have quit,
            // and the person wants to see its tabs with no agent around.
            let _ = ws.session.revive();
            return self.rehost_webkit(&ws).await;
        }
        ws.session
            .revive()
            .map_err(|_| err(ErrorCode::BadRequest, "that session is not settled"))
    }

    /// Puts an active session in `ending`; [`Service::close_session`] closes
    /// it after the grace unless the owner cancels.
    fn begin_end(&self, ws: &Arc<WorkspaceEntry<Ctx<DynContext>>>) {
        self.end_after(ws, *lock(&self.end_grace));
    }

    /// Ends the lent workspace `id` if its app does not come to host it: an
    /// app that died before that has no connection to end it with.
    fn expect_host(&self, id: String) {
        let (service, wait) = (self.me.clone(), *lock(&self.end_grace));
        tokio::spawn(async move {
            tokio::time::sleep(wait).await;
            let Some(service) = service.upgrade() else {
                return;
            };
            if let Ok(ws) = service.find_session(&id).await
                && ws
                    .hosted
                    .as_ref()
                    .is_some_and(|h| h.capabilities().is_none())
            {
                service.end_after(&ws, Duration::ZERO);
            }
        });
    }

    fn end_after(&self, ws: &Arc<WorkspaceEntry<Ctx<DynContext>>>, grace: Duration) {
        let (service, ws2) = (self.me.clone(), ws.clone());
        ws.session.begin_end(|| {
            tokio::spawn(async move {
                tokio::time::sleep(grace).await;
                if let Some(service) = service.upgrade() {
                    service.close_session(&ws2).await;
                }
            })
            .abort_handle()
        });
    }

    /// The end of an `ending` session: its tokens go, its open connections
    /// close, then its tabs and context.
    async fn close_session(&self, ws: &Arc<WorkspaceEntry<Ctx<DynContext>>>) {
        if let Some(place) = self.begin_close(ws).await {
            self.finish_close(ws, place).await;
        }
    }

    /// Closes an `ending` session for good, with the place it still holds:
    /// [`Service::finish_close`] has to follow. `None` when it was not ending.
    async fn begin_close(
        &self,
        ws: &Arc<WorkspaceEntry<Ctx<DynContext>>>,
    ) -> Option<Option<admission::Place>> {
        // Closed, it no longer counts, but its place frees only once its
        // browser is gone. Both under one lock, as when it was made.
        let _grants = self.grants.write().await;
        let place = admission::counts(ws).then(|| self.admission.hold(ws));
        if !ws.session.close() {
            return None;
        }
        ws.events.apps.close();
        Some(place)
    }

    async fn finish_close(
        &self,
        ws: &Arc<WorkspaceEntry<Ctx<DynContext>>>,
        place: Option<admission::Place>,
    ) {
        self.signins.closed(&ws.id);
        // Before its tabs close, which would be kept as a space with none.
        self.delete_space(ws);
        self.grants
            .write()
            .await
            .retain(|_, g| !matches!(g, Grant::Workspace(w, _) if Arc::ptr_eq(w, ws)));
        // Its color is free now, and kept a while for its key's next session.
        if let Some(key) = ws.session.key() {
            lock(&self.recent_colors).freed(key, ws.session.identity().color);
        }
        let context = {
            let mut b = ws.binding.lock().await;
            b.forwarder = None;
            // A sleeping session's saved cookies and storage go with it.
            b.asleep = None;
            b.context.take().map(|(_, c)| c)
        };
        let context = context.or_else(|| ws.hosted.clone().map(|h| Arc::new(Ctx::Hosted(h))));
        // Tabs close before the hang-up: a hosted tab closes only over its
        // host's connection. Bounded, so a stuck close cannot keep the
        // session's sockets open.
        // New requests are refused once closed; a few passes catch a tab an
        // open already under way added after the first list.
        let close_tabs = async {
            let Some(context) = context.as_ref().filter(|_| !ws.lent) else {
                return;
            };
            for _ in 0..3 {
                match context.list_tabs().await {
                    Ok(tabs) if !tabs.is_empty() => {
                        for (tab, _) in tabs {
                            let _ = context.close_tab(&tab).await;
                        }
                    }
                    _ => break,
                }
            }
        };
        let _ = tokio::time::timeout(sessions::CLOSE_TABS_WITHIN, close_tabs).await;
        drop(context);
        self.end_own_browser(ws).await;
        ws.session.hang_up();
        // Stops the host process, and so Firefox, of a Firefox workspace.
        self.end_host(ws, place);
        // No handoff begins now the session is closed.
        self.forget_store(ws).await;
    }

    /// Ends a closed session's own browser, if it has one, and deletes its
    /// profile once the process is gone: its logins leave the disk with it.
    /// The profile of the person's tabs stays.
    async fn end_own_browser(&self, ws: &WorkspaceEntry<Ctx<DynContext>>) {
        let Some(own) = self.session_browsers.get() else {
            return;
        };
        // A call that starts one now finds the session closed (`slot`).
        let Some(slot) = lock(&self.browsers).get(&ws.id).cloned() else {
            return;
        };
        // Held until the profile is gone, so `close_browsers` waits for it.
        let mut slot = slot.lock().await;
        if let Some(r) = slot.running.take() {
            r.engine.close().await;
        }
        if !ws.person {
            let _ = (own.remove)(&ws.id).await;
        }
        lock(&self.browsers).remove(&ws.id);
    }

    /// Settles every session no agent has been connected to for `after`,
    /// unless it is [held](WorkspaceEntry::held), and ends every `mcp_auto`
    /// session settled for `keep`. Checks every quarter of the shorter,
    /// at least every minute; runs until dropped.
    pub async fn settle_sessions(self: Arc<Self>, after: Duration, keep: Duration) {
        let mut tick = tokio::time::interval(check_period(after.min(keep)));
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        loop {
            tick.tick().await;
            self.settle_once(after, keep).await;
        }
    }

    /// One pass of [`Service::settle_sessions`]. A settled session's tabs
    /// unload; its context, and so its cookies and storage, stays.
    /// Explicit sessions settle but end only by [`Op::EndSession`].
    pub async fn settle_once(&self, after: Duration, keep: Duration) {
        // Not under the grants lock: a slow unload must not hold up token
        // lookups or a session closing.
        self.keep_settled_ms.store(
            u64::try_from(keep.as_millis()).unwrap_or(u64::MAX - 1),
            std::sync::atomic::Ordering::Relaxed,
        );
        let all = workspaces(&*self.grants.read().await);
        for w in all {
            if let Some(settled) = w.session.settled_for() {
                // A person driving a settled session's tab keeps it.
                let expired = settled >= keep && !w.held();
                if w.session.provenance == Provenance::McpAuto && expired {
                    self.begin_end(&w);
                }
                continue;
            }
            let idle = w.session.idle_for().is_some_and(|d| d >= after);
            if !idle || w.held() {
                continue;
            }
            let _settling = w.session.settling.lock().await;
            // Checked again under the lock: a takeover that ran meanwhile
            // holds it.
            if w.held() || !w.session.settle() {
                continue;
            }
            let context = w
                .binding
                .lock()
                .await
                .context
                .as_ref()
                .map(|(_, c)| c.clone());
            // Only tabs no call used for `after`: no agent was connected
            // that long, and a tab an agent that revived the session uses
            // is fresh, so an unload that outlives the bound below (the
            // engine finishes one it started) still leaves it alone.
            // Bounded: requests wait for this lock. Tabs it misses unload
            // with the idle unloader (`tabs.unload_idle_after`).
            if let Some(context) = context {
                let unload = context.unload_idle(after);
                let _ = tokio::time::timeout(sessions::UNLOAD_WITHIN, unload).await;
            }
        }
    }

    /// How long a join request waits for the person (60 s unless set).
    pub fn set_join_timeout(&self, timeout: Duration) {
        *lock(&self.join_timeout) = timeout;
    }

    /// Overrides ten-minute tab code expiry for service integration tests.
    #[doc(hidden)]
    pub fn set_share_code_ttl(&self, ttl: Duration) {
        *lock(&self.share_code_ttl) = ttl;
    }

    /// Revocation already closed the grant synchronously. Forget its digest
    /// even if the request or host connection that ended it is dropped.
    fn forget_tab_tokens(&self, ended: Vec<[u8; 32]>) {
        if !ended.is_empty()
            && let Some(service) = self.me.upgrade()
        {
            tokio::spawn(async move {
                let mut grants = service.grants.write().await;
                for digest in ended {
                    grants.remove(&digest);
                }
            });
        }
    }

    /// Whether a join request is granted with no prompt, whatever
    /// `sessions.auto_allow_join` in the file says.
    pub fn set_auto_allow_join(&self, on: bool) {
        *lock(&self.auto_allow_join) = Some(on);
    }

    fn auto_allow_join(&self) -> bool {
        let fixed = *lock(&self.auto_allow_join);
        fixed.unwrap_or_else(|| pairing::auto_allow_join(&self.files_dir))
    }

    /// How long a "this time" join grant may sit with no connection
    /// holding it (2 minutes unless set), and how long it lasts at most
    /// (24 hours unless set). Set it before issuing grants: timers keep
    /// the limits of their grant's issue.
    pub fn set_this_time_limits(&self, idle: Duration, max: Duration) {
        *lock(&self.this_time) = (idle, max);
    }

    /// Makes the tokens of join grants to `ws` stop working; their pairing
    /// entries are already gone.
    async fn forget_grants(&self, ws: &WorkspaceEntry<Ctx<DynContext>>, digests: &[[u8; 32]]) {
        if digests.is_empty() {
            return;
        }
        // Before the first wait: a caller that hangs up there ends this call.
        ws.events.drop_ended_marks(&ws.pairing);
        let overlays = {
            let mut grants = self.grants.write().await;
            digests
                .iter()
                .filter_map(|digest| grants.remove(digest))
                .filter_map(|grant| match grant {
                    Grant::Workspace(entry, access) => {
                        if let Access::App(id) = &access {
                            app_requests::Broker::revoke(&entry.events, id);
                        }
                        access
                            .overlay_grant()
                            .map(|grant| (entry, grant.to_owned()))
                    }
                    _ => None,
                })
                .collect::<Vec<_>>()
        };
        if !overlays.is_empty() {
            // Once removed from the grant map, cleanup must finish even
            // if the connection that revoked the grant drops mid-call.
            let _ = tokio::spawn(async move {
                for (entry, grant) in overlays {
                    entry.overlays.revoked(&grant).await;
                }
            })
            .await;
        }
        self.end_fill_approvals().await;
    }

    /// Ends the login fill approvals of grants that no longer exist.
    async fn end_fill_approvals(&self) {
        let live: std::collections::HashSet<(String, String)> =
            workspaces(&*self.grants.read().await)
                .iter()
                .flat_map(|w| {
                    let id = w.id.clone();
                    let grants = w.pairing.grants();
                    grants.into_iter().map(move |g| (id.clone(), g.grant))
                })
                .collect();
        self.signins.retain_grants(|workspace, grant| {
            live.contains(&(workspace.to_owned(), grant.to_owned()))
        });
    }

    /// Ends grant `grant` of `ws` once its "this time" runs out; nothing
    /// for a grant of another scope.
    fn end_this_time(&self, ws: Arc<WorkspaceEntry<Ctx<DynContext>>>, grant: String) {
        let (idle, max) = *lock(&self.this_time);
        if ws.pairing.this_time(&grant, idle, max).is_none() {
            return;
        }
        let Some(service) = self.me.upgrade() else {
            return;
        };
        tokio::spawn(async move {
            // Gone (revoked, or the workspace ended) when `None`.
            while let Some((end, mut changed)) = ws.pairing.this_time(&grant, idle, max) {
                // Wall-clock: rechecked at least every 30 s, since timers
                // stop while the Mac sleeps.
                let Ok(left) = end.duration_since(std::time::SystemTime::now()) else {
                    // Rechecked under the pairing lock: a reconnect since
                    // the read above moved the end.
                    if let Some(ended) = ws.pairing.end_if_due(&grant, idle, max) {
                        service.forget_grants(&ws, &[ended]).await;
                        return;
                    }
                    continue;
                };
                tokio::select! {
                    () = tokio::time::sleep(left.min(Duration::from_secs(30))) => {}
                    // A holder came or went: the end moved.
                    _ = changed.changed() => {}
                }
            }
        });
    }

    fn register_profile(&self, conn: u64) -> Result<(profile::Registered<'_>, String), ErrorBody> {
        let registered = self
            .profile
            .register(conn)
            .ok_or_else(|| err(ErrorCode::HostTaken, "the profile already has a host"))?;
        let store = profile::store(&self.files_dir)
            .map_err(|e| err(ErrorCode::Engine, &format!("profile store: {e}")))?;
        Ok((registered, store))
    }

    fn profile_started(&self) {
        if let Some(service) = self.me.upgrade() {
            tokio::spawn(async move { service.forget_deleted(true).await });
        }
    }

    fn profile_answer(&self, op: Op) -> Outcome {
        let answer = match op {
            Op::AnswerSiteSignin {
                request,
                allow,
                scope,
                cookies,
            } => self.signins.answer(request, allow, scope, cookies),
            Op::AnswerLoginFill {
                request,
                allow,
                scope,
                username,
            } => self.signins.answer_login(request, allow, scope, username),
            _ => {
                return Outcome::Err(err(
                    ErrorCode::BadRequest,
                    "a profile host connection takes only answer_site_signin and answer_login_fill",
                ));
            }
        };
        match answer {
            Ok(this_time) => {
                if let Some(approval) = this_time {
                    self.end_this_time_signin(approval);
                }
                Outcome::Ok(Reply::Done)
            }
            Err(e) => Outcome::Err(e),
        }
    }

    /// Serves the registered profile host (#106): site sign-in requests go
    /// out to it as events, and its answers come in as requests. Ends when
    /// it hangs up.
    async fn profile_stream(
        &self,
        mut events: tokio::sync::mpsc::UnboundedReceiver<Event>,
        reader: &mut BufReader<ReadHalf>,
        ahead: &mut Vec<u8>,
        write: &mut WriteHalf,
    ) -> std::io::Result<()> {
        loop {
            while ahead.contains(&b'\n') {
                let Some(msg) = read_message(reader, ahead, MAX_LINE).await? else {
                    return Ok(());
                };
                let (id, op) = match msg {
                    Ok(ClientMessage::Request {
                        id,
                        op,
                        action: None,
                    }) => (id, op),
                    Ok(_) => {
                        let e = "a profile host connection takes only requests, with no action id";
                        return reject(write, ErrorCode::BadRequest, e).await;
                    }
                    Err(e) => {
                        if reply_malformed_request(write, e).await? {
                            continue;
                        }
                        return Ok(());
                    }
                };
                let result = self.profile_answer(op);
                let reply = ServerMessage::Response {
                    id,
                    result,
                    notice: None,
                    identity: None,
                    close_reason: None,
                };
                send(write, &reply).await?;
            }
            if ahead.len() as u64 > MAX_LINE {
                let e = format!("message longer than {MAX_LINE} bytes");
                return reject(write, ErrorCode::BadRequest, e).await;
            }
            tokio::select! {
                event = events.recv() => {
                    let Some(event) = event else { return Ok(()) };
                    send(write, &ServerMessage::Event { event }).await?;
                }
                read = reader.read_buf(ahead) => {
                    if read? == 0 {
                        return Ok(());
                    }
                }
            }
        }
    }

    /// [`Op::FillLogin`] from join grant `grant`: the host binds the
    /// password field, the profile host asks the person unless an approval
    /// covers it and one login is saved, and the host fills the password
    /// it keeps. Two host calls, as one waits up to the join timeout for a
    /// person and a call has a deadline of seconds. The input gate is held
    /// for each call but not while the person decides.
    async fn fill_login(
        &self,
        entry: &Arc<WorkspaceEntry<Ctx<DynContext>>>,
        ws: &Ctx<DynContext>,
        conn: u64,
        grant: &str,
        (tab, client): (TabId, &str),
        r: &str,
    ) -> Result<Reply, Failure> {
        let bound = {
            let _gate = entry.input_gate(conn, client).await?;
            ws.bind_login(&tab, r).await.map_err(fail)?
        };
        let LoginBinding {
            binding,
            site,
            usernames,
            field,
            ..
        } = bound;
        let field = match field {
            clast_browser_engine::LoginField::Password => LoginField::Password,
            clast_browser_engine::LoginField::Username => LoginField::Username,
        };
        if usernames.is_empty() {
            let e = format!("no login is saved for {site} in the profile");
            return Err(err(ErrorCode::NoSavedLogin, &e).into());
        }
        let limits = *lock(&self.this_time);
        let Some((name, project)) = entry.pairing.agent(grant) else {
            return Err(err(ErrorCode::SigninDenied, "the join grant ended").into());
        };
        let asked = self.signins.ask_login(
            &entry.id,
            (grant, &name),
            &site,
            project,
            (usernames, field),
            limits,
        )?;
        let (approval, username) = match asked {
            signin::Asking::Covered(approval, username) => (approval, username),
            signin::Asking::Waiting(waiting) => {
                let timeout = *lock(&self.join_timeout);
                let answer = self.signins.wait(waiting, timeout).await?;
                answer.into_fill()?
            }
        };
        // The person took time: the grant and the approval must still hold
        // when the fill starts, and the host checks the page itself.
        let _gate = entry.input_gate(conn, client).await?;
        let (idle, max) = limits;
        if !entry.pairing.live(grant, idle, max) {
            let e = "the join grant ended before the fill; nothing was filled";
            return Err(err(ErrorCode::ApprovalEnded, e).into());
        }
        if !self.signins.live(&approval, limits) {
            let e = "the approval ended before the fill; nothing was filled";
            return Err(err(ErrorCode::ApprovalEnded, e).into());
        }
        ws.fill_login(&tab, &binding, &username)
            .await
            .map_err(fail)?;
        // A username is no secret; only a password is hidden.
        let value = match field {
            LoginField::Password => "[secret]".to_owned(),
            LoginField::Username => username.clone(),
        };
        Ok(Reply::LoginFilled {
            site,
            username,
            value,
            field,
        })
    }

    /// [`Op::RequestSiteSignin`] from an agent of `ws`: asks the profile
    /// host, then copies what it exports.
    async fn site_signin(
        &self,
        ws: &Arc<WorkspaceEntry<Ctx<DynContext>>>,
        site: String,
        project: Option<String>,
    ) -> Result<Reply, ErrorBody> {
        let limits = *lock(&self.this_time);
        let waiting = self.signins.ask(&ws.id, &site, project, limits)?;
        let timeout = *lock(&self.join_timeout);
        let answer = self.signins.wait(waiting, timeout).await?;
        match answer {
            signin::Answer::Allow {
                approval,
                scope,
                cookies,
                host,
                ..
            } => {
                // Run by the service, not this request: a requester that
                // hangs up mid-copy drops only the wait for its answer.
                let Some(service) = self.me.upgrade() else {
                    return Err(err(ErrorCode::Engine, "the service is stopping"));
                };
                let (ws, (answer, answered)) = (ws.clone(), tokio::sync::oneshot::channel());
                tokio::spawn(async move {
                    let export = signin::Export {
                        site,
                        approval,
                        scope,
                        host,
                        cookies,
                    };
                    let copied = service.copy_signin(&ws, export, &answer).await;
                    let _ = answer.send(copied);
                });
                answered
                    .await
                    .unwrap_or_else(|_| Err(err(ErrorCode::Engine, "the copy stopped")))
            }
            signin::Answer::Fill { .. } => Err(err(ErrorCode::Engine, "a login fill answered it")),
            signin::Answer::Deny => Err(err(
                ErrorCode::SigninDenied,
                "the person denied the site sign-in",
            )),
            signin::Answer::HostGone => Err(err(
                ErrorCode::HostGone,
                "the profile host went away before it answered",
            )),
        }
    }

    /// Writes an export's cookies into the workspace's browser, reads them
    /// back and makes its approval own those confirmed; a cookie of another
    /// site counts as refused. The workspace's ownership lock is held from
    /// the checks before the write to the ownership commit. Nothing is
    /// written once `requester` has gone, or the profile host that
    /// answered, or the approval has ended; a requester gone by the end, or
    /// a failed write or read-back, rolls back what the copy wrote.
    async fn copy_signin<T>(
        &self,
        ws: &Arc<WorkspaceEntry<Ctx<DynContext>>>,
        export: signin::Export,
        requester: &tokio::sync::oneshot::Sender<T>,
    ) -> Result<Reply, ErrorBody> {
        let signin::Export {
            site,
            approval,
            scope,
            host,
            cookies,
        } = export;
        if cookies.is_empty() {
            let e = format!("the profile holds no cookies for {site}; sign in there first");
            return Err(err(ErrorCode::NothingToCopy, &e));
        }
        let (inside, outside): (Vec<_>, Vec<_>) = cookies
            .into_iter()
            .partition(|c| signin::in_site(&c.domain, &site));
        let _active = Active::enter(&self.activity);
        let _call = Counted::enter(&ws.calls);
        let mut owners = ws.cookie_owners.lock().await;
        self.sweep(ws, &mut owners).await;
        self.may_copy(&approval, host, requester)?;
        let (mut copied, mut refused) = (Vec::new(), Vec::new());
        if !inside.is_empty() {
            let context = if let Some(hosted) = &ws.hosted {
                self.rehost_webkit(ws).await?;
                Arc::new(Ctx::Hosted(hosted.clone()))
            } else {
                let browser = self.browser(ws).await?;
                self.context(ws, &browser).await?.0
            };
            // Again once the browser is ready: nothing awaits between this
            // check and the write.
            self.may_copy(&approval, host, requester)?;
            let cookies: Vec<Cookie> = inside.into_iter().map(engine_cookie).collect();
            let written: Vec<CookieKey> = cookies.iter().map(Cookie::key).collect();
            // On disk before the write: a service that dies after it still
            // leaves the next one what to delete.
            self.keep_copied(ws, &owners, &written)?;
            match context.copy_cookies(&cookies).await {
                Ok(copy) if !requester.is_closed() => {
                    for key in &copy.copied {
                        owners.insert(key.clone(), approval.clone());
                    }
                    (copied, refused) = (copy.copied, copy.refused);
                    self.save_copied(ws, &owners);
                }
                // It never reached the app: what is under those keys is the
                // workspace's own.
                Err(e @ (EngineError::HostUnavailable(_) | EngineError::Unsupported(_))) => {
                    self.save_copied(ws, &owners);
                    return Err(error(e));
                }
                outcome => {
                    roll_back(context.as_ref(), &mut owners, &written, &approval).await;
                    self.save_copied(ws, &owners);
                    outcome.map_err(error)?;
                    return Err(err(ErrorCode::SigninDenied, "the requester left"));
                }
            }
        }
        drop(owners);
        refused.extend(outside.into_iter().map(|c| c.name));
        if copied.is_empty() {
            let e = format!(
                "the browser refused every cookie of {site}: {}",
                refused.join(", ")
            );
            return Err(err(ErrorCode::CookiesRefused, &e));
        }
        Ok(Reply::SiteSignin {
            scope,
            copied: copied.len() as u64,
            refused,
        })
    }

    /// Whether a copy may still write: its requester waits, the profile
    /// host that answered is still registered, and its approval is in
    /// force, its deadlines included.
    fn may_copy<T>(
        &self,
        approval: &str,
        host: u64,
        requester: &tokio::sync::oneshot::Sender<T>,
    ) -> Result<(), ErrorBody> {
        if requester.is_closed() {
            return Err(err(ErrorCode::SigninDenied, "the requester left"));
        }
        if !self.signins.host_is(host) {
            let e = "the profile host went away before the copy; nothing was copied";
            return Err(err(ErrorCode::HostGone, e));
        }
        if !self.signins.live(approval, *lock(&self.this_time)) {
            let e = "the approval ended before the copy; nothing was copied";
            return Err(err(ErrorCode::SigninDenied, e));
        }
        Ok(())
    }

    /// Deletes the cookies of ended approvals from `ws`, whatever their
    /// value now: from its browser context, or from its sleep checkpoint
    /// while its browser sleeps. When the delete fails they stay owned, and
    /// the workspace's next copy or approval end tries again. A WebKit
    /// workspace loses an app that fails it, and its next app deletes them
    /// before it opens a tab.
    async fn sweep(
        &self,
        ws: &WorkspaceEntry<Ctx<DynContext>>,
        owners: &mut HashMap<CookieKey, String>,
    ) {
        let limits = *lock(&self.this_time);
        let ended: Vec<CookieKey> = owners
            .iter()
            .filter(|(_, approval)| !self.signins.live(approval, limits))
            .map(|(key, _)| key.clone())
            .collect();
        if ended.is_empty() {
            return;
        }
        if let Some(hosted) = &ws.hosted {
            // Off the owners at once: the context keeps what is still owed.
            let _ = hosted.delete_cookies(&ended).await;
            owners.retain(|key, _| !ended.contains(key));
            self.save_copied(ws, owners);
            return;
        }
        let mut b = ws.binding.lock().await;
        if let (Some(carried), Some(forget)) = (&mut b.asleep, self.forget_cookies.get()) {
            forget(&mut carried.site_data, &ended);
        }
        let deleted = match &b.context {
            Some((generation, context)) if !self.crashed(*generation) => {
                context.delete_cookies(&ended).await.is_ok()
            }
            // A crashed browser, or none, holds none of them.
            _ => true,
        };
        if deleted {
            owners.retain(|key, _| !ended.contains(key));
        }
    }

    /// Ends "this time" site sign-in `approval` once its time runs out, and
    /// removes the cookies its copies own.
    fn end_this_time_signin(&self, approval: String) {
        let Some(service) = self.me.upgrade() else {
            return;
        };
        let limits = *lock(&self.this_time);
        tokio::spawn(async move {
            // Gone (revoked, or its workspace ended) when `None`.
            while let Some((end, mut changed)) = service.signins.this_time(&approval, limits) {
                // Wall-clock: rechecked at least every 30 s, since timers
                // stop while the Mac sleeps.
                let Ok(left) = end.duration_since(std::time::SystemTime::now()) else {
                    // Rechecked under the lock: a connection since moved it.
                    if service.signins.end_if_due(&approval, limits) {
                        service.clean_signins().await;
                        return;
                    }
                    continue;
                };
                tokio::select! {
                    () = tokio::time::sleep(left.min(Duration::from_secs(30))) => {}
                    // A connection came or went: the end moved.
                    _ = changed.changed() => {}
                }
            }
        });
    }

    /// [`Service::clean_signins`] in a task of the service's own, which no
    /// caller's hang-up cancels; it ends with the cleanup.
    fn clean_signins_later(&self) -> Option<tokio::task::JoinHandle<()>> {
        let service = self.me.upgrade()?;
        Some(tokio::spawn(async move { service.clean_signins().await }))
    }

    /// Removes the cookies of ended site sign-in approvals from every
    /// workspace ([`Service::sweep`]).
    async fn clean_signins(&self) {
        let _active = Active::enter(&self.activity);
        let all = workspaces(&*self.grants.read().await);
        for w in all {
            let mut owners = w.cookie_owners.lock().await;
            self.sweep(&w, &mut owners).await;
        }
    }

    /// A new join grant's id and token.
    fn mint_grant(&self) -> pairing::Approval {
        let n = self
            .next_grant
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let token = random_hex();
        pairing::Approval {
            // The count starts over with the service, and a project's own
            // space keeps its journal across that: the rest of the id keeps
            // its agents apart there.
            grant: format!("g{n}-{}", &random_hex()[..8]),
            digest: digest(&token),
            token,
        }
    }

    /// [`Op::IssueGrant`]: the owner lets a feature or app into a workspace no
    /// window answers for (#528).
    async fn issue_grant(
        &self,
        session: &str,
        name: String,
        role: JoinRole,
    ) -> Result<Reply, ErrorBody> {
        if !matches!(role, JoinRole::Feature | JoinRole::App) {
            let e = "the owner issues grants to features and apps only";
            return Err(err(ErrorCode::BadRequest, e));
        }
        pairing::check_label("a join name", &name)?;
        let ws = self.find_session(session).await?;
        if ws.session.is_closed() {
            return Err(err(ErrorCode::UnknownSession, "the workspace has ended"));
        }
        if ws.person {
            let e = "the person's own tabs take no features and apps";
            return Err(forbidden(e));
        }
        // There the person decides, in the window.
        if ws.pairing.advert().is_some() || ws.pairing.is_profile() {
            let e = "a window shows this workspace: the person approves joins there";
            return Err(forbidden(e));
        }
        let approval = self.mint_grant();
        let (grant, token, d) = (
            approval.grant.clone(),
            approval.token.clone(),
            approval.digest,
        );
        let who = pairing::Requester {
            name,
            project: None,
            own_space: false,
            role,
        };
        let mut grants = self.grants.write().await;
        ws.pairing
            .issue(who, spaces::Admission::Approved(None), approval)?;
        let access = if role == JoinRole::App {
            Access::App(grant.clone())
        } else {
            Access::Feature(grant.clone())
        };
        grants.insert(d, Grant::Workspace(ws.clone(), access));
        Ok(Reply::Joined {
            workspace: ws.id.clone(),
            grant,
            token,
        })
    }

    /// Serves a pairing connection's request.
    async fn pair(&self, op: Op) -> Result<Reply, ErrorBody> {
        if let Op::ClaimTab { code } = op {
            return self.claim_tab(&code.0).await;
        }
        let all = workspaces(&*self.grants.read().await);
        match op {
            Op::OpenBrowser => {
                let app = self.app.socket();
                let launcher = self
                    .launcher(app.as_deref())
                    // A registered app that is missing says so itself.
                    .filter(|l| app.is_some() || cfg!(target_os = "macos") && l.app.is_file())
                    .ok_or_else(|| {
                        err(
                            ErrorCode::Unsupported,
                            "this service cannot locate the Mac app",
                        )
                    })?;
                launcher
                    .open()
                    .await
                    .map_err(|e| err(ErrorCode::Engine, &e))?;
                Ok(Reply::Done)
            }
            Op::ListJoinable => {
                let host_connected = all.iter().filter(|w| !w.service_host).any(|w| {
                    w.hosted
                        .as_ref()
                        .is_some_and(|h| h.capabilities().is_some())
                });
                let mut workspaces: Vec<Joinable> = all
                    .iter()
                    .filter(|w| !w.service_host)
                    .filter_map(|w| {
                        let (title, focused_unix_ms) = w.pairing.advert()?;
                        Some(Joinable {
                            workspace: w.id.clone(),
                            title,
                            focused_unix_ms,
                        })
                    })
                    .collect();
                workspaces.sort_by(|a, b| {
                    let recent = b.focused_unix_ms.cmp(&a.focused_unix_ms);
                    recent.then_with(|| a.workspace.cmp(&b.workspace))
                });
                Ok(Reply::Joinable {
                    host_connected,
                    workspaces,
                    own_spaces: true,
                    features: true,
                })
            }
            Op::RequestJoin {
                workspace,
                name,
                project,
                own_space,
                role,
            } => {
                let who = pairing::Requester {
                    name,
                    project,
                    own_space,
                    role,
                };
                if own_space {
                    self.can_open_spaces()?;
                }
                let space = all
                    .iter()
                    .find(|w| w.space.is_some() && w.space == who.project)
                    .cloned();
                let w = all.into_iter().find(|w| w.id == workspace);
                let w = w.ok_or_else(pairing::not_joinable)?;
                let announce = |e| w.events.send(e);
                let auto_allow = self.auto_allow_join();
                if space.is_some_and(|s| s.pairing.always(&who)) {
                    w.pairing.check(&who)?;
                    let how = spaces::Admission::Always;
                    if let Some(joined) = self.join_space(&w, who.clone(), how).await? {
                        return Ok(joined);
                    }
                }
                let approval = self.mint_grant();
                let (grant, token, d) = (
                    approval.grant.clone(),
                    approval.token.clone(),
                    approval.digest,
                );
                // As for an answered request: the token works before the
                // host hears of the join.
                let mut grants = self.grants.write().await;
                let admitted =
                    w.pairing
                        .admit(who.clone(), auto_allow && !own_space, approval, &announce)?;
                if let Some(replaced) = admitted {
                    grants.insert(
                        d,
                        Grant::Workspace(w.clone(), Access::Paired(grant.clone())),
                    );
                    drop(grants);
                    self.forget_grants(&w, &replaced).await;
                    self.end_this_time(w.clone(), grant.clone());
                    return Ok(Reply::Joined {
                        workspace,
                        grant,
                        token,
                    });
                }
                drop(grants);
                if own_space && auto_allow {
                    let how = spaces::Admission::Auto;
                    if let Some(joined) = self.join_space(&w, who.clone(), how).await? {
                        return Ok(joined);
                    }
                }
                let mut waiting = w.pairing.ask(who.clone(), &announce)?;
                let timeout = *lock(&self.join_timeout);
                let answer = match tokio::time::timeout(timeout, &mut waiting.answer).await {
                    Ok(Ok(answer)) => answer,
                    Ok(Err(_)) => pairing::Answer::HostGone,
                    Err(_) if w.pairing.expire(waiting.request, &announce) => {
                        let e = "nobody answered the join request in time";
                        return Err(err(ErrorCode::JoinTimeout, e));
                    }
                    // Answered just as time ran out: that answer stands.
                    Err(_) => waiting
                        .answer
                        .try_recv()
                        .unwrap_or(pairing::Answer::HostGone),
                };
                match answer {
                    pairing::Answer::Allow { grant, token } => Ok(Reply::Joined {
                        workspace,
                        grant,
                        token,
                    }),
                    pairing::Answer::OwnSpace { scope } => {
                        let how = spaces::Admission::Approved(scope);
                        let joined = self.join_space(&w, who, how).await?;
                        joined.ok_or_else(pairing::not_joinable)
                    }
                    pairing::Answer::Deny => {
                        Err(err(ErrorCode::JoinDenied, "the person denied the request"))
                    }
                    pairing::Answer::HostGone => {
                        let e = "the browser window that would answer is gone";
                        Err(err(ErrorCode::HostGone, e))
                    }
                }
            }
            _ => Err(forbidden(
                "a pairing connection may only list joinable workspaces, open a window, ask to join, or claim a tab",
            )),
        }
    }

    async fn claim_tab(&self, code: &str) -> Result<Reply, ErrorBody> {
        let code = digest(code);
        let invalid = || err(ErrorCode::InvalidCode, "invalid tab share code");
        let all = workspaces(&*self.grants.read().await);
        let w = all
            .into_iter()
            .find(|w| !w.session.is_closed() && w.pairing.has_live_share(&code))
            .ok_or_else(invalid)?;
        let mut grants = self.grants.write().await;
        if w.session.is_closed() {
            return Err(invalid());
        }
        let claimed = {
            // Whoever lists the notes sees the grant with its notes or not at
            // all. Announced under the lock, as `NoteSend` does.
            let mut store = lock(&w.notes);
            let mut sent = Vec::new();
            let hand_over = |handover: &notes::Handover| {
                let (before, handed) = store.hand_over(handover);
                sent = handed;
                before
            };
            let claimed = (w.pairing).claim_tab(&code, || self.mint_grant(), hand_over);
            // Not in `hand_over`: it runs under the pairing lock, and a send
            // takes one that is held while others wait for that.
            for note in &sent {
                w.events.send(note_changed(note));
            }
            claimed
        };
        let (share, approval) = claimed.ok_or_else(invalid)?;
        let pairing::Approval {
            grant,
            token,
            digest,
        } = approval;
        let workspace = w.id.clone();
        // The window marks the shared tab with its agent from the claim on,
        // in place of whichever agent acted there before.
        mark_tab(&w, &share.root, &grant, marks::Use::Acted);
        w.events.send(Event::SharesChanged);
        grants.insert(
            digest,
            Grant::Workspace(
                w,
                Access::Tab {
                    grant: grant.clone(),
                    share,
                },
            ),
        );
        Ok(Reply::Joined {
            workspace,
            grant,
            token,
        })
    }

    /// Serves the host-only operations that admit agents; `None` for any
    /// other operation.
    async fn admit(
        &self,
        ws: &Arc<WorkspaceEntry<Ctx<DynContext>>>,
        conn: u64,
        op: &Op,
    ) -> Option<Result<Reply, ErrorBody>> {
        let announce = |e| ws.events.send(e);
        let reply = match op {
            Op::ShareTab { tab, notes } => {
                let tab = canonical_tab(tab);
                let handover = if *notes {
                    lock(&ws.notes).handover(&tab)
                } else {
                    notes::Handover::default()
                };
                let drafts = notes.then_some(handover.drafts);
                let ttl = *lock(&self.share_code_ttl);
                let code = random_hex();
                let _opening = lock(&ws.events.host_opening);
                let tabs = lock(&ws.tabs);
                if !tabs.is_open(&tab) {
                    return Some(Err(error(EngineError::UnknownTab(tab))));
                }
                ws.pairing
                    .share_tab(tabs.share_scope(&tab), handover, digest(&code), ttl)
                    .map(|expires_at| Reply::TabShared {
                        code: SecretValue(code),
                        expires_at,
                        notes: drafts,
                    })
            }
            Op::StopSharing { tab } => {
                self.forget_tab_tokens(ws.pairing.stop_sharing(&canonical_tab(tab)));
                // The window's row loses the agent's mark at once.
                ws.events.shares_ended(&ws.pairing);
                Ok(Reply::Done)
            }
            Op::SetJoinable { title, profile } => {
                if let Some(title) = title
                    && let Err(e) = pairing::check_label("a window title", title)
                {
                    return Some(Err(e));
                }
                let ended = ws
                    .pairing
                    .set_advert(conn, title.clone(), *profile, &announce);
                self.forget_grants(ws, &ended).await;
                Ok(Reply::Done)
            }
            Op::Focused => {
                let now = std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map_or(0, |d| d.as_millis() as u64);
                ws.pairing.focus(now);
                Ok(Reply::Done)
            }
            Op::AnswerJoin {
                request,
                allow: false,
                scope,
                ..
            } => ws
                .pairing
                .answer(*request, None, *scope, None, &announce)
                .map(|_| Reply::Done),
            Op::AnswerJoin {
                request,
                allow: true,
                scope,
                own_space,
                role,
            } => {
                if let Some(asked) = ws.pairing.asked_role(*request)
                    && asked != *role
                {
                    let e = "the answer must name the role the request asked for";
                    return Some(Err(err(ErrorCode::BadRequest, e)));
                }
                if *own_space == Some(true)
                    && let Err(e) = self.can_open_spaces()
                {
                    return Some(Err(e));
                }
                let approval = self.mint_grant();
                let (grant, d) = (approval.grant.clone(), approval.digest);
                // The grant is recorded and its token works before anyone
                // hears of the approval: the requester cannot connect with
                // the token until this lock is released.
                let mut grants = self.grants.write().await;
                match ws
                    .pairing
                    .answer(*request, Some(approval), *scope, *own_space, &announce)
                {
                    Ok(true) => {
                        let access = match ws.pairing.role(&grant) {
                            Some(JoinRole::Feature) => Access::Feature(grant.clone()),
                            _ => Access::Paired(grant.clone()),
                        };
                        grants.insert(d, Grant::Workspace(ws.clone(), access));
                        drop(grants);
                        self.end_this_time(ws.clone(), grant);
                        Ok(Reply::Done)
                    }
                    Ok(false) => Ok(Reply::Done),
                    Err(e) => Err(e),
                }
            }
            Op::ListGrants { .. } => {
                let mut grants = ws.pairing.grants();
                if !ws.service_host {
                    grants.extend(self.space_grants().await);
                }
                Ok(Reply::Grants { grants })
            }
            Op::RevokeGrant { grant, .. } => {
                let mut revoked = ws.events.revoke(&ws.pairing, grant);
                if revoked.is_err() && !ws.service_host {
                    revoked = self.revoke_in_spaces(grant).await;
                }
                match revoked {
                    Ok(ended) => {
                        self.forget_grants(ws, &ended).await;
                        Ok(Reply::Done)
                    }
                    Err(e) => Err(e),
                }
            }
            _ => return None,
        };
        Some(reply)
    }
}

/// Records a request from an agent's connection as its session's last call.
fn validate_holder(holder: &str) -> Result<(), ErrorBody> {
    if holder.trim().is_empty() || holder.len() > claims::MAX_HOLDER {
        return Err(ErrorBody {
            code: ErrorCode::BadRequest,
            message: format!("a holder is a name of 1 to {} bytes", claims::MAX_HOLDER),
        });
    }
    Ok(())
}

const OUTSIDE_TAB_GRANT: &str = "operation is outside this tab grant";

struct TabScope<'a> {
    share: &'a tab_lifecycle::SharedTab,
    tabs: &'a std::sync::Mutex<tab_lifecycle::Tabs>,
    notes: &'a std::sync::Mutex<notes::Notes>,
}

impl TabScope<'_> {
    fn reaches(&self, tab: &str) -> bool {
        lock(self.tabs).within(self.share, tab)
    }

    /// Only what the person sent since the claim, the notes that came with
    /// the code included: a tab shared later tells nothing of earlier ones.
    fn reaches_note(&self, note: &str) -> bool {
        self.reaches_note_in(&lock(self.notes), note)
    }

    fn reaches_note_in(&self, store: &notes::Notes, note: &str) -> bool {
        store
            .sent_on(note, self.share.notes_after)
            .is_some_and(|tab| self.reaches(tab))
    }

    fn allows(&self, op: &Op, tab: Option<&str>) -> bool {
        match op {
            // The listing is cut to the grant's tabs.
            Op::ListTabs
            | Op::NoteList { .. }
            | Op::Subscribe
            | Op::UploadStart { .. }
            | Op::UploadChunk { .. }
            | Op::UploadDiscard { .. } => true,
            Op::TabInfo { .. }
            | Op::CloseTab { .. }
            | Op::Navigate { .. }
            | Op::SetViewport { .. }
            | Op::EmulateMedia { .. }
            | Op::EmulateDevice { .. }
            | Op::Back { .. }
            | Op::Forward { .. }
            | Op::Reload { .. }
            | Op::Stop { .. }
            | Op::Snapshot { .. }
            | Op::PickedAnchor { .. }
            | Op::LookupAnchor { .. }
            | Op::Inspect { .. }
            | Op::CheckAccessibility { .. }
            | Op::Click { .. }
            | Op::Type { .. }
            | Op::Press { .. }
            | Op::Fill { .. }
            | Op::SelectOption { .. }
            | Op::Paste { .. }
            | Op::Upload { .. }
            | Op::Pointer { .. }
            | Op::AnswerDialog { .. }
            | Op::KeyDown { .. }
            | Op::KeyUp { .. }
            | Op::Screenshot { .. }
            | Op::NoteClaim { .. }
            | Op::NoteRelease { .. } => tab.is_some_and(|tab| self.reaches(tab)),
            Op::NoteAck { note }
            | Op::NoteAckAt { note, .. }
            | Op::NoteAnswer { note, .. }
            | Op::NoteAnswerAt { note, .. }
            | Op::NoteImage { note, .. }
            | Op::NotePickImage { note, .. }
            | Op::NoteRoundImage { note, .. } => self.reaches_note(note),
            _ => false,
        }
    }
}

struct EventView<'a> {
    host: bool,
    /// The person's window, or an app of theirs.
    person: bool,
    tab: Option<TabScope<'a>>,
}

impl EventView<'_> {
    fn filter(
        &self,
        Recorded {
            mut event, group, ..
        }: Recorded,
    ) -> Option<Event> {
        if event == Event::SharesChanged {
            return self.person.then_some(event);
        }
        if let Event::NoteGroupChanged { tab } = &event {
            let visible = if self.person {
                true
            } else if let Some(scope) = &self.tab {
                if !scope.reaches(tab) {
                    return None;
                }
                let store = lock(scope.notes);
                let notes_after = scope.share.notes_after;
                let current = store.sent_ids_on(tab, notes_after);
                group?.affects(|id, sent| sent.reaches(notes_after) && current.contains(id))
            } else {
                group?.affects(|_, _| true)
            };
            return visible.then_some(event);
        }
        if let Some(scope) = &self.tab {
            let tab = match &mut event {
                Event::NoteChanged { note, .. } => {
                    return scope.reaches_note(note).then_some(event);
                }
                Event::TabOpened { tab, identity } => {
                    *identity = None;
                    tab
                }
                Event::Lagged { missed } => {
                    *missed = None;
                    return Some(event);
                }
                Event::TabClosed { tab }
                | Event::NavigationStarted { tab, .. }
                | Event::NavigationCommitted { tab, .. }
                | Event::NavigationFailed { tab, .. }
                | Event::UrlChanged { tab, .. }
                | Event::TitleChanged { tab, .. }
                | Event::LoadState { tab, .. }
                | Event::TakenOver { tab }
                | Event::HandedBack { tab, .. }
                | Event::DialogOpened { tab, .. }
                | Event::DialogClosed { tab }
                | Event::PopupRefused { tab }
                | Event::FileActivity { tab, .. }
                | Event::Notice {
                    notice: Notice::Reloaded { tab, .. },
                } => tab,
                _ => return None,
            };
            if !scope.reaches(tab) {
                return None;
            }
        } else if !self.host
            && matches!(
                event,
                Event::JoinRequested { .. }
                    | Event::JoinEnded { .. }
                    | Event::Joined { .. }
                    | Event::PairedTabOpened { .. }
                    | Event::TabAgent { .. }
            )
        {
            return None;
        }
        Some(event)
    }

    fn lagged(&self, missed: u64) -> Event {
        Event::Lagged {
            missed: self.tab.is_none().then_some(missed),
        }
    }
}

fn claim_events(
    claims: &claims::Claims,
    conn: u64,
    view: &EventView,
    record: Recorded,
) -> Vec<Event> {
    let closed = |tabs: Vec<String>| tabs.into_iter().map(|tab| Event::TabClosed { tab });
    match &record.event {
        Event::NoteChanged { tab: Some(tab), .. } | Event::NoteGroupChanged { tab, .. }
            if claims.holds(conn, tab) =>
        {
            view.filter(record).into_iter().collect()
        }
        Event::TabClosed { tab } if claims.take_closed(conn, tab) => vec![record.event],
        Event::BrowserExited { .. } => closed(
            record
                .exit
                .map_or_else(Vec::new, |n| claims.take_exit(conn, n)),
        )
        .collect(),
        Event::Lagged { .. } => view
            .filter(record)
            .into_iter()
            .chain(closed(claims.take_all(conn)))
            .collect(),
        _ => Vec::new(),
    }
}

fn agent_called<C>(grant: &Grant<C>) {
    if let Grant::Workspace(w, Access::Agent | Access::Resumed | Access::Paired(_)) = grant {
        w.session.called();
    }
}

/// Says of each listed tab whether its page crashed. One closed meanwhile
/// has no page that could have.
async fn mark_state(context: &impl Context, tabs: &mut [TabEntry]) {
    for entry in tabs {
        let tab = TabId(entry.tab.clone());
        entry.crashed = context.crashed(&tab).await.unwrap_or(false);
        entry.opened_behind = context.opened_behind(&tab).await.unwrap_or(false);
    }
}

/// One session's tabs as [`Op::Stats`] reports them. A sleeping
/// workspace's tabs are all unloaded, and a hosted one answers what its
/// app can.
async fn session_stats<C: Context>(w: &WorkspaceEntry<Ctx<C>>) -> SessionStats {
    let (tabs, epoch) = if let Some(h) = &w.hosted {
        (h.tab_stats().await.ok(), 0)
    } else {
        let b = w.binding.lock().await;
        let epoch = b.epoch;
        match b.context.as_ref().map(|(_, c)| c.clone()) {
            Some(c) => {
                drop(b);
                (c.tab_stats().await.ok(), epoch)
            }
            None => {
                let unloaded = clast_browser_engine::TabStats {
                    loaded: false,
                    js_heap_used_bytes: None,
                    js_heap_total_bytes: None,
                };
                let asleep = b.asleep.iter().flat_map(|c| &c.tabs);
                (
                    Some(asleep.map(|(t, ..)| (t.clone(), unloaded)).collect()),
                    epoch,
                )
            }
        }
    };
    let tabs: Option<Vec<_>> = tabs.map(|tabs| {
        tabs.into_iter()
            .map(|(tab, s)| TabStats {
                process_cost_unavailable: Some(
                    if s.loaded {
                        "No exclusive renderer mapping. Tabs can share a process."
                    } else {
                        "Unloaded tab has no live page."
                    }
                    .into(),
                ),
                tab: client_tab(tab.0, epoch),
                loaded: s.loaded,
                js_heap_used_bytes: s.js_heap_used_bytes,
                js_heap_total_bytes: s.js_heap_total_bytes,
            })
            .collect()
    });
    SessionStats {
        process_ids: Vec::new(),
        id: w.id.clone(),
        // Unknown when a loaded tab's heap could not be read.
        js_heap_used_bytes: tabs.as_ref().and_then(|t| {
            let loaded = t.iter().filter(|t| t.loaded);
            loaded.map(|t| t.js_heap_used_bytes).sum()
        }),
        tabs,
    }
}

/// Completes when `watch` turns true; never without one.
async fn flagged(watch: Option<tokio::sync::watch::Receiver<bool>>) {
    match watch {
        Some(mut watch) => {
            let _ = watch.wait_for(|v| *v).await;
        }
        None => std::future::pending().await,
    }
}

/// The next message: from the bytes already read `ahead` first, then from
/// `reader`; whatever follows it stays in `ahead`. `None` at end of
/// stream; `Some(Err)` for a line that is not a message.
/// Sends `message` while still reading the client, so one that stops
/// reading and hangs up cannot hold the write, and the claims it holds,
/// forever. Bytes it sends meanwhile are kept, up to [`MAX_LINE`]. False
/// when the client is gone or sent more than that: the connection ends.
async fn send_watching(
    write: &mut WriteHalf,
    reader: &mut BufReader<ReadHalf>,
    ahead: &mut Vec<u8>,
    message: &ServerMessage,
) -> std::io::Result<bool> {
    let sending = send(write, message);
    tokio::pin!(sending);
    loop {
        tokio::select! {
            sent = &mut sending => {
                sent?;
                return Ok(true);
            }
            read = reader.read_buf(ahead) => match read {
                Ok(0) | Err(_) => return Ok(false),
                Ok(_) if ahead.len() as u64 > MAX_LINE => return Ok(false),
                Ok(_) => {}
            },
        }
    }
}

async fn read_message(
    reader: &mut BufReader<ReadHalf>,
    ahead: &mut Vec<u8>,
    max: u64,
) -> std::io::Result<Option<Result<ClientMessage, MalformedMessage>>> {
    let mut line = std::mem::take(ahead);
    match line.iter().position(|&b| b == b'\n') {
        Some(end) => *ahead = line.split_off(end + 1),
        None => {
            let room = max.saturating_sub(line.len() as u64);
            (&mut *reader)
                .take(room)
                .read_until(b'\n', &mut line)
                .await?;
        }
    }
    if line.is_empty() {
        return Ok(None);
    }
    if !line.ends_with(b"\n") && line.len() as u64 >= max {
        return Ok(Some(Err(MalformedMessage {
            request_id: None,
            message: format!("message longer than {max} bytes"),
        })));
    }
    Ok(Some(decode_message(&line)))
}

struct MalformedMessage {
    request_id: Option<u64>,
    message: String,
}

fn decode_message<M: serde::de::DeserializeOwned>(line: &[u8]) -> Result<M, MalformedMessage> {
    #[derive(serde::Deserialize)]
    #[serde(tag = "type", rename_all = "snake_case")]
    enum Envelope {
        Request {
            id: u64,
            #[serde(rename = "action")]
            _action: Option<String>,
            #[serde(rename = "op")]
            _op: serde::de::IgnoredAny,
        },
    }

    serde_json::from_slice(line).map_err(|error| {
        let request_id = match serde_json::from_slice(line) {
            Ok(Envelope::Request { id, .. }) => Some(id),
            Err(_) => None,
        };
        MalformedMessage {
            request_id,
            message: format!("malformed message: {error}"),
        }
    })
}

fn malformed_operation() -> ErrorBody {
    err(ErrorCode::BadRequest, "unknown or malformed operation")
}

/// Returns whether the request could be answered without closing the socket.
async fn reply_malformed_request(
    write: &mut WriteHalf,
    malformed: MalformedMessage,
) -> std::io::Result<bool> {
    let Some(id) = malformed.request_id else {
        reject(write, ErrorCode::BadRequest, malformed.message).await?;
        return Ok(false);
    };
    send(
        write,
        &ServerMessage::Response {
            id,
            result: Outcome::Err(malformed_operation()),
            identity: None,
            notice: None,
            close_reason: None,
        },
    )
    .await?;
    Ok(true)
}

/// The first line of `buf`, taken out of it, if it holds a whole one.
/// `scanned` is how much of `buf` is known to hold no newline; it is kept
/// between calls so a long line is scanned once, not after every read.
fn take_line(buf: &mut Vec<u8>, scanned: &mut usize) -> Option<Vec<u8>> {
    let Some(at) = buf[*scanned..].iter().position(|&b| b == b'\n') else {
        *scanned = buf.len();
        return None;
    };
    let rest = buf.split_off(*scanned + at + 1);
    *scanned = 0;
    Some(std::mem::replace(buf, rest))
}

fn json_line(msg: &ServerMessage) -> std::io::Result<Vec<u8>> {
    let mut line = serde_json::to_vec(msg).map_err(std::io::Error::other)?;
    line.push(b'\n');
    Ok(line)
}

async fn send(write: &mut WriteHalf, msg: &ServerMessage) -> std::io::Result<()> {
    write.write_all(&json_line(msg)?).await
}

/// How long the start of a watch tries again for its first frame while the
/// engine has none of the tab's page, and the wait before the second try, which
/// doubles up to a limit.
const FIRST_FRAME_WITHIN: Duration = Duration::from_secs(5);
const FIRST_FRAME_RETRY: Duration = Duration::from_millis(20);
const FIRST_FRAME_RETRY_MAX: Duration = Duration::from_millis(320);

/// Frames a second of a watch when `view.watch_fps` cannot be read.
const WATCH_FPS: usize = 5;

/// How long a watch relies on the engine's word that the page looks the same
/// ([`Context::changes`]) before it takes a screenshot anyway.
const WATCH_RECHECK: Duration = Duration::from_secs(2);

/// Frames a second of a driven tab's watch when `view.drive_fps` cannot be
/// read.
const DRIVE_FPS: usize = 60;

async fn await_clip<T>(
    picking: bool,
    capture: impl Future<Output = T>,
    disconnected: impl Future,
) -> Option<T> {
    // A disconnected picker can stop immediately. A screenshot already
    // sent to Chromium must keep the capture lock until the compositor
    // has restored the viewport.
    if !picking {
        return Some(capture.await);
    }
    tokio::select! {
        result = capture => Some(result),
        _ = disconnected => None,
    }
}

struct ClipSession {
    events: Arc<Stream>,
    conn: u64,
}

impl Drop for ClipSession {
    fn drop(&mut self) {
        self.events.tab_secrets.end_clip(self.conn);
    }
}

/// A watch of one tab ([`Op::Watch`]): its session counts as held
/// while this lives.
struct Watching<C> {
    entry: Arc<WorkspaceEntry<C>>,
    tab: String,
    /// The frame taken when the watch started, until the stream sends it.
    first: Option<WatchFrame>,
}

/// One viewport image shared by capture, the latest slot and the writer.
#[derive(Clone)]
struct WatchFrame {
    image: WatchImage,
    revision: u64,
    format: FrameFormat,
    css_size: Option<[f64; 2]>,
    /// The tab's address.
    url: Option<String>,
}

#[derive(Clone, PartialEq)]
enum WatchImage {
    Encoded(Arc<String>),
    Raw(Arc<Vec<u8>>),
}

impl WatchImage {
    fn base64(self) -> String {
        match self {
            Self::Encoded(encoded) => Arc::unwrap_or_clone(encoded),
            Self::Raw(bytes) => base64::engine::general_purpose::STANDARD.encode(&*bytes),
        }
    }

    fn bytes(self) -> std::io::Result<Arc<Vec<u8>>> {
        match self {
            Self::Encoded(encoded) => base64::engine::general_purpose::STANDARD
                .decode(encoded.as_bytes())
                .map(Arc::new)
                .map_err(std::io::Error::other),
            Self::Raw(bytes) => Ok(bytes),
        }
    }
}

impl WatchFrame {
    fn streamed(frame: clast_browser_engine::StreamFrame, url: Option<String>) -> Self {
        Self {
            image: WatchImage::Raw(Arc::new(frame.jpeg)),
            revision: frame.revision,
            format: FrameFormat::Jpeg,
            css_size: Some(frame.css_size),
            url,
        }
    }
}

/// The watched tab in its session's current context, unless the context or
/// the tab is gone.
async fn watched_tab<C: Context>(watching: &Watching<Ctx<C>>) -> Option<(Arc<Ctx<C>>, TabId)> {
    live_tab(&watching.entry, &canonical_tab(&watching.tab)).await
}

/// Which page the watched tab has now, if the engine can tell soon: a page that
/// is stuck can keep it waiting.
async fn page_revision<C: Context>(watching: &Watching<Ctx<C>>) -> Option<u64> {
    let (ws, tab) = watched_tab(watching).await?;
    let info = tokio::time::timeout(FIRST_FRAME_RETRY_MAX, ws.tab_info(&tab)).await;
    Some(info.ok()?.ok()?.revision)
}

impl<C> Drop for Watching<C> {
    fn drop(&mut self) {
        self.entry.watchers.fetch_sub(1, Ordering::Relaxed);
    }
}

/// Whether a failed capture ends a watch: the tab, its browser or its session
/// is gone. Anything else (a page between documents, a dialog, a slow engine,
/// an app that can host the tab again) only skips that frame.
fn ends_watch(code: ErrorCode) -> bool {
    matches!(
        code,
        ErrorCode::UnknownTab
            | ErrorCode::TabClosed
            | ErrorCode::HostGone
            | ErrorCode::UnknownSession
            | ErrorCode::Unauthorized
    )
}

/// The connections to the service.
#[derive(Default)]
struct Clients {
    open: std::sync::atomic::AtomicUsize,
    /// With the closed ones.
    ever: std::sync::atomic::AtomicUsize,
}

/// Counts one open connection while it lives.
struct Connected(Arc<Clients>);

impl Connected {
    fn count(clients: &Arc<Clients>) -> Self {
        clients
            .ever
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        clients
            .open
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        Self(clients.clone())
    }
}

impl Drop for Connected {
    fn drop(&mut self) {
        self.0
            .open
            .fetch_sub(1, std::sync::atomic::Ordering::Relaxed);
    }
}

async fn reject(
    write: &mut WriteHalf,
    code: ErrorCode,
    message: impl Into<String>,
) -> std::io::Result<()> {
    let error = ErrorBody {
        code,
        message: message.into(),
    };
    send(write, &ServerMessage::Rejected { error }).await?;
    write.shutdown().await
}

/// Gives `conn` the lease on the engine tab `tab` ([`Op::Takeover`], and
/// the first input of an [`Op::Drive`]). Calls running in the tab finish
/// first, a drag stops after its event in flight, and the agent's keys go
/// up before the lease starts. Taking a tab again is a no-op.
async fn take_tab<C: Context>(
    entry: &WorkspaceEntry<C>,
    ws: &Arc<C>,
    epoch: u32,
    conn: u64,
    tab: String,
    access: &Access,
) -> Result<(), Failure> {
    ws.tab_info(&TabId(tab.clone())).await.map_err(fail)?;
    let client = client_tab(tab.clone(), epoch);
    // The person's lease starts after the agent's keys are up, and no key
    // press claims before it: the gate is held from the release to the
    // lease.
    // A selection in flight finishes first; none starts until the lease is
    // in place.
    let _taking_over = entry.taking_over.read().await;
    // A drag stops after its event in flight instead of holding the gate
    // for the rest of its path. A lease holder's own drag runs on: retaking
    // is a no-op, another's is refused.
    let _stopping = entry
        .leases
        .holder(&client)
        .is_none()
        .then(|| entry.holds.gestures.stop(&client));
    let gate = entry.holds.gate(&client);
    let _gate = gate.lock().await;
    // Another person's lease refuses this before anything of its holder's
    // is touched.
    entry.leases.check(conn, &client)?;
    // Taking a tab again is a no-op: the holder's own keys stay.
    if entry.leases.holder(&client) == Some(conn) {
        return Ok(());
    }
    let raw = TabId(tab);
    // A script whose client cancelled it or went away is still being stopped,
    // which can end the tab's page.
    ws.wait_page_script_idle(&raw).await.map_err(fail)?;
    release_locked(entry, Some((ws, raw.clone())), &client, holds::Only::Any).await;
    // Free records of tabs that are gone (closed by the page, or in an
    // earlier browser) go, so they never pile up.
    let listed = entry.leases.latest();
    let open: HashSet<String> = ws
        .list_tabs()
        .await
        .map_err(fail)?
        .into_iter()
        .map(|(t, _)| client_tab(t.0, epoch))
        .collect();
    entry.leases.prune(listed, |t| open.contains(t));
    if !open.contains(&client) {
        return Err(fail(EngineError::UnknownTab(client.clone())));
    }
    let taken = Event::TakenOver {
        tab: client.clone(),
    };
    entry.leases.take(conn, &client, || {
        if let Access::App(grant) = access {
            entry
                .events
                .history
                .app_took_over(&client, &entry.id, grant);
        }
        entry.events.send(taken);
    })?;
    let events = &entry.events;
    let taken_over = clast_browser_protocol::HumanRequestEnd::TakenOver;
    events.human.end(&client, taken_over, |e| events.send(e));
    // Held from here on, so no freeze pass freezes it again.
    let _ = ws.wake(&raw).await;
    Ok(())
}

/// The error `e` of a call on `tab`, or that the tab closed meanwhile: what the
/// engine says of a page that goes away does not tell that from a fault.
async fn cut_short<C: Context>(ws: &C, tab: &TabId, epoch: u32, e: ErrorBody) -> ErrorBody {
    let can_be = matches!(
        e.code,
        ErrorCode::UnknownTab
            | ErrorCode::Engine
            | ErrorCode::Timeout
            | ErrorCode::StaleRef
            | ErrorCode::Interrupted
            | ErrorCode::NotInteractable
            | ErrorCode::NavigationFailed
    );
    if !can_be {
        return e;
    }
    match ws.still_open(tab).await {
        Err(EngineError::UnknownTab(_)) => {
            error(EngineError::UnknownTab(client_tab(tab.0.clone(), epoch)))
        }
        // Refused while a close was under way, which then failed.
        Ok(()) if e.code == ErrorCode::UnknownTab => err(
            ErrorCode::Busy,
            "the tab was closing and is still open; try again",
        ),
        _ => e,
    }
}

/// Ends the lease on `client`: the tab's refs go stale first, so no client
/// that hears [`Event::HandedBack`] can still act on a ref from before.
/// `live` is the tab in the workspace's current context, if it is there.
/// When its refs could not be forgotten, the lease stays and the error is
/// returned; a disconnected holder cannot retry, so its lease ends anyway.
async fn hand_back<C: Context>(
    entry: &WorkspaceEntry<C>,
    live: Option<(&Arc<C>, TabId)>,
    client: String,
    disconnected: bool,
    // The holder and lease generation the caller cleaned up for: a later
    // holder's lease is not this call's to end.
    owner: Option<(u64, lease::Mark)>,
) -> Result<(), ErrorBody> {
    if let Some((ws, tab)) = live {
        match ws.forget_refs(&tab).await {
            // A tab that is gone has no refs left.
            Ok(()) | Err(EngineError::UnknownTab(_) | EngineError::Crashed(_)) => {}
            Err(e) if !disconnected => return Err(error(e)),
            Err(_) => {}
        }
    }
    let back = Event::HandedBack {
        tab: client.clone(),
        disconnected,
    };
    match owner {
        Some((conn, held)) => {
            entry
                .leases
                .release_held(&client, conn, held, || entry.events.send(back));
        }
        None => entry.leases.release(&client, || entry.events.send(back)),
    }
    Ok(())
}

/// Why an input that still waited to take its tab ends.
fn replaced() -> ErrorBody {
    err(
        ErrorCode::Interrupted,
        "another tab was taken before this one",
    )
}

/// Whether a drive input only continues what a driver has going: it never
/// takes a tab.
fn continues(input: &clast_browser_engine::DriveInput) -> bool {
    use clast_browser_engine::DriveInput as D;
    matches!(
        input,
        D::Move { .. }
            | D::Up { .. }
            | D::Wheel(..)
            | D::Scale(_)
            | D::Stop
            | D::Choose { .. }
            | D::Color { .. }
    )
}

/// Clears each part of the record once its cleanup lands. Leave any work
/// still owed if a command fails, which it returns, or there is no time to
/// start the next one.
async fn settle<C: Context>(
    ws: &C,
    id: &TabId,
    open: &mut Open,
    deadline: Option<tokio::time::Instant>,
) -> Result<(), EngineError> {
    use clast_browser_engine::DriveInput as D;
    let gone = |e: &EngineError| matches!(e, EngineError::UnknownTab(_) | EngineError::Crashed(_));
    let time_left = || deadline.is_none_or(|end| tokio::time::Instant::now() < end);
    if open.composing && time_left() {
        match ws
            .undo(
                id,
                &D::Compose {
                    text: String::new(),
                    selection: None,
                },
            )
            .await
        {
            // A page that crashed holds nothing: the engine forgets it too.
            Ok(_) | Err(EngineError::DialogOpened(_) | EngineError::PageCrashed) => {
                open.composing = false;
            }
            Err(e) if gone(&e) => {
                *open = Open::default();
                return Ok(());
            }
            Err(e) => return Err(e),
        }
    }
    if let Some(at) = open.pressed
        && time_left()
    {
        if at != RELEASE_AT {
            let away = D::Move {
                at: RELEASE_AT,
                pressed: true,
            };
            match ws.undo(id, &away).await {
                Ok(_) | Err(EngineError::DialogOpened(_) | EngineError::PageCrashed) => {
                    open.pressed = Some(RELEASE_AT);
                }
                Err(e) if gone(&e) => {
                    *open = Open::default();
                    return Ok(());
                }
                Err(e) => return Err(e),
            }
        }
        if !time_left() {
            return Ok(());
        }
        let up = D::Up {
            at: RELEASE_AT,
            count: 0,
        };
        match ws.undo(id, &up).await {
            Ok(_) | Err(EngineError::DialogOpened(_) | EngineError::PageCrashed) => {
                open.pressed = None;
            }
            Err(e) if gone(&e) => {
                *open = Open::default();
                return Ok(());
            }
            Err(e) => return Err(e),
        }
    }
    if open.scaled && time_left() {
        match ws.undo(id, &D::Scale(1.0)).await {
            Ok(_) => open.scaled = false,
            Err(e) if gone(&e) => *open = Open::default(),
            Err(e) => return Err(e),
        }
    }
    Ok(())
}

/// Releases the keys held in `client`'s tab and drops its hold, when `only`
/// still names it: in the engine first, so nothing else sends input while a
/// key is still down. `live` is the tab in the workspace's current context,
/// if it is there. The caller holds the tab's gate.
async fn release_locked<C: Context>(
    entry: &WorkspaceEntry<C>,
    live: Option<(&Arc<C>, TabId)>,
    client: &str,
    only: holds::Only,
) {
    if !entry.holds.matches(client, only) {
        return;
    }
    if let Some((ws, tab)) = live {
        // A tab that is gone has no key held, and a failure leaves the
        // engine's own record to the next release.
        let _ = ws.release_keys(&tab).await;
    }
    entry.holds.remove(client);
}

/// Longest a cancel waits for its pick's end event before it disarms the
/// tab itself (the event may have been lost to a lag).
const PICK_END_WAIT: Duration = Duration::from_secs(2);

/// Cancels the pick on `tab` and disarms it, under the tab's gate. A pick
/// that ran sends an end event the forwarder disarms on; this waits for it,
/// so a pick started after this returns is never disarmed by that late
/// event.
async fn cancel_pick<C: Context>(
    entry: &WorkspaceEntry<C>,
    ws: &C,
    tab: &TabId,
    client: &str,
) -> clast_browser_engine::Result<()> {
    let pickers = &entry.events.pickers;
    let Some((id, started)) = pickers.arm_of(client) else {
        return ws.pick_cancel(tab).await;
    };
    // A start dropped midway may have left a pick in the engine, unmarked.
    let ran = started || !matches!(ws.picking(tab).await, Ok(false));
    ws.pick_cancel(tab).await?;
    if ran {
        let deadline = tokio::time::Instant::now() + PICK_END_WAIT;
        while pickers.arm_of(client).is_some_and(|(a, _)| a == id)
            && tokio::time::Instant::now() < deadline
        {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    }
    pickers.disarm_if(client, id);
    Ok(())
}

/// The dialog open in the tab, if its engine says so. An engine without
/// dialogs, or a tab it does not know, has none.
async fn open_dialog<C: Context>(ws: &C, tab: &str) -> Option<clast_browser_engine::Dialog> {
    ws.dialog(&TabId(tab.to_owned())).await.ok().flatten()
}

/// The tab in the workspace's current context, if it is there.
async fn live_tab<C: Context>(
    entry: &WorkspaceEntry<Ctx<C>>,
    client: &str,
) -> Option<(Arc<Ctx<C>>, TabId)> {
    if let Some(hosted) = &entry.hosted {
        let id = engine_tab(client, 0)?;
        return Some((Arc::new(Ctx::Hosted(hosted.clone())), TabId(id)));
    }
    let (context, epoch) = {
        let binding = entry.binding.lock().await;
        (binding.context.clone(), binding.epoch)
    };
    let ((_, ws), id) = context.zip(engine_tab(client, epoch))?;
    Some((ws, TabId(id)))
}

/// [`release_locked`] for a tab in the workspace's current context, behind
/// any input still on its way to the engine.
async fn release_hold<C: Context>(
    entry: &Arc<WorkspaceEntry<Ctx<C>>>,
    client: &str,
    only: holds::Only,
) {
    let _gate = entry.holds.gate(client).lock_owned().await;
    let live = live_tab(entry, client).await;
    let live = live.as_ref().map(|(ws, tab)| (ws, tab.clone()));
    release_locked(entry, live, client, only).await;
}

/// Deletes the cookies a copy wrote under `keys` that no approval owns. One
/// that cannot be deleted goes to `approval`, whose end removes it.
async fn roll_back<C: Context>(
    context: &C,
    owners: &mut HashMap<CookieKey, String>,
    keys: &[CookieKey],
    approval: &str,
) {
    let unowned: Vec<CookieKey> = keys
        .iter()
        .filter(|key| !owners.contains_key(*key))
        .cloned()
        .collect();
    if !unowned.is_empty() && context.delete_cookies(&unowned).await.is_err() {
        for key in unowned {
            owners.insert(key, approval.to_owned());
        }
    }
}

/// A profile cookie as the engine writes it, its domain lowercase as every
/// browser keeps it, so the keys a copy owns or takes back are the stored
/// ones.
fn engine_cookie(c: clast_browser_protocol::SiteCookie) -> Cookie {
    use clast_browser_engine::SameSite;
    use clast_browser_protocol::CookieSameSite;
    Cookie {
        name: c.name,
        value: c.value,
        domain: c.domain.to_ascii_lowercase(),
        path: c.path,
        expires: c.expires,
        secure: c.secure,
        http_only: c.http_only,
        same_site: c.same_site.map(|s| match s {
            CookieSameSite::Strict => SameSite::Strict,
            CookieSameSite::Lax => SameSite::Lax,
            CookieSameSite::None => SameSite::None,
        }),
    }
}

fn forbidden(message: &str) -> ErrorBody {
    err(ErrorCode::Forbidden, message)
}

fn err(code: ErrorCode, message: &str) -> ErrorBody {
    ErrorBody {
        code,
        message: message.into(),
    }
}

/// A client's gesture for the engine, or why it is malformed.
pub(crate) fn pointer(gesture: &Gesture) -> Result<Pointer, ErrorBody> {
    gesture.check().map_err(|message| ErrorBody {
        code: ErrorCode::BadRequest,
        message,
    })?;
    Ok(match gesture {
        Gesture::Click { x, y } => Pointer::Click([*x, *y]),
        Gesture::Hover { x, y } => Pointer::Hover([*x, *y]),
        Gesture::Drag { path } => Pointer::Drag(path.clone()),
        Gesture::Wheel {
            x,
            y,
            delta_x,
            delta_y,
        } => Pointer::Wheel([*x, *y], [*delta_x, *delta_y]),
        Gesture::ScrollIntoView {} => Pointer::ScrollIntoView,
        Gesture::Down { x, y } => Pointer::Down([*x, *y]),
        Gesture::Move { x, y } => Pointer::Move([*x, *y]),
        Gesture::Up { x, y } => Pointer::Up([*x, *y]),
    })
}

fn engine_press(press: Press) -> clast_browser_engine::Press {
    clast_browser_engine::Press {
        middle: press.middle,
        platform: press.platform,
        shift: press.shift,
        key: press.key,
    }
}

/// A person's drive input for the engine, or why it is malformed.
fn drive_input(input: &DriveInput) -> Result<clast_browser_engine::DriveInput, ErrorBody> {
    use clast_browser_engine::DriveInput as D;
    input.check().map_err(|message| ErrorBody {
        code: ErrorCode::BadRequest,
        message,
    })?;
    Ok(match input {
        DriveInput::Click {
            x,
            y,
            count,
            extend,
        } => D::Click {
            at: [*x, *y],
            count: *count,
            extend: *extend,
        },
        DriveInput::RightClick { x, y } => D::RightClick { at: [*x, *y] },
        DriveInput::Wheel {
            x,
            y,
            delta_x,
            delta_y,
        } => D::Wheel([*x, *y], [*delta_x, *delta_y]),
        DriveInput::Down { x, y, count } => D::Down {
            at: [*x, *y],
            count: *count,
        },
        DriveInput::Move { x, y, pressed } => D::Move {
            at: [*x, *y],
            pressed: *pressed,
        },
        DriveInput::Up { x, y, count } => D::Up {
            at: [*x, *y],
            count: *count,
        },
        DriveInput::Scale { scale } => D::Scale(*scale),
        DriveInput::Text { text } => D::Text(text.clone()),
        DriveInput::Key { key } => D::Key(chord(key)?),
        DriveInput::Compose { text, selection } => D::Compose {
            text: text.clone(),
            selection: selection.map(|range| range.map(|i| i as usize)),
        },
        DriveInput::Paste { text } => D::Paste(text.clone()),
        DriveInput::Copy { cut } => D::Copy { cut: *cut },
        DriveInput::Choose { popup, index } => D::Choose {
            popup: *popup,
            index: *index,
        },
        DriveInput::Color { popup, value } => D::Color {
            popup: *popup,
            value: value.to_ascii_lowercase(),
        },
        DriveInput::Back => D::Back,
        DriveInput::Forward => D::Forward,
        DriveInput::Navigate { url } => D::Navigate(url.clone()),
        DriveInput::Reload => D::Reload,
        DriveInput::Stop => D::Stop,
    })
}

/// The engine's popup as clients see it.
fn client_popup(popup: clast_browser_engine::Popup) -> clast_browser_protocol::Popup {
    use clast_browser_engine::Popup as P;
    use clast_browser_protocol::{Popup, PopupOption};
    let bounds = |b: clast_browser_engine::Bounds| Bounds {
        x: b.x,
        y: b.y,
        width: b.width,
        height: b.height,
    };
    match popup {
        P::Select {
            id,
            bounds: b,
            options,
            selected,
        } => Popup::Select {
            id,
            bounds: bounds(b),
            options: options
                .into_iter()
                .map(|o| PopupOption {
                    index: o.index,
                    label: o.label,
                    value: o.value,
                    disabled: o.disabled,
                    group: o.group,
                })
                .collect(),
            selected,
        },
        P::Color {
            id,
            bounds: b,
            value,
        } => Popup::Color {
            id,
            bounds: bounds(b),
            value,
        },
    }
}

/// Sends `pointer` to the element behind `r` in `tab` (`client` to clients).
/// A drag runs as a gesture that a takeover or pick stops after the event
/// in flight. The caller holds the tab's gate.
pub(crate) async fn point<C: Context>(
    ctx: &C,
    gestures: &holds::Gestures,
    client: &str,
    tab: &TabId,
    r: &str,
    pointer: &Pointer,
    frame: PointFrame,
) -> Result<(), Failure> {
    let call = ctx.pointer(tab, r, pointer, frame);
    if !matches!(pointer, Pointer::Drag(_)) {
        return call.await.map_err(fail);
    }
    match gestures.run(client, call).await {
        Some(done) => done.map_err(fail),
        None => Err(holds::interrupted(client, ctx.input_path()).into()),
    }
}

/// The wire name of an engine's [`Context::input_path`].
fn input_path(name: &str) -> InputPath {
    match name {
        "native" => InputPath::Native,
        "cdp" => InputPath::Cdp,
        _ => InputPath::Unknown,
    }
}

pub(crate) fn point_frame(origin: Origin, unit: Unit) -> PointFrame {
    PointFrame {
        border: origin == Origin::Border,
        frac: unit == Unit::Frac,
        observed: None,
    }
}

/// How [`ElementShot::observation`] spells an engine's observation.
const OBSERVATION_PREFIX: &str = "ob_";

fn observation_id(observation: u64) -> String {
    format!("{OBSERVATION_PREFIX}{observation:016x}")
}

/// The engine's observation a client's `observation` names, or why it
/// names none.
fn observed(id: &str) -> Result<u64, ErrorBody> {
    id.strip_prefix(OBSERVATION_PREFIX)
        .filter(|hex| hex.len() == 16)
        .and_then(|hex| u64::from_str_radix(hex, 16).ok())
        .ok_or_else(|| {
            err(
                ErrorCode::BadRequest,
                &format!("{id:?} is not an observation from an element screenshot"),
            )
        })
}

/// A client's key or chord, or why it names none.
pub(crate) fn chord(key: &str) -> Result<Chord, ErrorBody> {
    key.parse().map_err(|message| ErrorBody {
        code: ErrorCode::BadRequest,
        message,
    })
}

/// A tab, for what replies about it must not show.
struct Shown<'a> {
    entry: &'a WorkspaceEntry<Ctx<DynContext>>,
    ws: &'a Ctx<DynContext>,
    tab: TabId,
    client: String,
    /// `false` for a reader who sees the page as it is.
    hides: bool,
}

impl<'a> Shown<'a> {
    fn new(
        entry: &'a WorkspaceEntry<Ctx<DynContext>>,
        ws: &'a Ctx<DynContext>,
        epoch: u32,
        tab: &str,
        hides: bool,
    ) -> Self {
        Self {
            entry,
            ws,
            tab: TabId(tab.to_owned()),
            client: client_tab(tab.to_owned(), epoch),
            hides,
        }
    }

    /// What to hide in a text the page chose, with the rules of replies about
    /// traffic. All of it once the tab closed: the call still ran, and says so.
    async fn known(&self) -> Option<Arc<secrets::Redactor>> {
        self.hides.then_some(())?;
        match self.ws.typed_passwords(&self.tab).await {
            Ok(passwords) => {
                let secrets = &self.entry.events.tab_secrets;
                secrets.known(&self.client, &passwords)
            }
            Err(_) => Some(secrets::Redactor::everything()),
        }
    }

    /// The error `e` of a call on the tab.
    async fn error(&self, e: ErrorBody) -> ErrorBody {
        if !self.hides {
            return e;
        }
        // First: a close of the tab takes them with it.
        let typed = self.entry.events.tab_secrets.typed(&self.client);
        held::error(self.ws, &self.tab, typed.as_deref(), e).await
    }

    /// Hides it in what the page says.
    async fn texts(&self, texts: &mut [String]) {
        if !self.hides {
            return;
        }
        let known = self.known().await;
        let hidden = held::texts(self.ws, &self.tab, known.as_deref(), texts);
        if hidden.await.is_err() {
            texts.iter_mut().for_each(|t| SECRET_MARK.clone_into(t));
        }
    }

    /// Hides it in a dialog of the tab.
    async fn dialog(&self, dialog: &mut Dialog) {
        if !self.hides {
            return;
        }
        let known = self.known().await;
        let hidden = held::dialog(self.ws, &self.tab, known.as_deref(), dialog);
        if hidden.await.is_err() {
            secrets::Redactor::everything().dialog(dialog);
        }
    }

    /// An address of the tab, with the one [`Op::TabInfo`] would answer.
    async fn address(&self, url: &str) -> (String, String) {
        let mut shown = url.to_owned();
        if self.hides {
            let typed = self.entry.events.tab_secrets.typed(&self.client);
            let hidden = held::address(self.ws, &self.tab, typed.as_deref(), &mut shown);
            if hidden.await.is_err() {
                SECRET_MARK.clone_into(&mut shown);
            }
        }
        (url.to_owned(), shown)
    }
}

/// Hides in a reply what the password fields of its tab, `shown`, held. Each
/// kind of reply is named, so that a new one decides it here first.
async fn hide_held(shown: Option<&Shown<'_>>, reply: &mut Reply) {
    match reply {
        Reply::DialogOpen { dialog } => {
            if let Some(shown) = shown {
                shown.dialog(dialog).await;
            }
        }
        // Hidden where the reply is made: before it is cut to a size or
        // compared, with the values of each tab in it, or as a note keeps it.
        Reply::Trace(_)
        | Reply::Note(_)
        | Reply::Notes { .. }
        | Reply::NotePick(_)
        | Reply::TabInfo { .. }
        | Reply::Tabs { .. }
        | Reply::Snapshot(_)
        | Reply::Filled { .. }
        | Reply::Selected { .. }
        | Reply::Console(_)
        | Reply::Network(_)
        | Reply::NetworkMessages(_)
        | Reply::ResponseBody(_)
        | Reply::RequestDetails(_)
        | Reply::RequestRules(_)
        | Reply::Scripts(_)
        | Reply::PageScript(_)
        | Reply::SiteBrief(_)
        | Reply::Inspected(_)
        | Reply::Workflow(_)
        | Reply::Anchor { .. }
        | Reply::AnchorLookup { .. } => {}
        // As the call that failed answered it, so it is hidden there.
        Reply::Receipt(_) => {}
        // For the person, who sees the page.
        Reply::WatchedDialog { .. }
        | Reply::Copied { .. }
        | Reply::Popup { .. }
        | Reply::JournalList { .. }
        | Reply::JournalShow { .. }
        | Reply::JournalSaved { .. }
        | Reply::History { .. }
        | Reply::Sessions { .. }
        | Reply::Waiting { .. }
        | Reply::DevServers { .. } => {}
        // No text of a page; the origins of a test sign-in are the caller's.
        Reply::Done
        | Reply::TabShared { .. }
        | Reply::WorkspaceCapabilities(_)
        | Reply::ClipTarget { .. }
        | Reply::Profile { .. }
        | Reply::HumanRequest { .. }
        | Reply::Workspace { .. }
        | Reply::Resumed { .. }
        | Reply::Joinable { .. }
        | Reply::Joined { .. }
        | Reply::Grants { .. }
        | Reply::SiteSignin { .. }
        | Reply::LoginFilled { .. }
        | Reply::SiteSignins { .. }
        | Reply::Tab { .. }
        | Reply::Cursor { .. }
        | Reply::UploadStarted { .. }
        | Reply::UploadReceived { .. }
        | Reply::Pointed { .. }
        | Reply::Screenshot { .. }
        | Reply::CertificateHosts(_)
        | Reply::TestSetup(_)
        | Reply::TestSignIn(_)
        | Reply::Downloads { .. }
        | Reply::Accessibility(_)
        | Reply::Recording(_)
        | Reply::Usage(_)
        | Reply::Stats(_)
        | Reply::NoteMarkers(_)
        | Reply::OverlayPlacement(_)
        | Reply::BrowserApp { .. }
        | Reply::Settings { .. } => {}
    }
}

/// Why a call failed, for the one place that tells a dialog it opened from
/// an error: [`Service::executing`].
pub(crate) enum Failure {
    Error(ErrorBody),
    /// The page changed documents before the call sent it any input, so a
    /// workflow step may resolve its element again.
    Moved(ErrorBody),
    /// A dialog was open, so the call did not run.
    Refused(clast_browser_engine::Dialog),
    /// The call opened a dialog, or one opened while it ran.
    Opened(clast_browser_engine::Dialog),
}

impl From<ErrorBody> for Failure {
    fn from(e: ErrorBody) -> Self {
        Failure::Error(e)
    }
}

/// [`error`], keeping the dialog a dialog failure carries.
pub(crate) fn fail(e: EngineError) -> Failure {
    match e {
        EngineError::DialogOpen(dialog) => Failure::Refused(dialog),
        EngineError::DialogOpened(dialog) => Failure::Opened(dialog),
        e @ EngineError::StaleBeforeInput(_) => Failure::Moved(error(e)),
        e => Failure::Error(error(e)),
    }
}

/// A lease's refusal as the engine passes it back; [`error`] restores it.
fn taken(refused: ErrorBody) -> EngineError {
    EngineError::UnderHumanControl(refused.message)
}

pub(crate) fn error(e: EngineError) -> ErrorBody {
    let code = match &e {
        EngineError::UnknownTab(_) => ErrorCode::UnknownTab,
        EngineError::InvalidSelector(_) | EngineError::InvalidAnchor => ErrorCode::BadRequest,
        EngineError::StaleRef(_) | EngineError::StaleBeforeInput(_) => ErrorCode::StaleRef,
        EngineError::UnknownRef(_) => ErrorCode::UnknownRef,
        EngineError::UnknownRequest(_) => ErrorCode::UnknownRequest,
        EngineError::UnknownCursor => ErrorCode::UnknownCursor,
        EngineError::NotInteractable(..) => ErrorCode::NotInteractable,
        EngineError::NavigationFailed(_) => ErrorCode::NavigationFailed,
        EngineError::Timeout(_) => ErrorCode::Timeout,
        EngineError::OverBudget(_) => ErrorCode::OverBudget,
        EngineError::Unsupported(_)
        | EngineError::CannotCapture(_)
        | EngineError::NeedsMouse(_) => ErrorCode::Unsupported,
        EngineError::Busy(_) => ErrorCode::Busy,
        EngineError::Crashed(_) => ErrorCode::BrowserCrashed,
        EngineError::PageCrashed => ErrorCode::PageCrashed,
        EngineError::HostUnavailable(_) => ErrorCode::HostUnavailable,
        EngineError::OutcomeUnknown(_) => ErrorCode::OutcomeUnknown,
        EngineError::StaleRevision(_) => ErrorCode::StaleRevision,
        EngineError::ViewNotMounted(_) => ErrorCode::ViewNotMounted,
        EngineError::PointRefused(_, refusal, _) => match refusal {
            Refusal::OutsideBox => ErrorCode::OutsideBox,
            Refusal::Covered => ErrorCode::Covered,
            Refusal::Transformed => ErrorCode::Transformed,
            Refusal::InFrame => ErrorCode::InFrame,
            Refusal::GeometryChanged => ErrorCode::GeometryChanged,
        },
        EngineError::DialogOpen(_) | EngineError::DialogOpened(_) => ErrorCode::DialogOpen,
        EngineError::NoDialog(_) => ErrorCode::NoDialog,
        EngineError::Interrupted(_) => ErrorCode::Interrupted,
        EngineError::Installing(_) => ErrorCode::BrowserInstalling,
        EngineError::InstallFailed(_) => ErrorCode::BrowserInstallFailed,
        EngineError::UnderHumanControl(_) => ErrorCode::UnderHumanControl,
        EngineError::Engine(_) => ErrorCode::Engine,
    };
    let message = match e {
        // Clients print the code in front of the message.
        EngineError::Engine(message) => message,
        e => e.to_string(),
    };
    ErrorBody { code, message }
}

fn check_text(text: &str) -> Result<(), ErrorBody> {
    if text.len() > notes::MAX_TEXT {
        return Err(ErrorBody {
            code: ErrorCode::BadRequest,
            message: format!("a note's text is at most {} bytes", notes::MAX_TEXT),
        });
    }
    Ok(())
}

fn stale_note_ref(r: &str, asked: u64, now: u64) -> ErrorBody {
    ErrorBody {
        code: ErrorCode::StaleRef,
        message: format!(
            "ref {r} was given for revision {asked}, but the tab is at revision {now}; take a new snapshot"
        ),
    }
}

fn mark_unreached<C>(entry: &WorkspaceEntry<C>, store: &notes::Notes, notes: &mut [Note]) {
    let shares = entry.pairing.shared_tabs();
    store.mark_unreached(notes, |tab, sent| {
        entry.events.claims.held_by_joined(tab)
            || shares.iter().any(|(_, share)| {
                sent.reaches(share.notes_after) && lock(&entry.tabs).within(share, tab)
            })
    });
}

fn note_changed(note: &Note) -> Event {
    Event::NoteChanged {
        note: note.note.clone(),
        request_revision: note.request_revision,
        status: note.status,
        tab: Some(note.tab.clone()),
    }
}

/// The note a request names.
fn named_note(op: &Op) -> Option<&str> {
    match op {
        Op::NoteEdit { note, .. }
        | Op::NoteReply { note, .. }
        | Op::NoteFollowUp { note, .. }
        | Op::NotePick { note, .. }
        | Op::NotePickDiscard { note }
        | Op::NotePickImage { note, .. }
        | Op::NoteAck { note }
        | Op::NoteAckAt { note, .. }
        | Op::NoteAnswer { note, .. }
        | Op::NoteAnswerAt { note, .. }
        | Op::NoteResolve { note }
        | Op::NoteReopen { note }
        | Op::NoteSendAgain { note }
        | Op::NoteImage { note, .. }
        | Op::NoteRoundImage { note, .. } => Some(note),
        _ => None,
    }
}

async fn set_note_markers<C: Context>(
    ws: &C,
    notes: &std::sync::Mutex<notes::Notes>,
    epoch: u32,
    tab: TabId,
    mut ids: Vec<String>,
    outline: Option<MarkerOutline>,
    person: bool,
) -> Result<Reply, ErrorBody> {
    if let Some(MarkerOutline::Note { note, .. }) = &outline
        && !ids.contains(note)
    {
        ids.push(note.clone());
    }
    if ids.len() > notes::MAX_NOTES {
        return Err(ErrorBody {
            code: ErrorCode::NoteLimit,
            message: "too many note IDs for one tab".into(),
        });
    }
    let mut seen = std::collections::HashSet::new();
    ids.retain(|id| seen.insert(id.clone()));
    let kept: Vec<_> = {
        let mut notes = lock(notes);
        ids.iter()
            .filter_map(|id| Some((id.clone(), notes.marker(epoch, id, &tab.0, person)?)))
            .collect()
    };
    let picked = match &outline {
        Some(MarkerOutline::Picked {
            r#ref,
            revision,
            others,
        }) => {
            if others.len() >= notes::MAX_NOTES {
                return Err(ErrorBody {
                    code: ErrorCode::NoteLimit,
                    message: "too many picked elements for one tab".into(),
                });
            }
            Some((r#ref, *revision, others))
        }
        _ => None,
    };
    let replace = || async {
        let mut unresolved = false;
        let (revision, markers, elsewhere, groups) = if kept.is_empty() && picked.is_none() {
            (None, Vec::new(), Vec::new(), Vec::new())
        } else {
            let snapshot = ws.snapshot(&tab).await?;
            let mut targets = kept.clone();
            for (_, anchor) in &mut targets {
                anchor.check_ref(ws, &tab, &snapshot).await;
            }
            let notes::Markers {
                mut markers,
                by_dom,
                elsewhere,
            } = notes::markers(&snapshot, &targets);
            for (note, dom) in by_dom {
                if let Some(r#ref) = find_anchor(ws, &tab, dom).await? {
                    let note = note.to_owned();
                    markers.push(clast_browser_engine::MarkerTarget {
                        note,
                        r#ref,
                        ..Default::default()
                    });
                }
            }
            unresolved = markers.len() + elsewhere.len() < kept.len();
            markers.sort_by_key(|marker| ids.iter().position(|id| id == &marker.note));
            let (mut markers, groups) = merge_note_markers(markers, outline.as_ref());
            // A pick from an earlier page outlines nothing.
            if let Some((r#ref, revision, others)) = picked
                && revision == snapshot.revision
            {
                let mut selection = Vec::new();
                let mut seen = std::collections::HashSet::new();
                for (index, r#ref) in others.iter().chain([r#ref]).enumerate() {
                    if !seen.insert(r#ref) || !ws.has_picked_ref(&tab, r#ref, revision).await? {
                        selection.clear();
                        break;
                    }
                    selection.push(clast_browser_engine::MarkerTarget {
                        note: if others.is_empty() {
                            String::new()
                        } else {
                            (index + 1).to_string()
                        },
                        r#ref: r#ref.clone(),
                        outline: true,
                        ..Default::default()
                    });
                }
                markers.extend(selection);
            }
            (Some(snapshot.revision), markers, elsewhere, groups)
        };
        let placement = ws
            .set_note_markers(&tab, revision, &markers, unresolved)
            .await?;
        Ok((placement, elsewhere, groups))
    };
    let (mut placement, elsewhere, groups) = match replace().await {
        Err(EngineError::StaleRevision(_)) => replace().await,
        result => result,
    }
    .map_err(error)?;
    let mut markers = NoteMarkers {
        drawn: Vec::new(),
        hidden: Vec::new(),
        missing: Vec::new(),
        elsewhere: Vec::new(),
        together: Vec::new(),
    };
    for (badge, members) in groups {
        if placement.drawn.contains(&badge) {
            placement.drawn.extend(members.iter().cloned());
        } else if placement.hidden.contains(&badge) {
            placement.hidden.extend(members.iter().cloned());
        } else {
            continue;
        }
        markers.together.push(members);
    }
    for id in ids {
        if elsewhere.contains(&id) {
            markers.elsewhere.push(id);
        } else if placement.drawn.contains(&id) {
            markers.drawn.push(id);
        } else if placement.hidden.contains(&id) {
            markers.hidden.push(id);
        } else {
            markers.missing.push(id);
        }
    }
    Ok(Reply::NoteMarkers(markers))
}

/// Refs name live elements. Both marker engines report placement by badge text.
fn merge_note_markers(
    markers: Vec<clast_browser_engine::MarkerTarget>,
    outline: Option<&MarkerOutline>,
) -> (
    Vec<clast_browser_engine::MarkerTarget>,
    Vec<(String, Vec<String>)>,
) {
    let mut refs = HashMap::new();
    let mut by_element: Vec<(clast_browser_engine::MarkerTarget, Vec<String>)> = Vec::new();
    for mut marker in markers {
        let opened =
            matches!(outline, Some(MarkerOutline::Note { note, .. }) if note == &marker.note);
        if let Some(MarkerOutline::Note { reveal, .. }) = outline.filter(|_| opened) {
            marker.outline = true;
            marker.reveal = *reveal;
        }
        let index = *refs.entry(marker.r#ref.clone()).or_insert(by_element.len());
        if let Some((target, members)) = by_element.get_mut(index) {
            if opened {
                members.insert(0, marker.note.clone());
                *target = marker;
            } else {
                members.push(marker.note);
            }
        } else {
            let id = marker.note.clone();
            by_element.push((marker, vec![id]));
        }
    }
    let mut groups = Vec::new();
    let markers = by_element
        .into_iter()
        .map(|(mut marker, members)| {
            if members.len() > 1 {
                marker.note = format!("{} +{}", marker.note, members.len() - 1);
                groups.push((marker.note.clone(), members));
            }
            marker
        })
        .collect();
    (markers, groups)
}

/// The element a picked note's DOM anchor names in the tab's current
/// document; `None` also when the engine cannot look.
async fn find_anchor<C: Context>(
    ws: &C,
    tab: &TabId,
    dom: &str,
) -> std::result::Result<Option<String>, EngineError> {
    match ws.find_anchor(tab, dom).await {
        Err(EngineError::Unsupported(_)) => Ok(None),
        found => found,
    }
}

/// The page texts of `pinned`, each with what an agent reads for it.
async fn pinned_texts(shown: &Shown<'_>, pinned: &notes::Pinned) -> [(String, String); 3] {
    let element = &pinned.label;
    let mut label = element.text.clone();
    // The engine hid them in the line of a snapshot, not in the picker's
    // anchor.
    if pinned.dom.is_some() {
        shown.texts(std::slice::from_mut(&mut label)).await;
    }
    [
        shown.address(&pinned.url).await,
        shown.address(&element.origin).await,
        (element.text.clone(), label),
    ]
}

/// The answer's capture: the note's element in the tab's current revision,
/// or the viewport when the element is gone.
async fn note_capture<C: Context>(
    ws: &C,
    target: &notes::Target,
    text: String,
    shown: &Shown<'_>,
) -> Result<(NoteAnswer, notes::Png), ErrorBody> {
    let tab = TabId(target.tab.clone());
    let snap = ws.snapshot(&tab).await.map_err(error)?;
    if !target.anchor.on_page(&snap) {
        let (_, pinned) = shown.address(target.anchor.url()).await;
        let (_, now) = shown.address(&snap.url).await;
        return Err(ErrorBody {
            code: ErrorCode::WrongPage,
            message: format!(
                "the note was pinned on {pinned}, but the tab is on {now}; navigate the tab back to the note's page, then answer"
            ),
        });
    }
    use clast_browser_engine::Area;
    let mut anchor = target.anchor.clone();
    anchor.check_ref(ws, &tab, &snap).await;
    let found = match anchor.dom_at(&snap) {
        Some(dom) => find_anchor(ws, &tab, dom).await.map_err(error)?,
        None => anchor.answer_ref(&snap),
    };
    let shot = match found {
        Some(r) => match ws.screenshot(&tab, &Area::Element(r.clone())).await {
            Ok(shot) => Some((shot, r)),
            Err(
                EngineError::UnknownRef(_)
                | EngineError::StaleRef(_)
                | EngineError::NotInteractable(..),
            ) if target.anchor.element.is_none() => None,
            Err(e) => return Err(error(e)),
        },
        None => None,
    };
    let (shot, capture_target) = match shot {
        Some((shot, resolved)) => (
            shot,
            target
                .anchor
                .capture_target(&tab.0, snap.revision, &resolved),
        ),
        None => (
            ws.note_viewport(&tab).await.map_err(error)?,
            clast_browser_protocol::NoteCaptureTarget::Viewport,
        ),
    };
    if shot.revision != snap.revision {
        return Err(ErrorBody {
            code: ErrorCode::Engine,
            message: "the page changed during the capture; answer again".into(),
        });
    }
    let answer = NoteAnswer {
        round: None,
        screenshot: true,
        text,
        url: snap.url,
        revision: snap.revision,
        element_missing: capture_target == clast_browser_protocol::NoteCaptureTarget::Viewport,
    };
    Ok((answer, notes::Png::new(shot, capture_target)))
}

fn crashed_error() -> ErrorBody {
    ErrorBody {
        code: ErrorCode::BrowserCrashed,
        message: "the browser crashed and this workspace's tabs are gone; \
                  the next call runs in a new browser"
            .into(),
    }
}

fn retired_tab(tab: &str) -> ErrorBody {
    ErrorBody {
        code: ErrorCode::UnknownTab,
        message: format!("tab {tab} was in a browser that has since exited; open a new tab"),
    }
}

/// How often to look for idle tabs or an idle browser.
fn check_period(idle: Duration) -> Duration {
    (idle / 4).clamp(Duration::from_millis(10), Duration::from_secs(60))
}

/// The tab id a client sees: the engine's in a workspace's first browser,
/// with `@epoch` after that. Engine tab ids never contain `@`.
fn client_tab(id: String, epoch: u32) -> String {
    if epoch == 0 {
        id
    } else {
        format!("{id}@{epoch}")
    }
}

/// The engine's id for a client's tab id, or `None` when the tab belongs
/// to an earlier browser of the workspace.
fn engine_tab(tab: &str, epoch: u32) -> Option<String> {
    let (id, from) = split_tab(tab)?;
    (from == epoch).then(|| id.to_owned())
}

fn canonical_tab(tab: &str) -> String {
    split_tab(tab)
        .map(|(id, epoch)| client_tab(id.to_owned(), epoch))
        .unwrap_or_else(|| tab.to_owned())
}

fn split_tab(tab: &str) -> Option<(&str, u32)> {
    match tab.rsplit_once('@') {
        Some((id, n)) => Some((id, n.parse().ok()?)),
        None => Some((tab, 0)),
    }
}

/// A history delete or clear's answer: a failed write keeps the entries.
fn history_written(written: std::io::Result<()>) -> Result<Reply, ErrorBody> {
    written
        .map(|()| Reply::Done)
        .map_err(|e| err(ErrorCode::Engine, &format!("cannot write the history: {e}")))
}

fn incarnation(workspace: &str, tab: &str) -> String {
    format!("{workspace}/{tab}")
}

/// Tab ids in a reply, as the client sees them.
fn client_tabs(reply: Reply, epoch: u32, workspace: &str) -> Reply {
    match reply {
        Reply::Tab { tab } => Reply::Tab {
            tab: client_tab(tab, epoch),
        },
        Reply::Tabs { tabs } => Reply::Tabs {
            tabs: tabs
                .into_iter()
                .map(|mut t| {
                    t.tab = client_tab(t.tab, epoch);
                    t.opener = t.opener.map(|opener| client_tab(opener, epoch));
                    t.incarnation = Some(incarnation(workspace, &t.tab));
                    t
                })
                .collect(),
        },
        other => other,
    }
}

/// A tab listing for the person's app also names the joined agent of each
/// tab; agents learn nothing of each other's grants.
fn marked<C>(ws: &WorkspaceEntry<C>, access: &Access, mut reply: Reply) -> Reply {
    if let (Access::Host, Reply::Tabs { tabs }) = (access, &mut reply) {
        let shares = ws.pairing.shared_tabs();
        for t in tabs {
            t.agent = ws.events.marks.of(&t.tab, &ws.pairing);
            let scope = lock(&ws.tabs);
            let has = shares.iter().filter(|(_, s)| scope.within(s, &t.tab));
            t.shared_with = has.map(|(agent, _)| agent.clone()).collect();
        }
    }
    if let (Access::Tab { share, .. }, Reply::Tabs { tabs }) = (access, &mut reply) {
        let scope = lock(&ws.tabs);
        tabs.retain_mut(|tab| {
            tab.notes_claimed_by = None;
            if tab
                .opener
                .as_ref()
                .is_some_and(|opener| !scope.within(share, opener))
            {
                tab.opener = None;
            }
            scope.within(share, &tab.tab)
        });
    }
    reply
}

fn mark_tab<C>(ws: &WorkspaceEntry<C>, tab: &str, grant: &str, how: marks::Use) {
    let open = |tab: &str| lock(&ws.tabs).is_open(tab);
    let publish = |e| ws.events.send(e);
    let marks = &ws.events.marks;
    marks.set(tab, (grant, how), &ws.pairing, open, publish);
}

/// Longest page-controlled URL kept in a buffered event, as the engine
/// cuts its own event URLs.
const MAX_EVENT_URL: usize = 8 << 10;

/// A notice as the event stream buffers it: its page-controlled URL cut
/// to [`MAX_EVENT_URL`], so a subscriber that stops reading cannot make
/// the stream hold huge strings (Codex review on #673). The response
/// itself carries the notice whole.
fn streamed_notice(notice: &Notice) -> Notice {
    match notice {
        Notice::Reloaded { tab, url } if url.len() > MAX_EVENT_URL => {
            let mut cut = MAX_EVENT_URL;
            while !url.is_char_boundary(cut) {
                cut -= 1;
            }
            Notice::Reloaded {
                tab: tab.clone(),
                url: format!("{} …", &url[..cut]),
            }
        }
        other => other.clone(),
    }
}

/// A dialog with its text marked as page text of the origin of the document
/// that opened it.
fn wire_dialog(dialog: clast_browser_engine::Dialog, nonce: &str) -> Dialog {
    use clast_browser_engine::DialogKind as K;
    let untrusted = |text| Untrusted {
        origin: origin(&dialog.url),
        nonce: nonce.to_owned(),
        text,
    };
    Dialog {
        kind: match dialog.kind {
            K::Alert => DialogKind::Alert,
            K::Confirm => DialogKind::Confirm,
            K::Prompt => DialogKind::Prompt,
            K::BeforeUnload => DialogKind::BeforeUnload,
        },
        message: untrusted(dialog.message.clone()),
        default_prompt: dialog.default_prompt.clone().map(untrusted),
    }
}

/// An engine's tab event as the workspace's clients see it in `epoch`,
/// titles marked as page text with the service's `nonce`.
fn client_event(e: clast_browser_engine::TabEvent, epoch: u32, nonce: &str) -> Event {
    use clast_browser_engine::{LoadState as L, TabEventKind as K};
    use clast_browser_protocol::LoadState;
    let tab = client_tab(e.tab.0, epoch);
    match e.kind {
        K::Opened => Event::TabOpened {
            tab,
            identity: None,
        },
        K::Closed => Event::TabClosed { tab },
        K::NavigationStarted { url } => Event::NavigationStarted { tab, url },
        K::NavigationCommitted { url, .. } => Event::NavigationCommitted { tab, url },
        K::NavigationFailed { url } => Event::NavigationFailed { tab, url },
        K::UrlChanged { url } => Event::UrlChanged { tab, url },
        K::TitleChanged { url, title } => Event::TitleChanged {
            tab,
            title: Untrusted {
                origin: origin(&url),
                nonce: nonce.to_owned(),
                text: title,
            },
            url,
        },
        K::Load(state) => Event::LoadState {
            tab,
            state: match state {
                L::Loading => LoadState::Loading,
                L::Interactive => LoadState::Interactive,
                L::Complete => LoadState::Complete,
            },
        },
        K::Picked {
            r#ref,
            bounds: b,
            revision,
            extend,
            in_row,
            ..
        } => Event::Picked {
            tab,
            r#ref,
            bounds: Bounds {
                x: b.x,
                y: b.y,
                width: b.width,
                height: b.height,
            },
            revision,
            extend,
            in_row,
        },
        K::PickCancelled => Event::PickCancelled { tab },
        K::NoteAnchorLost => Event::NoteAnchorLost { tab },
        K::DialogOpened(dialog, _) => Event::DialogOpened {
            tab,
            dialog: wire_dialog(dialog, nonce),
        },
        K::DialogClosed => Event::DialogClosed { tab },
        K::PopupRefused => Event::PopupRefused { tab },
        K::Missed => Event::Lagged { missed: None },
    }
}

fn note_image_reply(png: notes::Png) -> Reply {
    Reply::Screenshot {
        png_base64: base64::engine::general_purpose::STANDARD.encode(png.bytes),
        revision: png.revision,
        element: None,
        note_capture: Some(png.capture),
    }
}

fn screenshot_reply(shot: clast_browser_engine::Screenshot) -> Reply {
    Reply::Screenshot {
        png_base64: base64::engine::general_purpose::STANDARD.encode(shot.png),
        revision: shot.revision,
        note_capture: None,
        element: shot.element.map(|e| {
            let [x, y, width, height] = e.content;
            ElementShot {
                observation: observation_id(e.observation),
                pointer: e.pointer,
                scale: e.scale,
                content: Bounds {
                    x,
                    y,
                    width,
                    height,
                },
            }
        }),
    }
}

/// What [`Service::run_op`] tells its caller about a call as it runs.
#[derive(Default)]
pub(crate) struct Dispatch {
    /// Set once the call reaches the engine: a refusal before then ran
    /// nothing, whatever its code.
    reached: AtomicBool,
    /// The id of a change with a receipt, which notes where the tab's
    /// traffic was just before the change runs.
    action: Option<String>,
    /// Set by the caller of a journaled change: read its target's label,
    /// text and test id just before the change runs (#967).
    describe: bool,
    /// When the call came, before it waited for the ones ahead of it on its
    /// connection.
    came: Option<Instant>,
    /// What [`arrival`] found: a takeover then or later refuses a change that
    /// has not started, and stops a workflow, also once it ended.
    arrived: Option<lease::Mark>,
    described: std::sync::Mutex<Option<clast_browser_engine::Described>>,
    /// The origin of the frame document the target is in, if it is in one.
    frame: std::sync::Mutex<Option<String>>,
    /// What the password fields of the journaled change's tab held.
    passwords: std::sync::Mutex<Vec<String>>,
    /// The passwords the engine hid in the snapshots where a journaled workflow
    /// found what it looked for, once for each time it hid others.
    reads: std::sync::Mutex<BTreeSet<journal::HiddenIn>>,
    /// The texts a workflow checked for that only a snapshot with revealed
    /// passwords shows.
    revealed: std::sync::Mutex<Vec<String>>,
}

impl Dispatch {
    /// Notes what `tab`'s password fields held so far, for its journal event.
    async fn note_passwords<C: Context>(&self, context: &C, tab: &TabId) {
        if self.describe
            && let Ok(values) = context.typed_passwords(tab).await
        {
            lock(&self.passwords).extend(values);
        }
    }
}

/// How long a journaled change waits for its target's description; a
/// slower engine leaves the event with role and name only.
const DESCRIBE_DEADLINE: Duration = Duration::from_millis(500);

/// A tab's setup after a change, or why the change was refused.
fn setup_reply(changed: Result<TestSetup, String>) -> Result<Reply, ErrorBody> {
    let setup = changed.map_err(|why| err(ErrorCode::BadRequest, &why))?;
    Ok(Reply::TestSetup(setup))
}

/// The secrets a workflow, or a replay of a saved one, sends.
pub(crate) fn workflow_secrets(op: &Op) -> Option<&BTreeMap<String, SecretValue>> {
    match op {
        Op::Workflow { secrets, .. } | Op::RunSaved { secrets, .. } => Some(secrets),
        _ => None,
    }
}

/// Changes or lists the hosts whose self-signed certificates the workspace
/// accepts.
async fn certificate_hosts(
    ws: &impl Context,
    change: CertificateHostChange,
) -> Result<Reply, Failure> {
    let changed = ws.change_certificate_hosts(change).await.map_err(fail)?;
    let hosts = changed.map_err(|why| err(ErrorCode::BadRequest, &why))?;
    Ok(Reply::CertificateHosts(hosts))
}

/// The mark of the tab `op` names, for a call of `conn` that arrives: one
/// that another connection's takeover meets, now or while the call queues,
/// must not start once the tab is handed back.
fn arrival<C>(grant: &Grant<C>, conn: u64, op: &mut Op) -> Option<lease::Mark> {
    match (grant, tab_of(op)) {
        (Grant::Workspace(w, _), Some(tab)) => Some(arrival_in(w, conn, tab)),
        _ => None,
    }
}

fn arrival_in<C>(ws: &WorkspaceEntry<C>, conn: u64, tab: &str) -> lease::Mark {
    ws.leases.arrive(conn, &canonical_tab(tab))
}

/// The tab an operation names.
fn tab_of(op: &mut Op) -> Option<&mut String> {
    match op {
        Op::TabInfo { tab }
        | Op::CloseTab { tab }
        | Op::Navigate { tab, .. }
        | Op::StartLoad { tab, .. }
        | Op::SetViewport { tab, .. }
        | Op::EmulateMedia { tab, .. }
        | Op::RunPageScript { tab, .. }
        | Op::EmulateDevice { tab, .. }
        | Op::EmulateNetwork { tab, .. }
        | Op::AddTestSetup { tab, .. }
        | Op::RemoveTestSetup { tab, .. }
        | Op::ListTestSetup { tab }
        | Op::AddRequestRule { tab, .. }
        | Op::RemoveRequestRules { tab, .. }
        | Op::ListRequestRules { tab }
        | Op::Back { tab }
        | Op::Forward { tab }
        | Op::Reload { tab }
        | Op::Stop { tab }
        | Op::PickStart { tab }
        | Op::PickCancel { tab }
        | Op::PickedAnchor { tab, .. }
        | Op::LookupAnchor { tab, .. }
        | Op::SetOverlay { tab, .. }
        | Op::ClearOverlay { tab }
        | Op::Snapshot { tab, .. }
        | Op::Inspect { tab, .. }
        | Op::CheckAccessibility { tab }
        | Op::Click { tab, .. }
        | Op::Type { tab, .. }
        | Op::Press { tab, .. }
        | Op::Fill { tab, .. }
        | Op::FillLogin { tab, .. }
        | Op::SelectOption { tab, .. }
        | Op::Paste { tab, .. }
        | Op::Upload { tab, .. }
        | Op::Pointer { tab, .. }
        | Op::AnswerDialog { tab, .. }
        | Op::KeyDown { tab, .. }
        | Op::KeyUp { tab, .. }
        | Op::Screenshot { tab, .. }
        | Op::Console { tab, .. }
        | Op::Network { tab, .. }
        | Op::NetworkMessages { tab, .. }
        | Op::ResponseBody { tab, .. }
        | Op::RequestDetails { tab, .. }
        | Op::Scripts { tab, .. }
        | Op::SiteBrief { tab }
        | Op::ChromiumTraceStart { tab }
        | Op::ChromiumTraceStop { tab }
        | Op::ChromiumRecordStart { tab }
        | Op::ChromiumRecordStop { tab }
        | Op::Workflow { tab, .. }
        | Op::Takeover { tab }
        | Op::HandBack { tab }
        | Op::Drive { tab, .. }
        | Op::DriveEnd { tab, .. }
        | Op::WatchedDialog { tab, .. }
        | Op::NoteCreate { tab, .. }
        | Op::NotePick { tab, .. }
        | Op::SetNoteMarkers { tab, .. }
        | Op::NoteClaim { tab, .. }
        | Op::NoteRelease { tab }
        | Op::RequestHuman { tab, .. }
        | Op::ShareTab { tab, .. }
        | Op::StopSharing { tab }
        | Op::SelectTab { tab } => Some(tab),
        Op::RunSaved { tab, .. } => tab.as_mut(),
        Op::CreateWorkspace { .. }
        | Op::CreatePrivateWorkspace { .. }
        | Op::CreateLentWorkspace { .. }
        | Op::CreatePersonWorkspace { .. }
        | Op::Settings
        | Op::Stats
        | Op::ListSessions
        | Op::ListWaiting
        | Op::ListSessionTabs { .. }
        | Op::WorkspaceCapabilities { .. }
        | Op::Watch { .. }
        | Op::WatchClip { .. }
        | Op::AttachProfile
        | Op::AttachApp { .. }
        | Op::AnswerAppRequest { .. }
        | Op::ListDownloads
        | Op::DetachApp
        | Op::JournalList
        | Op::JournalShow { .. }
        | Op::JournalSave { .. }
        | Op::HistoryList { .. }
        | Op::HistoryDelete { .. }
        | Op::HistoryClear { .. }
        | Op::ReportContext { .. }
        | Op::EndSession { .. }
        | Op::CancelEnd { .. }
        | Op::ListDevServers
        | Op::GetBrowserApp
        | Op::SetBrowserApp { .. }
        | Op::ReviveSession { .. }
        | Op::ResumeSession { .. }
        | Op::OpenTab { .. }
        | Op::AddCertificateHost { .. }
        | Op::RemoveCertificateHosts { .. }
        | Op::ListCertificateHosts
        | Op::ListTabs
        | Op::Usage
        | Op::Evidence { .. }
        | Op::Subscribe
        | Op::NoteClaims { .. }
        | Op::NoteEdit { .. }
        | Op::NotePickDiscard { .. }
        | Op::NotePickImage { .. }
        | Op::NoteFollowUp { .. }
        | Op::NoteReply { .. }
        | Op::NoteRoundImage { .. }
        | Op::NoteAckAt { .. }
        | Op::NoteAnswerAt { .. }
        | Op::NoteSend { .. }
        | Op::NoteLink { .. }
        | Op::NoteUnlink { .. }
        | Op::NoteList { .. }
        | Op::NoteAck { .. }
        | Op::NoteAnswer { .. }
        | Op::NoteResolve { .. }
        | Op::NoteReopen { .. }
        | Op::NoteSendAgain { .. }
        | Op::NoteImage { .. }
        | Op::ListJoinable
        | Op::OpenBrowser
        | Op::RequestJoin { .. }
        | Op::ClaimTab { .. }
        | Op::SetJoinable { .. }
        | Op::Focused
        | Op::AnswerJoin { .. }
        | Op::ListGrants { .. }
        | Op::RevokeGrant { .. }
        | Op::IssueGrant { .. }
        | Op::RequestSiteSignin { .. }
        | Op::AnswerSiteSignin { .. }
        | Op::AnswerLoginFill { .. }
        | Op::ListSiteSignins
        | Op::RevokeSiteSignin { .. }
        | Op::SaveTestSignIn { .. }
        | Op::RestoreTestSignIn { .. }
        | Op::DeleteTestSignIn { .. }
        | Op::Receipt { .. }
        | Op::UploadStart { .. }
        | Op::UploadChunk { .. }
        | Op::UploadDiscard { .. } => None,
    }
}

/// The tab whose page an operation needs, which loads it again if it was
/// unloaded. Reading a tab's info or its recorded console and network
/// entries does not need the page.
fn needs_page(op: &Op) -> Option<&str> {
    match op {
        Op::Navigate { tab, .. }
        | Op::StartLoad { tab, .. }
        | Op::SetViewport { tab, .. }
        | Op::EmulateMedia { tab, .. }
        | Op::RunPageScript { tab, .. }
        | Op::EmulateDevice { tab, .. }
        | Op::Reload { tab }
        | Op::PickStart { tab }
        | Op::PickedAnchor { tab, .. }
        | Op::LookupAnchor { tab, .. }
        | Op::Snapshot { tab, .. }
        | Op::Inspect { tab, .. }
        | Op::CheckAccessibility { tab }
        | Op::Click { tab, .. }
        | Op::Type { tab, .. }
        | Op::Press { tab, .. }
        | Op::Fill { tab, .. }
        | Op::FillLogin { tab, .. }
        | Op::SelectOption { tab, .. }
        | Op::Paste { tab, .. }
        | Op::Upload { tab, .. }
        | Op::Pointer { tab, .. }
        | Op::KeyDown { tab, .. }
        | Op::KeyUp { tab, .. }
        | Op::Screenshot { tab, .. }
        | Op::ChromiumTraceStart { tab }
        | Op::ChromiumTraceStop { tab }
        | Op::ChromiumRecordStart { tab }
        | Op::ChromiumRecordStop { tab }
        | Op::Workflow { tab, .. }
        | Op::NoteCreate { tab, .. }
        | Op::NotePick { tab, .. }
        | Op::SetNoteMarkers { tab, .. }
        | Op::Drive { tab, .. }
        // Selecting a sleeping view wakes it, which reloads the page.
        | Op::SelectTab { tab } => Some(tab),
        Op::RunSaved { tab, .. } => tab.as_deref(),
        // A note's answer reloads the note's tab; `run` names it.
        Op::NoteAnswer { .. }
        | Op::NoteEdit { .. }
        | Op::NotePickDiscard { .. }
        | Op::NotePickImage { .. }
        | Op::NoteFollowUp { .. }
        | Op::NoteReply { .. }
        | Op::NoteRoundImage { .. }
        | Op::NoteAckAt { .. }
        | Op::NoteAnswerAt { .. }
        | Op::NoteSend { .. }
        | Op::NoteLink { .. }
        | Op::NoteUnlink { .. }
        | Op::NoteList { .. }
        | Op::NoteAck { .. }
        | Op::NoteResolve { .. }
        | Op::NoteReopen { .. }
        | Op::NoteSendAgain { .. }
        | Op::NoteImage { .. }
        | Op::NoteClaims { .. } => None,
        Op::CreateWorkspace { .. }
        | Op::CreatePrivateWorkspace { .. }
        | Op::CreateLentWorkspace { .. }
        | Op::CreatePersonWorkspace { .. }
        | Op::Settings
        | Op::Stats
        | Op::ListSessions
        | Op::ListWaiting
        | Op::ListSessionTabs { .. }
        | Op::WorkspaceCapabilities { .. }
        | Op::Watch { .. } | Op::WatchClip { .. }
        | Op::AttachProfile
        | Op::AttachApp { .. }
        | Op::AnswerAppRequest { .. }
        | Op::ListDownloads
        | Op::DetachApp
        | Op::JournalList
        | Op::JournalShow { .. }
        | Op::JournalSave { .. }
        | Op::HistoryList { .. }
        | Op::HistoryDelete { .. }
        | Op::HistoryClear { .. }
        | Op::ReportContext { .. }
        | Op::EndSession { .. }
        | Op::CancelEnd { .. }
        | Op::ListDevServers
        | Op::GetBrowserApp
        | Op::SetBrowserApp { .. }
        | Op::ReviveSession { .. }
        | Op::ResumeSession { .. }
        | Op::OpenTab { .. }
        | Op::TabInfo { .. }
        | Op::AddCertificateHost { .. }
        | Op::RemoveCertificateHosts { .. }
        | Op::ListCertificateHosts
        | Op::ListTabs
        | Op::Usage
        | Op::CloseTab { .. }
        | Op::Back { .. }
        | Op::Forward { .. }
        | Op::Stop { .. }
        | Op::PickCancel { .. }
        | Op::ListTestSetup { .. }
        | Op::RemoveTestSetup { .. }
        | Op::AddTestSetup { .. }
        | Op::EmulateNetwork { .. }
        | Op::AddRequestRule { .. }
        | Op::RemoveRequestRules { .. }
        | Op::ListRequestRules { .. }
        | Op::SetOverlay { .. }
        | Op::ClearOverlay { .. }
        // An unloaded tab has no dialog to answer, and is not loaded for one.
        | Op::AnswerDialog { .. }
        | Op::WatchedDialog { .. }
        | Op::Console { .. }
        | Op::Network { .. }
        | Op::NetworkMessages { .. }
        | Op::ResponseBody { .. }
        | Op::RequestDetails { .. }
        | Op::Scripts { .. }
        | Op::SiteBrief { .. }
        | Op::Evidence { .. }
        | Op::Subscribe
        | Op::Takeover { .. }
        | Op::HandBack { .. }
        | Op::DriveEnd { .. }
        | Op::NoteClaim { .. }
        | Op::NoteRelease { .. }
        | Op::RequestHuman { .. }
        | Op::ListJoinable
        | Op::OpenBrowser
        | Op::RequestJoin { .. }
        | Op::ClaimTab { .. }
        | Op::ShareTab { .. }
        | Op::StopSharing { .. }
        | Op::SetJoinable { .. }
        | Op::Focused
        | Op::AnswerJoin { .. }
        | Op::ListGrants { .. }
        | Op::RevokeGrant { .. }
        | Op::IssueGrant { .. }
        | Op::RequestSiteSignin { .. }
        | Op::AnswerSiteSignin { .. }
        | Op::AnswerLoginFill { .. }
        | Op::ListSiteSignins
        | Op::RevokeSiteSignin { .. }
        | Op::SaveTestSignIn { .. }
        | Op::RestoreTestSignIn { .. }
        | Op::DeleteTestSignIn { .. }
        | Op::Receipt { .. }
        | Op::UploadStart { .. }
        | Op::UploadChunk { .. }
        | Op::UploadDiscard { .. } => None,
    }
}

/// The engine capability an operation needs, if any. A workflow's steps
/// check their own.
fn capability(op: &Op) -> Option<Capability> {
    Some(match op {
        Op::ListJoinable
        | Op::OpenBrowser
        | Op::RequestJoin { .. }
        | Op::ClaimTab { .. }
        | Op::ShareTab { .. }
        | Op::StopSharing { .. }
        | Op::SetJoinable { .. }
        | Op::Focused
        | Op::AnswerJoin { .. }
        | Op::ListGrants { .. }
        | Op::RevokeGrant { .. }
        | Op::IssueGrant { .. }
        | Op::AnswerSiteSignin { .. }
        | Op::AnswerLoginFill { .. }
        | Op::ListSiteSignins
        | Op::RevokeSiteSignin { .. }
        | Op::Receipt { .. } => return None,
        Op::RequestSiteSignin { .. } => Capability::SiteCookies,
        Op::ListDownloads => Capability::Downloads,
        Op::SaveTestSignIn { .. } | Op::RestoreTestSignIn { .. } | Op::DeleteTestSignIn { .. } => {
            Capability::TestSignIn
        }
        Op::CreateWorkspace { .. }
        | Op::CreatePrivateWorkspace { .. }
        | Op::CreateLentWorkspace { .. }
        | Op::CreatePersonWorkspace { .. }
        | Op::Settings
        | Op::Stats
        | Op::ListSessions
        | Op::ListWaiting
        | Op::ListSessionTabs { .. }
        | Op::WorkspaceCapabilities { .. }
        | Op::Watch { .. }
        | Op::WatchClip { .. }
        | Op::AttachProfile
        | Op::AttachApp { .. }
        | Op::AnswerAppRequest { .. }
        | Op::DetachApp
        | Op::JournalList
        | Op::JournalShow { .. }
        | Op::JournalSave { .. }
        | Op::HistoryList { .. }
        | Op::HistoryDelete { .. }
        | Op::HistoryClear { .. }
        | Op::ReportContext { .. }
        | Op::EndSession { .. }
        | Op::CancelEnd { .. }
        | Op::ListDevServers
        | Op::GetBrowserApp
        | Op::SetBrowserApp { .. }
        | Op::ReviveSession { .. }
        | Op::ResumeSession { .. }
        | Op::Workflow { .. }
        | Op::RunSaved { .. }
        | Op::Evidence { .. }
        | Op::NoteEdit { .. }
        | Op::NotePickDiscard { .. }
        | Op::NotePickImage { .. }
        | Op::NoteFollowUp { .. }
        | Op::NoteReply { .. }
        | Op::NoteRoundImage { .. }
        | Op::NoteAckAt { .. }
        | Op::NoteSend { .. }
        | Op::NoteLink { .. }
        | Op::NoteUnlink { .. }
        | Op::NoteList { .. }
        | Op::NoteAck { .. }
        | Op::NoteResolve { .. }
        | Op::NoteReopen { .. }
        | Op::NoteSendAgain { .. }
        | Op::NoteImage { .. } => return None,
        Op::NoteCreate { .. } => Capability::Snapshot,
        Op::NotePick { .. } | Op::NoteAnswer { .. } | Op::NoteAnswerAt { .. } => {
            Capability::Screenshot
        }
        Op::SetNoteMarkers { .. } => Capability::Markers,
        Op::SetOverlay { .. } | Op::ClearOverlay { .. } => Capability::Overlay,
        Op::PickedAnchor { .. } | Op::LookupAnchor { .. } => Capability::AnchorLookup,
        Op::OpenTab { .. }
        | Op::TabInfo { .. }
        | Op::ListTabs
        | Op::CloseTab { .. }
        | Op::NoteClaim { .. }
        | Op::NoteRelease { .. }
        | Op::RequestHuman { .. } => Capability::Open,
        Op::Usage => Capability::Budget,
        Op::Subscribe | Op::NoteClaims { .. } => Capability::Events,
        Op::Takeover { .. } | Op::HandBack { .. } => Capability::Takeover,
        // An engine that drives but reports no dialogs answers with none.
        Op::Drive { .. }
        | Op::DriveEnd { .. }
        | Op::WatchedDialog { .. }
        | Op::StartLoad { .. } => Capability::Drive,
        Op::Navigate { .. } => Capability::Navigate,
        Op::SetViewport { .. } => Capability::SetViewport,
        Op::EmulateMedia { .. } => Capability::EmulateMedia,
        Op::AddCertificateHost { .. }
        | Op::RemoveCertificateHosts { .. }
        | Op::ListCertificateHosts => Capability::LocalCertificates,
        Op::RunPageScript { .. } => Capability::RunPageScript,
        Op::EmulateDevice { .. } => Capability::EmulateDevice,
        Op::EmulateNetwork { .. } => Capability::EmulateNetwork,
        Op::AddTestSetup { .. } | Op::RemoveTestSetup { .. } | Op::ListTestSetup { .. } => {
            Capability::TestSetup
        }
        Op::AddRequestRule { .. } | Op::RemoveRequestRules { .. } | Op::ListRequestRules { .. } => {
            Capability::RequestRules
        }
        Op::Back { .. } | Op::Forward { .. } | Op::Reload { .. } | Op::Stop { .. } => {
            Capability::History
        }
        Op::PickStart { .. } | Op::PickCancel { .. } => Capability::Pick,
        Op::Snapshot { scope, .. } if scope.root.is_some() => Capability::SnapshotRoot,
        Op::Snapshot { .. } => Capability::Snapshot,
        Op::Inspect { .. } => Capability::Inspect,
        Op::CheckAccessibility { .. } => Capability::Accessibility,
        Op::Click { .. } | Op::Type { .. } => Capability::Input,
        Op::Press { .. } => Capability::Press,
        Op::Fill { .. } => Capability::Fill,
        Op::FillLogin { .. } => Capability::FillLogin,
        Op::SelectOption { .. } => Capability::SelectOption,
        Op::Paste { .. } => Capability::Paste,
        Op::UploadStart { .. }
        | Op::UploadChunk { .. }
        | Op::UploadDiscard { .. }
        | Op::Upload { .. } => Capability::Upload,
        Op::Pointer { .. } => Capability::Pointer,
        Op::AnswerDialog { .. } => Capability::Dialogs,
        Op::KeyDown { .. } | Op::KeyUp { .. } => Capability::KeyHold,
        Op::SelectTab { .. } => Capability::SelectTab,
        Op::Screenshot { .. } => Capability::Screenshot,
        Op::Console { .. } => Capability::Console,
        Op::Network { since: Some(_), .. } | Op::NetworkMessages { .. } => Capability::Traffic,
        Op::SiteBrief { .. } => Capability::Traffic,
        Op::Network { .. } | Op::ResponseBody { .. } => Capability::Network,
        Op::RequestDetails { .. } => Capability::RequestDetails,
        Op::Scripts { .. } => Capability::Scripts,
        Op::ChromiumTraceStart { .. } | Op::ChromiumTraceStop { .. } => Capability::ChromiumTrace,
        Op::ChromiumRecordStart { .. } | Op::ChromiumRecordStop { .. } => {
            Capability::ChromiumRecord
        }
    })
}

/// A fresh path for a `kind` file of `workspace` in `dir` (created 0700).
/// The engine creates the file itself.
fn new_file(dir: &Path, kind: Kind, workspace: &str) -> std::io::Result<PathBuf> {
    clast_browser_os::files::create_private_dir(dir)?;
    Ok(dir.join(format!(
        "{}-{workspace}-{}.{}",
        kind.prefix(),
        &random_hex()[..16],
        kind.extension()
    )))
}

/// Runs a stop that writes a file as its own task: a client that hangs up
/// mid-stop does not stop it, so the file it writes is still counted
/// against the workspace's retention. It counts as a call in flight until
/// it ends, so the idle browser exit never cuts it short.
async fn finish<T: Send + 'static>(
    activity: &Arc<std::sync::Mutex<Activity>>,
    stop: impl Future<Output = Result<T, ErrorBody>> + Send + 'static,
) -> Result<T, ErrorBody> {
    let active = Active::enter(activity);
    let stop = async move {
        let done = stop.await;
        drop(active);
        done
    };
    tokio::spawn(stop).await.unwrap_or_else(|e| {
        Err(ErrorBody {
            code: ErrorCode::Engine,
            message: format!("stop: {e}"),
        })
    })
}

/// Deletes `workspace`'s oldest finished `kind` files beyond what the kind
/// keeps; other workspaces' files and files still being written are never
/// touched. Runs after a file was written, so a failed stop deletes nothing.
fn prune(dir: &Path, kind: Kind, workspace: &str) -> std::io::Result<()> {
    let prefix = format!("{}-{workspace}-", kind.prefix());
    let finished = |p: &Path| p.extension().is_some_and(|e| e == kind.extension());
    let mut files: Vec<_> = std::fs::read_dir(dir)?
        .filter_map(|e| e.ok())
        .filter(|e| e.file_name().to_string_lossy().starts_with(&prefix) && finished(&e.path()))
        .filter_map(|e| Some((e.metadata().ok()?.modified().ok()?, e.path())))
        .collect();
    files.sort();
    let excess = files.len().saturating_sub(kind.kept());
    for (_, path) in files.into_iter().take(excess) {
        let _ = std::fs::remove_file(path);
    }
    Ok(())
}

fn dir_error(dir: &Path) -> impl Fn(std::io::Error) -> ErrorBody + '_ {
    move |e| ErrorBody {
        code: ErrorCode::Engine,
        message: format!("directory {}: {e}", dir.display()),
    }
}

pub(crate) fn level(l: clast_browser_engine::Level) -> Level {
    use clast_browser_engine::Level as L;
    match l {
        L::Debug => Level::Debug,
        L::Info => Level::Info,
        L::Warning => Level::Warning,
        L::Error => Level::Error,
    }
}

/// `scheme://host[:port]` of a URL, or the URL itself when it has no host
/// (`about:blank`, `data:`). It goes into the marker line, so anything but
/// plain URL characters (a script's free-text `sourceURL`) is `unknown`.
pub(crate) fn origin(url: &str) -> String {
    let origin = match url.split_once("://") {
        Some((scheme, rest)) => {
            let host = rest.split(['/', '?', '#']).next().unwrap_or("");
            format!("{scheme}://{host}")
        }
        None => url.split([',', '?', '#']).next().unwrap_or(url).to_owned(),
    };
    let plain = |c: char| c.is_ascii_alphanumeric() || ".:/-+_[]@".contains(c);
    if origin.len() <= 256 && origin.chars().all(plain) {
        origin
    } else {
        "unknown".to_owned()
    }
}

fn lock<T>(m: &std::sync::Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

fn resolve_workspace_engine(
    engine: Option<WorkspaceEngine>,
    prefer_webkit: bool,
) -> WorkspaceEngine {
    engine.unwrap_or(if prefer_webkit {
        WorkspaceEngine::Webkit
    } else {
        WorkspaceEngine::Chromium
    })
}

fn webkit_unavailable(code: ErrorCode, why: &str) -> ErrorBody {
    err(
        code,
        &format!(
            r#"WebKit unavailable: {why}. Choose Chromium with engine: "chromium" or --engine chromium."#
        ),
    )
}

/// Whether the service, not a client, finds the host of a workspace on
/// `engine`: no client gets its host token.
fn service_host(engine: WorkspaceEngine) -> bool {
    matches!(engine, WorkspaceEngine::Firefox | WorkspaceEngine::Webkit)
}

fn random_hex() -> String {
    let mut bytes = [0u8; 32];
    getrandom::fill(&mut bytes).expect("system randomness");
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

fn digest(token: &str) -> [u8; 32] {
    Sha256::digest(token.as_bytes()).into()
}

/// A session key's digest. A private test workspace's keys live apart
/// (#610), one for each engine asked for: its key never resumes a person's
/// or another agent's session, or one on another engine, and
/// [`Op::ResumeSession`] never reaches it.
fn private_key(key: &str, private: Option<Option<WorkspaceEngine>>) -> [u8; 32] {
    match private {
        Some(engine) => {
            Sha256::digest(format!("private-test\0{engine:?}\0{key}").as_bytes()).into()
        }
        None => digest(key),
    }
}

/// The workspace [`resume`] answers with: not one that failed to start, and
/// a private test workspace only as one (#610).
fn resumable<W>(
    grants: &HashMap<[u8; 32], Grant<W>>,
    key: &[u8; 32],
    private_test: bool,
) -> Option<Arc<WorkspaceEntry<W>>> {
    workspaces(grants).into_iter().find(|w| {
        w.session.resumable(key)
            && w.private_test == private_test
            && !matches!(*w.startup.borrow(), Some(Err(_)))
    })
}

/// The active or settled workspace made for session key digest `key`, with
/// one more agent token (#926); `None` when there is none. Earlier tokens
/// keep working, so a process of the same harness session that is still
/// running keeps opening connections; all of them end with the session.
fn resume<W>(
    grants: &mut HashMap<[u8; 32], Grant<W>>,
    key: &[u8; 32],
    private_test: bool,
) -> Option<(Reply, tokio::sync::watch::Receiver<Startup>)> {
    let entry = resumable(grants, key, private_test)?;
    let startup = entry.startup.subscribe();
    let token = random_hex();
    let workspace = entry.id.clone();
    grants.insert(digest(&token), Grant::Workspace(entry, Access::Resumed));
    Some((Reply::Resumed { workspace, token }, startup))
}

#[cfg(test)]
mod tests {
    /// A client can connect while the check waits for the grants. The
    /// service would drop its connection by exiting.
    #[tokio::test]
    async fn a_client_that_connects_during_the_last_check_keeps_the_service() {
        use super::{Connected, Service};
        use clast_browser_engine_fake::FakeEngine;
        use std::time::Duration;

        let files = tempfile::tempdir().unwrap();
        let (service, _) = Service::new(FakeEngine, files.path().to_path_buf());
        let idle = Duration::from_millis(40);
        let grants = service.grants.write().await;
        let mut unused = std::pin::pin!(service.clone().exit_when_unused(idle));
        // Its first poll waits for the grants, and `idle` passes meanwhile.
        assert!(
            tokio::time::timeout(idle * 2, &mut unused).await.is_err(),
            "the check waits for the grants"
        );
        let client = Connected::count(&service.clients);
        drop(grants);
        assert!(
            tokio::time::timeout(idle * 5, &mut unused).await.is_err(),
            "the service exits with a client connected"
        );
        drop(client);
        tokio::time::timeout(Duration::from_secs(10), unused)
            .await
            .expect("the service exits once the client is gone");
    }

    /// #1253: a client asks for the status and then connects again. An exit
    /// in between would drop the second connection.
    #[tokio::test]
    async fn a_client_that_came_and_went_between_two_checks_keeps_the_service() {
        use super::{Connected, Service};
        use clast_browser_engine_fake::FakeEngine;
        use std::time::{Duration, Instant};

        let files = tempfile::tempdir().unwrap();
        let (service, _) = Service::new(FakeEngine, files.path().to_path_buf());
        let idle = Duration::from_millis(200);
        let grants = service.grants.write().await;
        let mut unused = std::pin::pin!(service.clone().exit_when_unused(idle));
        // The check waits for the grants until the service was unused for long
        // enough.
        assert!(tokio::time::timeout(idle * 2, &mut unused).await.is_err());
        drop(Connected::count(&service.clients));
        let gone = Instant::now();
        drop(grants);
        unused.await;
        assert!(gone.elapsed() >= idle, "{:?}", gone.elapsed());
    }

    #[tokio::test]
    async fn overlay_refuses_a_tab_share_grant_in_a_local_workspace() {
        use super::{
            Access, Dispatch, ErrorCode, Grant, Op, Reply, Service, WorkspaceEngine, lock,
        };
        use clast_browser_engine_fake::FakeEngine;
        use clast_browser_protocol::OverlayItem;

        let files = tempfile::tempdir().unwrap();
        let (service, _) = Service::new(FakeEngine, files.path().to_path_buf());
        let Reply::Workspace { workspace, .. } = service
            .create_workspace(Some(WorkspaceEngine::Chromium), None)
            .await
            .unwrap()
        else {
            panic!("expected a workspace");
        };
        let workspace = service.find_session(&workspace).await.unwrap();
        assert!(workspace.hosted.is_none());
        let agent = Grant::Workspace(workspace.clone(), Access::Agent);
        let (opened, _) = service
            .run_op(&agent, 0, Op::OpenTab { url: None }, &Dispatch::default())
            .await;
        let Reply::Tab { tab } = opened.unwrap() else {
            panic!("expected an open tab");
        };
        // The public share flow requires a live host. Seed a grant for this
        // local tab so this case exercises the overlay role check.
        let share = lock(&workspace.tabs).share_scope(&tab);
        let grant = Grant::Workspace(
            workspace,
            Access::Tab {
                grant: "fixture".into(),
                share,
            },
        );
        for op in [
            Op::SetOverlay {
                tab: tab.clone(),
                revision: 1,
                items: vec![OverlayItem {
                    r#ref: "e1".into(),
                    badge: None,
                    outline: true,
                }],
            },
            Op::ClearOverlay { tab },
        ] {
            let dispatch = Dispatch::default();
            let (reply, _) = service.run_op(&grant, 1, op, &dispatch).await;
            assert_eq!(reply.unwrap_err().code, ErrorCode::Forbidden);
            assert!(!dispatch.reached.into_inner());
        }
    }

    #[tokio::test]
    async fn only_the_persons_windows_read_notes_and_drive_as_the_page_is() {
        use super::{Access, Op, Service, WorkspaceEngine};
        use clast_browser_engine_fake::FakeEngine;

        let files = tempfile::tempdir().unwrap();
        let (service, _) = Service::new(FakeEngine, files.path().to_path_buf());
        let created = service.create_workspace(Some(WorkspaceEngine::Chromium), None);
        let super::Reply::Workspace { workspace, .. } = created.await.unwrap() else {
            panic!("expected a workspace");
        };
        let entry = service.find_session(&workspace).await.unwrap();
        let ack = Op::NoteAck { note: "n1".into() };
        let info = Op::TabInfo { tab: "t1".into() };
        let answer = Op::AnswerDialog {
            tab: "t1".into(),
            accept: true,
            text: None,
        };
        let hides =
            |access| [&ack, &info, &answer].map(|op| Service::hides_in(&entry, &access, op));
        assert_eq!(hides(Access::Agent), [true, true, true]);
        assert_eq!(hides(Access::Feature("g".into())), [true, true, true]);
        assert_eq!(hides(Access::App("g".into())), [false, true, true]);
        assert_eq!(hides(Access::Owner), [true, false, true]);
        assert_eq!(hides(Access::Host), [false, false, false]);
        for op in [
            Op::NoteLink {
                notes: vec![],
                session: Some(workspace.clone()),
            },
            Op::NoteUnlink {
                note: "n1".into(),
                session: Some(workspace.clone()),
            },
        ] {
            assert!(Service::hides_in(&entry, &Access::Owner, &op));
            assert!(!Service::hides_in(&entry, &Access::App("g".into()), &op));
        }
    }

    #[tokio::test]
    async fn an_ack_refuses_a_note_handed_over_after_the_tab_grant_check() {
        use super::{Access, Dispatch, Grant, Op, Reply, Service, WorkspaceEngine, lock};
        use clast_browser_engine_fake::FakeEngine;

        let files = tempfile::tempdir().unwrap();
        let (service, _) = Service::new(FakeEngine, files.path().to_path_buf());
        let Reply::Workspace { workspace, .. } = service
            .create_workspace(Some(WorkspaceEngine::Chromium), None)
            .await
            .unwrap()
        else {
            panic!("expected a workspace")
        };
        let entry = service.find_session(&workspace).await.unwrap();
        let host = Grant::Workspace(entry.clone(), Access::Host);
        let dispatch = Dispatch::default();
        let (opened, _) = service
            .run_op(
                &host,
                0,
                Op::OpenTab {
                    url: Some("http://fixture.test/a".into()),
                },
                &dispatch,
            )
            .await;
        let Reply::Tab { tab } = opened.unwrap() else {
            panic!("expected a tab")
        };
        let (pinned, _) = service
            .run_op(
                &host,
                0,
                Op::NoteCreate {
                    tab: tab.clone(),
                    r#ref: "e1".into(),
                    revision: 1,
                    text: "Make it taller".into(),
                    screenshot: false,
                    group: None,
                },
                &dispatch,
            )
            .await;
        let Reply::Note(note) = pinned.unwrap() else {
            panic!("expected a note")
        };
        let mut share = lock(&entry.tabs).share_scope(&tab);
        {
            let mut store = lock(&entry.notes);
            let handover = store.handover(&tab);
            share.notes_after = store.hand_over(&handover).0;
        }
        let agent = Grant::Workspace(
            entry.clone(),
            Access::Tab {
                grant: "fixture".into(),
                share,
            },
        );
        let ack = Op::NoteAckAt {
            note: note.note,
            request_revision: 2,
        };
        assert!(agent.tab_scope().unwrap().allows(&ack, None));
        {
            let mut store = lock(&entry.notes);
            let handover = store.handover(&tab);
            store.hand_over(&handover);
        }
        let (result, _) = service.run_op(&agent, 1, ack, &Dispatch::default()).await;
        assert_eq!(
            result.unwrap_err().code,
            clast_browser_protocol::ErrorCode::Forbidden
        );
    }

    /// Its call ran, so the reply stays, without the page's text.
    #[tokio::test]
    async fn a_reply_about_a_tab_that_closed_since_hides_its_text() {
        use super::{Access, Dispatch, Grant, Op, Reply, Service, Shown, WorkspaceEngine};
        use clast_browser_engine_fake::FakeEngine;
        use clast_browser_protocol::{Dialog, DialogKind, Untrusted};

        let files = tempfile::tempdir().unwrap();
        let (service, _) = Service::new(FakeEngine, files.path().to_path_buf());
        let created = service.create_workspace(Some(WorkspaceEngine::Chromium), None);
        let Reply::Workspace { workspace, .. } = created.await.unwrap() else {
            panic!("expected a workspace");
        };
        let entry = service.find_session(&workspace).await.unwrap();
        let agent = Grant::Workspace(entry.clone(), Access::Agent);
        let open = Op::OpenTab { url: None };
        let (opened, _) = (service.run_op(&agent, 0, open, &Dispatch::default())).await;
        let Reply::Tab { tab } = opened.unwrap() else {
            panic!("expected an open tab");
        };
        let (_, context) = entry.binding.lock().await.context.clone().unwrap();
        for (tab, text) in [(&*tab, "Your code"), ("t99", "[secret]")] {
            let mut reply = Reply::DialogOpen {
                dialog: Dialog {
                    kind: DialogKind::Alert,
                    message: Untrusted {
                        origin: "http://a".into(),
                        nonce: "n".into(),
                        text: "Your code".into(),
                    },
                    default_prompt: None,
                },
            };
            let shown = Shown::new(&entry, &context, 0, tab, true);
            super::hide_held(Some(&shown), &mut reply).await;
            let Reply::DialogOpen { dialog } = reply else {
                unreachable!("the same reply")
            };
            assert_eq!(dialog.message.text, text);
            let (_, url) = shown.address("http://a/").await;
            assert_eq!(url == "[secret]", text == "[secret]", "{url}");
        }
    }

    #[test]
    fn driven_watch_uses_the_stream_during_a_clip_drag() {
        let mut open = super::Open::default();
        assert!(!open.needs_viewport_snapshot(false));
        assert!(open.needs_viewport_snapshot(true));
        open.pressed = Some([110., 108.]);
        assert!(!open.needs_viewport_snapshot(true));
        open.pressed = None;
        assert!(open.needs_viewport_snapshot(true));
    }

    #[tokio::test]
    async fn disconnect_cancels_the_picker_but_drains_an_in_flight_crop() {
        let closed = std::future::ready;
        let picking = std::future::pending::<()>();
        assert_eq!(super::await_clip(true, picking, closed(())).await, None);
        let delayed = async {
            tokio::task::yield_now().await;
            "compositor restored"
        };
        assert_eq!(
            super::await_clip(false, delayed, closed(())).await,
            Some("compositor restored")
        );
    }

    use super::{
        Activity, Arc, Duration, ErrorBody, Event, Instant, Kind, MAX_EVENT_URL, Notice, Pipe,
        Stream, client_tab, engine_tab, finish, lock, origin, prune, streamed_notice, take_line,
    };

    #[test]
    fn workspace_engine_defaults_by_platform_and_explicit_choice_wins() {
        use super::{WorkspaceEngine, resolve_workspace_engine};
        assert_eq!(
            resolve_workspace_engine(None, true),
            WorkspaceEngine::Webkit
        );
        assert_eq!(
            resolve_workspace_engine(None, false),
            WorkspaceEngine::Chromium
        );
        assert_eq!(
            resolve_workspace_engine(Some(WorkspaceEngine::Chromium), true),
            WorkspaceEngine::Chromium
        );
        assert_eq!(
            resolve_workspace_engine(Some(WorkspaceEngine::Webkit), false),
            WorkspaceEngine::Webkit
        );
    }

    #[test]
    fn a_streamed_reload_notice_has_a_bounded_url() {
        let url = format!("http://a/#{}", "é".repeat(1 << 20));
        let notice = Notice::Reloaded {
            tab: "t1".into(),
            url,
        };
        let Notice::Reloaded { url: cut, .. } = streamed_notice(&notice) else {
            unreachable!()
        };
        assert!(cut.len() <= MAX_EVENT_URL + 4, "{} bytes", cut.len());
        assert_eq!(streamed_notice(&Notice::Restarted), Notice::Restarted);
    }

    /// A crash announced late, after the next browser began to feed the
    /// stream, neither cuts that feed off nor follows its events (Codex
    /// review on #673).
    #[test]
    fn a_late_exit_of_an_old_browser_leaves_the_new_one_alone() {
        let stream = Stream::new();
        let mut events = stream.sender.subscribe();
        let opened = |tab: &str| Event::TabOpened {
            tab: tab.into(),
            identity: None,
        };
        let exited = Event::BrowserExited { crashed: true };

        stream.start_feed(1);
        stream.feed(1, opened("t1"), false);
        stream.end_feed(1, exited.clone());
        stream.feed(1, opened("t2"), false);
        assert_eq!(events.try_recv().unwrap().event, opened("t1"));
        let exit = events.try_recv().unwrap();
        assert_eq!((exit.event, exit.exit), (exited.clone(), Some(1)));
        assert!(
            events.try_recv().is_err(),
            "nothing of browser 1 after its exit"
        );

        stream.start_feed(3);
        stream.end_feed(2, exited.clone());
        stream.feed(3, opened("t1@2"), false);
        assert_eq!(events.try_recv().unwrap().event, opened("t1@2"));
        assert!(events.try_recv().is_err(), "the late exit sent nothing");
    }

    /// #836: a tab's close that a lag behind the engine dropped still ends
    /// its claim, and the claimant hears it.
    #[tokio::test]
    async fn a_close_lost_to_an_engine_lag_still_ends_its_claim() {
        use clast_browser_engine::{Context as _, EVENT_BUFFER};
        use clast_browser_engine_fake::FakeContext;
        let context = Arc::new(FakeContext::default());
        let from = context.events().unwrap();
        let stream = Stream::new();
        stream.start_feed(1);
        let mut events = stream.sender.subscribe();
        let kept = context.open_tab(None).await.unwrap();
        let gone = context.open_tab(None).await.unwrap();
        stream.claims.register(1, "agent".into());
        stream.claims.claim(1, &kept.0).unwrap();
        stream.claims.claim(1, &gone.0).unwrap();
        // The close, then enough loads to push it out of the engine's
        // buffer, all before the forwarder reads anything.
        context.close_tab(&gone).await.unwrap();
        for i in 0..EVENT_BUFFER {
            context
                .navigate(&kept, &format!("http://a/{i}"))
                .await
                .unwrap();
        }

        let pipe = Pipe {
            context: Arc::downgrade(&context),
            to: stream.clone(),
            feed: (1, 0),
            nonce: String::new(),
        };
        let task = tokio::spawn(pipe.run(from));
        let closed = Event::TabClosed {
            tab: gone.0.clone(),
        };
        let heard = tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                if let Ok(r) = events.recv().await
                    && r.event == closed
                {
                    return;
                }
            }
        });
        heard.await.expect("the lost close is recorded");
        task.abort();
        assert!(
            stream.claims.take_closed(1, &gone.0),
            "its claimant hears it"
        );
        assert!(
            stream.claims.holds(1, &kept.0),
            "the open tab stays claimed"
        );
    }

    /// A pick's end that a lag behind the engine dropped still disarms the
    /// tab; a pick still running stays armed.
    #[tokio::test]
    async fn a_pick_end_lost_to_an_engine_lag_still_disarms_the_tab() {
        use clast_browser_engine::{Context as _, EVENT_BUFFER};
        use clast_browser_engine_fake::FakeContext;
        // Through the wrapper the service runs, so the query is forwarded.
        let context = Arc::new(super::Ctx::Local(FakeContext::default()));
        let from = context.events().unwrap();
        let stream = Stream::new();
        stream.start_feed(1);
        let ended = context.open_tab(Some("http://a/pending")).await.unwrap();
        let running = context.open_tab(Some("http://a/pending")).await.unwrap();
        let busy = context.open_tab(None).await.unwrap();
        for tab in [&ended, &running] {
            context.pick_start(tab).await.unwrap();
            let id = stream.pickers.arm(7, &tab.0).unwrap();
            stream.pickers.started(&tab.0, id);
        }
        // The cancel, then enough loads to push it out of the engine's
        // buffer, all before the forwarder reads anything.
        context.pick_cancel(&ended).await.unwrap();
        for i in 0..EVENT_BUFFER {
            context
                .navigate(&busy, &format!("http://a/{i}"))
                .await
                .unwrap();
        }

        let pipe = Pipe {
            context: Arc::downgrade(&context),
            to: stream.clone(),
            feed: (1, 0),
            nonce: String::new(),
        };
        let task = tokio::spawn(pipe.run(from));
        let disarmed = async {
            while stream.pickers.is_armed(&ended.0) {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        };
        tokio::time::timeout(Duration::from_secs(5), disarmed)
            .await
            .expect("the ended pick is disarmed");
        task.abort();
        assert!(
            stream.pickers.is_armed(&running.0),
            "the running pick stays"
        );
    }

    #[test]
    fn pruning_keeps_each_workspaces_newest_traces_only() {
        let dir = tempfile::tempdir().unwrap();
        let names = |dir: &std::path::Path| {
            let mut n: Vec<_> = std::fs::read_dir(dir)
                .unwrap()
                .map(|e| e.unwrap().file_name().into_string().unwrap())
                .collect();
            n.sort();
            n
        };
        let kept = Kind::Trace.kept();
        for i in 0..kept + 4 {
            let t = std::time::SystemTime::UNIX_EPOCH + std::time::Duration::from_secs(i as u64);
            let f =
                std::fs::File::create(dir.path().join(format!("trace-w1-{i:02}.json"))).unwrap();
            f.set_modified(t).unwrap();
        }
        std::fs::File::create(dir.path().join("trace-w10-00.json")).unwrap();
        // A file still being written is not a finished trace.
        std::fs::File::create(dir.path().join("trace-w1-00.partial")).unwrap();
        prune(dir.path(), Kind::Trace, "w1").unwrap();
        let left = names(dir.path());
        assert_eq!(left.len(), kept + 2, "{left:?}");
        assert_eq!(left[0], "trace-w1-00.partial");
        assert_eq!(left[1], "trace-w1-04.json", "the oldest four are gone");
        assert!(left.contains(&"trace-w10-00.json".to_owned()));
    }

    /// A stop whose client hung up keeps counting as in flight until it
    /// ends, so the idle exit cannot stop the browser under it (Codex
    /// review on #639).
    #[tokio::test]
    async fn a_detached_stop_counts_as_in_flight() {
        let activity = Arc::new(std::sync::Mutex::new(Activity {
            in_flight: 0,
            last: Instant::now(),
        }));
        let (release, released) = tokio::sync::oneshot::channel::<()>();
        let mut call = Box::pin(finish(&activity, async move {
            let _ = released.await;
            Ok::<_, ErrorBody>(())
        }));
        let waker = std::task::Waker::noop();
        let polled = call
            .as_mut()
            .poll(&mut std::task::Context::from_waker(waker));
        assert!(polled.is_pending());
        drop(call);
        assert_eq!(lock(&activity).in_flight, 1, "the stop still runs");

        release.send(()).unwrap();
        let deadline = Instant::now() + Duration::from_secs(1);
        while lock(&activity).in_flight != 0 {
            assert!(Instant::now() < deadline, "the stop never ended");
            tokio::task::yield_now().await;
        }
    }

    /// A host's multi-MiB reply arrives in small reads; framing it takes one
    /// scan of the bytes, not one per read.
    #[test]
    fn a_long_line_in_small_reads_is_framed_in_one_pass() {
        let mut line = vec![b'x'; 8 << 20];
        line.push(b'\n');
        line.extend_from_slice(b"next\n");
        let (mut buf, mut scanned, mut lines) = (Vec::new(), 0, Vec::new());
        let started = Instant::now();
        for chunk in line.chunks(8 << 10) {
            buf.extend_from_slice(chunk);
            while let Some(l) = take_line(&mut buf, &mut scanned) {
                lines.push(l.len());
            }
        }
        assert_eq!(lines, [(8 << 20) + 1, 5]);
        assert!(buf.is_empty());
        let took = started.elapsed();
        assert!(took < Duration::from_millis(500), "framing took {took:?}");
    }

    #[test]
    fn tab_ids_name_the_browser_they_belong_to() {
        assert_eq!(client_tab("t1".into(), 0), "t1");
        assert_eq!(client_tab("t1".into(), 2), "t1@2");
        assert_eq!(engine_tab("t1", 0).as_deref(), Some("t1"));
        assert_eq!(engine_tab("t1@2", 2).as_deref(), Some("t1"));
        for (old, epoch) in [("t1", 1), ("t1@1", 2), ("t1@2", 0), ("t1@x", 0)] {
            assert_eq!(engine_tab(old, epoch), None, "{old} in epoch {epoch}");
        }
    }

    #[test]
    fn origin_keeps_scheme_host_and_port_only() {
        assert_eq!(
            origin("http://127.0.0.1:4321/a?b#c"),
            "http://127.0.0.1:4321"
        );
        assert_eq!(origin("about:blank"), "about:blank");
        assert_eq!(origin("javascript://free text here"), "unknown");
    }
}
