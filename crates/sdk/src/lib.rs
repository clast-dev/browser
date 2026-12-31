//! Client for the clast browser service (0.x).
//!
//! The core is always there: finding and starting the service
//! ([`Endpoint`]), workspaces and joining one, capabilities, tabs,
//! navigation, input, dialogs, snapshots, screenshots, the viewport, events
//! and the element picker. With the default features:
//!
//! ```no_run
//! # async fn demo() -> Result<(), clast_browser_sdk::Error> {
//! use clast_browser_sdk::{Client, Endpoint};
//! let endpoint = Endpoint::from_env()?;
//! endpoint.ensure_service().await?;
//! let token = endpoint.workspace_token().await?;
//! let mut ws = Client::connect(&endpoint.socket, &token).await?;
//! let tab = ws.open_tab(Some("https://example.com")).await?;
//! let snap = ws.snapshot(&tab).await?;
//! println!("{}", snap.content.marked());
//! let png = ws.screenshot(&tab).await?.png;
//! # let _ = png; Ok(()) }
//! ```
//!
//! `examples/sdk-outside` in the repository builds this as a project of its
//! own and clicks a button too; CI runs it. `examples/bug-reporter` is a
//! whole feature: a pick, a badge that survives a reload, and its own MCP
//! server.
//!
//! Everything else is an optional module: a Cargo feature, off by default,
//! reached through its own handle on [`Client`].
//!
//! | Feature          | Handle                  | What it holds                                                     |
//! | ---------------- | ----------------------- | ----------------------------------------------------------------- |
//! | `browser`        | `client.browser()`      | The person's side: drive and take over a tab, settings, sessions, history, spaces, who joins; watching a tab is `Watch::open`, a service on another machine `RemoteEndpoint` |
//! | `recording`      | `client.recording()`    | Recordings and performance traces                                 |
//! | `compare`        | `compare_screenshots`   | Compare local screenshot PNGs                                      |
//! | `inspect`        | `client.inspect()`      | Elements, console, network, page scripts and site brief           |
//! | `automation`     | `client.automation()`   | Workflows, saved workflows, the journal and action receipts       |
//! | `signin`         | `client.signin()`       | Site sign-in and saved-login fill                                 |
//! | `anchors`        | `client.anchors()`      | Saving a picked element and finding it again                      |
//! | `overlay`        | `client.overlay()`      | A feature's own badges and outlines on elements                   |
//! | `unstable-notes` | `client.notes()`        | Notes; changes without notice until notes leave the SDK           |
//!
//! A new method enters the core only if it needs the engine or the service
//! and more than one module needs it (`tests/surface.rs` enforces the
//! split). An app that shows a workspace's tabs itself serves them through
//! [`host`].

use std::path::{Path, PathBuf};
use std::time::Duration;

#[cfg(feature = "anchors")]
mod anchors;
#[cfg(feature = "automation")]
mod automation;
#[cfg(feature = "browser")]
mod bridge;
#[cfg(feature = "browser")]
mod browser;
#[cfg(feature = "compare")]
mod capture_store;
#[cfg(feature = "compare")]
mod compare;
mod endpoint;
pub mod host;
#[cfg(feature = "inspect")]
mod inspect;
#[cfg(feature = "browser")]
mod local;
#[cfg(feature = "unstable-notes")]
mod notes;
#[cfg(feature = "overlay")]
mod overlay;
#[cfg(feature = "recording")]
mod recording;
#[cfg(feature = "browser")]
mod remote;
#[cfg(feature = "signin")]
mod signin;
mod site_brief;
mod start;
mod unit;
mod v4;
#[cfg(feature = "anchors")]
pub use anchors::Anchors;
#[cfg(feature = "automation")]
pub use automation::{Automation, Evidence, SavedWorkflow};
#[cfg(feature = "browser")]
pub use bridge::BridgeOptions;
#[cfg(feature = "browser")]
pub use browser::AppHost;
#[cfg(feature = "browser")]
pub use browser::Browser;
#[cfg(feature = "compare")]
pub use capture_store::{CaptureStore, SavedDifference, SavedScreenshot};
pub use clast_browser_protocol::settings;
pub use clast_browser_protocol::{
    AppAnswer, AppRequestEnd, AppWant, Download, DownloadState, FileActivity, FileOutcome,
};
pub use clast_browser_protocol::{
    BriefAction, BriefElement, BriefEndpoint, BriefField, BriefGap, BriefSource, BriefType,
    SiteBrief,
};
#[cfg(feature = "compare")]
pub use compare::{ChangedRectangle, ScreenshotComparison, compare_screenshots};
pub use endpoint::{
    Endpoint, HostedTokens, parse_workspace_engine, session_key, session_wait_from_env,
    unattended_engine, unattended_from_env, workspace_engine_from_env,
};
#[cfg(feature = "inspect")]
pub use inspect::Inspector;
#[cfg(feature = "browser")]
pub use local::LocalEndpoint;
#[cfg(feature = "unstable-notes")]
pub use notes::Notes;
#[cfg(feature = "overlay")]
pub use overlay::{Overlay, OverlayItem, OverlayPlacement};
#[cfg(feature = "recording")]
pub use recording::{Recorder, describe_recording, describe_trace};
#[cfg(feature = "browser")]
pub use remote::{AnyEndpoint, RemoteEndpoint};
#[cfg(feature = "signin")]
pub use signin::{LoginFill, Signin, SiteSignin, describe_login_fill, describe_site_signin};
pub use site_brief::describe_site_brief;
pub use start::{Ensured, serve_args, socket_locked};
pub use v4::{MultiplexClient, MultiplexReply, MultiplexResponse};

use base64::Engine as _;
use clast_browser_os::local::{ReadHalf, Stream, WriteHalf};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

pub use clast_browser_protocol::WatchedDialog;
pub use clast_browser_protocol::{
    AccessibilityFinding, AccessibilityReport, AccessibilityRule, AccessibilitySkip,
    AccessibilitySkipReason, MAX_ACCESSIBILITY_ITEMS,
};
pub use clast_browser_protocol::{AgentMark, TabAgent};
pub use clast_browser_protocol::{AnchorLookup, ElementAnchor};
pub use clast_browser_protocol::{
    Area, Bounds, CaptureGeometry, Condition, ConsoleLog, ConsoleMessage, Contributor, Dialog,
    DialogKind, ErrorBody, ErrorCode, Event, EvidenceHandle, EvidenceKind, Extracted, FailedStep,
    GrantEntry, JoinEnd, JoinRole, JoinScope, Joinable, Level, LoadState, LoadTimings, LongTask,
    MAX_EXTRACT_BYTES, MAX_SLEEP_MS, MarkerOutline, NetworkLog, NetworkRequest, Note, NoteAnswer,
    NoteCapture, NoteCaptureTarget, NoteImage, NoteMarkers, NotePick, NoteRound, NoteStatus,
    Notice, Provenance, Recording, ResponseBody, Role, SessionInfo, SessionState, Snapshot,
    SnapshotScope, Step, Target, TraceSummary, Untrusted, Usage, WORKFLOW_DEADLINE_MS,
    WorkflowReport, WorkflowStep, WorkspaceEngine, same_page,
};
pub use clast_browser_protocol::{BUILD_ID, BrowserMode, CloseReason, ReplyIdentity};
pub use clast_browser_protocol::{BrowserStats, ProcessStats, SessionStats, Stats, TabStats};
pub use clast_browser_protocol::{
    Capability, CertificateHosts, ColorScheme, DeviceEmulation, MAX_KBPS, MAX_LATENCY_MS,
    MediaFeatures, NetworkConditions, NetworkState, Op, ReducedMotion, Reply, Touch, UserAgent,
    Viewport, WorkspaceCapabilities,
};
use clast_browser_protocol::{ClientMessage, Outcome, PROTOCOL_VERSION, ServerMessage};
pub use clast_browser_protocol::{Compared, SNAPSHOT_START, WholeReason};
pub use clast_browser_protocol::{
    CookieSameSite, LoginField, SigninEntry, SigninKind, SigninScope, SiteCookie, TestSignIn,
};
pub use clast_browser_protocol::{
    DRIVE_KEYS, DriveInput, FrameFormat, MAX_DRIVE_SCALE, Popup, PopupOption, Press,
};
pub use clast_browser_protocol::{DevServer, DevServerProject};
pub use clast_browser_protocol::{
    ElementPlace, FindBy, Inspected, SelectorCandidate, SelectorMatches,
};
pub use clast_browser_protocol::{ElementShot, Gesture, InputPath, Origin, Unit};
pub use clast_browser_protocol::{
    FormField, FormFile, NamedValue, NetworkMessage, NetworkMessages, REDACTED, RequestBody,
    RequestDetails, RequestStep, RequestTiming, ScriptPosition,
};
pub use clast_browser_protocol::{HistoryEntry, Initiator};
pub use clast_browser_protocol::{
    JournalAgent, JournalCondition, JournalCursor, JournalDay, JournalEvent, JournalOutcome,
    JournalStep, JournalTarget,
};
pub use clast_browser_protocol::{
    MAX_ACTION_ID, MAX_RECEIPTS, RECEIPT_TTL_MS, Receipt, ReceiptState,
};
pub use clast_browser_protocol::{MAX_SECRET_BYTES, MAX_SECRETS, SECRET_MARK, SecretValue, Text};
pub use clast_browser_protocol::{MAX_SESSION_WAIT, WaitingSession};
pub use clast_browser_protocol::{
    MockResponse, ModifyRequest, PAGE_SCRIPT_DEFAULT_TIMEOUT_MS, PAGE_SCRIPT_MAX_TIMEOUT_MS,
    PAGE_SCRIPT_MIN_TIMEOUT_MS, PageScriptOutcome, PageScriptResult, REQUEST_RULE_FORM,
    RequestAction, RequestRule, RequestRules, RuleInfo, RuleKind,
};
pub use clast_browser_protocol::{PageScripts, Script, ScriptMatch, ScriptSource, ScriptsQuery};
pub use clast_browser_protocol::{
    PermissionState, SETUP_ITEM_FORM, SetupCookie, SetupInfo, SetupItem, SetupKind, SetupLocation,
    SetupPermission, SetupScript, SetupStorage, TestSetup,
};
pub use clast_browser_protocol::{
    VIEWPORT_PRESETS, ViewportPreset, parse_viewport, viewport_choice, viewport_preset,
};
pub use clast_browser_protocol::{exe_build, older_build};
use v4::MuxStream;

pub use clast_browser_protocol::{
    AgentContext, AgentInfo, PeerProcess, PidCheck, SESSION_COLORS, SILHOUETTES, SessionIdentity,
};
pub use clast_browser_protocol::{
    HUMAN_DETAIL_MAX, HumanReason, HumanRequestEnd, HumanRequestInfo,
};

/// This process as [`Client::report_context`] reports it: `client`, its
/// pid and working directory, the git worktree and branch it runs in, and
/// `CLAST_BROWSER_AGENT_LABEL`.
pub fn agent_context(client: &str) -> AgentContext {
    let git = |args: &[&str]| {
        let out = std::process::Command::new("git")
            .args(args)
            .stderr(std::process::Stdio::null())
            .output()
            .ok()?;
        let text = String::from_utf8(out.stdout).ok()?;
        let text = text.trim();
        (out.status.success() && !text.is_empty()).then(|| text.to_owned())
    };
    let label = std::env::var("CLAST_BROWSER_AGENT_LABEL")
        .ok()
        .filter(|l| !l.trim().is_empty());
    AgentContext {
        client: Some(client.to_owned()),
        pid: Some(std::process::id()),
        cwd: std::env::current_dir()
            .ok()
            .and_then(|d| d.into_os_string().into_string().ok()),
        worktree: git(&["rev-parse", "--show-toplevel"]),
        branch: git(&["symbolic-ref", "--short", "-q", "HEAD"]),
        label,
    }
}

/// A fresh action id for [`Client::set_action`]: 128 random bits as hex.
pub fn new_action_id() -> String {
    let mut bytes = [0u8; 16];
    getrandom::fill(&mut bytes).expect("system randomness");
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

/// This process's working directory as the project a join request
/// reports ([`Client::request_join_from`]); `None` when it is unreadable,
/// not UTF-8, or longer than a project may be.
pub fn working_project() -> Option<String> {
    let dir = std::env::current_dir()
        .ok()?
        .into_os_string()
        .into_string()
        .ok()?;
    let plain = !dir.chars().any(char::is_control) && dir.chars().count() <= 1024;
    plain.then_some(dir)
}

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("socket: {0}")]
    Io(#[from] std::io::Error),
    /// This process cannot use a local file, such as one to upload that is
    /// missing, unreadable, not a regular file or too large, or one that
    /// starting or installing the service has to write. An open connection
    /// still works.
    #[error("{}: {source}", .path.display())]
    File {
        path: PathBuf,
        source: std::io::Error,
    },
    #[error("protocol: {0}")]
    Protocol(String),
    /// The service refused the connection (bad token, version).
    #[error("rejected: {0:?}")]
    Rejected(ErrorBody),
    /// The service ran the request and it failed, or this client refused it
    /// with the same code before it sent anything.
    #[error("{:?}: {}", .0.code, .0.message)]
    Service(ErrorBody),
    /// The call ran and opened a modal dialog, so it did not wait for it to
    /// close ([`Reply::DialogOpen`]); whatever it would have returned is
    /// lost. Answer with [`Client::answer_dialog`]. Later changes to the
    /// tab fail with [`ErrorCode::DialogOpen`] until then.
    #[error("the call opened a {:?} dialog", .0.kind)]
    DialogOpened(Box<Dialog>),
    /// The `clast-browser` to start the service from is missing, too old,
    /// does not run on this machine or speaks another protocol. The message
    /// names the file and the fix.
    #[error("{0}")]
    Binary(String),
    /// There is no connection to the service on another machine
    /// (`RemoteEndpoint`, feature `browser`). The message names the machine,
    /// the reason and the fix.
    #[error("{message}")]
    Remote {
        reason: RemoteFailure,
        message: String,
    },
}

/// What is missing for a connection to a service on another machine.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RemoteFailure {
    /// `ssh` could not run or reach the server.
    Ssh,
    /// The server, or a jump host, refused the sign-in, or it did not finish
    /// in time: a key can wait for the person. Trying again soon asks them
    /// again, and a server can block an address that is refused often.
    SignIn,
    /// The server has no `clast-browser` that a command over SSH can run.
    NoBrowser,
    /// The server's `clast-browser` is from before its `bridge` command.
    NoBridge,
    /// The service and this program have no protocol in common. The message
    /// says which of them to update.
    Protocol,
    /// The server's service did not start or answer.
    Service,
}

impl Error {
    pub fn code(&self) -> Option<ErrorCode> {
        match self {
            Error::Rejected(b) | Error::Service(b) => Some(b.code),
            Error::DialogOpened(_) => Some(ErrorCode::DialogOpen),
            _ => None,
        }
    }
}

pub type Result<T> = std::result::Result<T, Error>;

/// A watched tab's open dialog and whether this client can answer it.
#[derive(Debug, Clone, PartialEq)]
pub struct WatchedDialogState {
    pub dialog: Option<WatchedDialog>,
    pub driving: bool,
    /// The service accepts the right-click input on the wire. An engine
    /// without Drive support still refuses it with `Unsupported`.
    pub right_click: bool,
    /// The tab takes the middle button of [`Press`]. False from an older
    /// service, which would press the left one.
    pub middle_click: bool,
    /// The tab is loading another page that has not replaced this one yet:
    /// input to this one, and what is sent after it, waits until then.
    /// False from a service that does not say.
    pub opening: bool,
    /// The tab loads: as `opening`, or the page it shows has not finished.
    /// A service that does not say gives `opening`.
    pub loading: bool,
}

pub use clast_browser_protocol::{
    MAX_UPLOAD_BYTES, MAX_UPLOAD_CHUNK, MAX_UPLOAD_FILES, MAX_UPLOAD_STAGED,
};

/// A file for [`Client::upload`]: its name, type (empty for none) and
/// contents.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UploadSource {
    pub name: String,
    pub mime: String,
    pub bytes: Vec<u8>,
}

impl UploadSource {
    /// Reads a regular local file in this process, at most
    /// [`MAX_UPLOAD_BYTES`] of it: a larger file, or one that grows past
    /// that while read, is refused. The name is its file name, the type
    /// follows its extension.
    pub async fn read(path: &Path) -> Result<Self> {
        Self::read_at_most(path, MAX_UPLOAD_BYTES).await
    }

    /// [`UploadSource::read`], refusing more than `limit` bytes.
    async fn read_at_most(path: &Path, limit: u64) -> Result<Self> {
        use tokio::io::AsyncReadExt;
        let name = path
            .file_name()
            .and_then(|n| n.to_str())
            .ok_or_else(|| refused_file(path, "no file name"))?
            .to_owned();
        let unreadable = |e| file_error(path, e);
        let mut open = tokio::fs::OpenOptions::new();
        open.read(true);
        // A FIFO with no writer would block the open; regular files ignore
        // the flag.
        #[cfg(unix)]
        open.custom_flags(libc::O_NONBLOCK);
        let file = open.open(path).await.map_err(unreadable)?;
        if !file.metadata().await.map_err(unreadable)?.is_file() {
            return Err(refused_file(path, NOT_REGULAR));
        }
        let mut bytes = Vec::new();
        let mut file = file.take(limit + 1);
        file.read_to_end(&mut bytes).await.map_err(unreadable)?;
        if bytes.len() as u64 > limit {
            return Err(refused_file(path, &format!("more than {limit} bytes")));
        }
        Ok(Self {
            mime: mime_of(&name).to_owned(),
            bytes,
            name,
        })
    }
}

const NOT_REGULAR: &str = "not a regular file";

fn file_error(path: &Path, source: std::io::Error) -> Error {
    let path = path.to_owned();
    Error::File { path, source }
}

/// A file that can be read and still not be uploaded.
fn refused_file(path: &Path, why: &str) -> Error {
    file_error(path, std::io::Error::other(why))
}

/// Refuses an upload the service could not stage, before anything is sent
/// or read.
fn check_upload_size(files: usize, total: u64) -> Result<()> {
    if files == 0 || files > MAX_UPLOAD_FILES {
        let e = format!("an upload sets 1 to {MAX_UPLOAD_FILES} files, not {files}");
        return Err(bad_request(e));
    }
    if total > MAX_UPLOAD_STAGED {
        let e = format!("the files have {total} bytes; at most {MAX_UPLOAD_STAGED} at once");
        return Err(bad_request(e));
    }
    Ok(())
}

fn bad_request(message: String) -> Error {
    let code = ErrorCode::BadRequest;
    Error::Service(ErrorBody { code, message })
}

/// The type of a file named `name`, by its extension; empty when unknown.
fn mime_of(name: &str) -> &'static str {
    let ext = name.rsplit_once('.').map(|(_, e)| e.to_ascii_lowercase());
    match ext.as_deref() {
        Some("txt") => "text/plain",
        Some("csv") => "text/csv",
        Some("html" | "htm") => "text/html",
        Some("json") => "application/json",
        Some("pdf") => "application/pdf",
        Some("zip") => "application/zip",
        Some("png") => "image/png",
        Some("jpg" | "jpeg") => "image/jpeg",
        Some("gif") => "image/gif",
        Some("webp") => "image/webp",
        Some("svg") => "image/svg+xml",
        _ => "",
    }
}

/// Options for creating a workspace. The default uses the service's saved
/// agent engine or the platform default.
#[derive(Debug, Clone, Copy, Default)]
#[non_exhaustive]
pub struct WorkspaceOptions {
    engine: Option<WorkspaceEngine>,
    auto_cleanup: bool,
    show_revealed_passwords: bool,
    private_test: bool,
    wait_ms: Option<u64>,
}

impl WorkspaceOptions {
    /// Selects an engine explicitly.
    pub fn new(engine: WorkspaceEngine) -> Self {
        Self {
            engine: Some(engine),
            ..Self::default()
        }
    }

    /// Ends the workspace once it has been settled for `sessions.keep_settled`.
    pub fn auto_cleanup(mut self) -> Self {
        self.auto_cleanup = true;
        self
    }

    /// Lets snapshots show password fields that the page has revealed as text.
    /// Use only with test accounts.
    pub fn show_revealed_passwords(mut self) -> Self {
        self.show_revealed_passwords = true;
        self
    }

    /// A private test workspace (#610): its agents never reach the person,
    /// and a session key resumes only another private test workspace.
    pub fn private_test(mut self) -> Self {
        self.private_test = true;
        self
    }

    /// Waits in line up to `wait`, at most [`MAX_SESSION_WAIT`], while the
    /// service is at its limit of sessions or memory, instead of failing at
    /// once with [`ErrorCode::OverBudget`] (#628). To leave the line, drop
    /// the client that asks.
    pub fn wait_for_room(mut self, wait: Duration) -> Self {
        self.wait_ms = Some(u64::try_from(wait.as_millis()).unwrap_or(u64::MAX));
        self
    }

    /// A private test workspace is always `mcp_auto`; it never shows
    /// revealed passwords.
    fn into_op(self, session_key: Option<&str>) -> Op {
        if self.private_test {
            return Op::CreatePrivateWorkspace {
                engine: self.engine,
                session_key: session_key.map(str::to_owned),
                wait_ms: self.wait_ms,
            };
        }
        Op::CreateWorkspace {
            engine: self.engine,
            provenance: (self.auto_cleanup || session_key.is_some()).then_some(Provenance::McpAuto),
            session_key: session_key.map(str::to_owned),
            wait_ms: self.wait_ms,
            show_revealed_passwords: self.show_revealed_passwords.then_some(true),
        }
    }
}

/// A workspace created by an owner connection; hand `token` to its agents.
/// `host_token` is the person's: it alone attaches as host, takes tabs
/// over and admits agents.
#[derive(Clone)]
pub struct WorkspaceGrant {
    pub workspace: String,
    pub token: String,
    pub host_token: String,
}

/// Leaves the tokens out: they are credentials.
impl std::fmt::Debug for WorkspaceGrant {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("WorkspaceGrant")
            .field("workspace", &self.workspace)
            .finish_non_exhaustive()
    }
}

/// A keyed workspace's agent token ([`Client::create_keyed_workspace`],
/// [`Client::resume_session`]).
#[derive(Clone)]
pub struct AgentGrant {
    pub workspace: String,
    pub token: String,
}

/// Leaves the token out: it is a credential.
impl std::fmt::Debug for AgentGrant {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AgentGrant")
            .field("workspace", &self.workspace)
            .finish_non_exhaustive()
    }
}

/// From [`Client::list_joinable`].
#[derive(Debug, Clone)]
pub struct JoinableList {
    /// Whether any host app is connected to the service.
    pub host_connected: bool,
    pub workspaces: Vec<Joinable>,
    /// Whether the service knows [`Client::request_own_space`].
    pub own_spaces: bool,
    /// Whether the service knows [`Client::request_feature_join`].
    pub features: bool,
}

/// An approved join from [`Client::request_join`]: connect with `token`.
#[derive(Clone)]
pub struct JoinGrant {
    pub workspace: String,
    pub grant: String,
    pub token: String,
}

impl std::fmt::Debug for JoinGrant {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("JoinGrant")
            .field("workspace", &self.workspace)
            .field("grant", &self.grant)
            .finish_non_exhaustive()
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct Tab(pub String);

#[derive(Debug, Clone)]
pub struct TabInfo {
    pub url: String,
    pub title: Untrusted,
    pub revision: u64,
    pub can_go_back: bool,
    pub can_go_forward: bool,
    /// The page crashed and the tab has loaded none since: calls that need it
    /// fail with [`ErrorCode::PageCrashed`]. Navigate or reload the tab.
    pub crashed: bool,
}

/// PNG bytes and the tab-local page revision they show.
#[derive(Debug, Clone)]
pub struct Screenshot {
    pub png: Vec<u8>,
    pub revision: u64,
    /// For an element screenshot: how the image maps onto the element's
    /// frame, and the observation to pass to [`Client::pointer_observed`].
    pub element: Option<ElementShot>,
    /// What a note image captured, when recorded by the service.
    pub note_capture: Option<NoteCapture>,
}

impl Screenshot {
    fn decode(
        png_base64: String,
        revision: u64,
        element: Option<ElementShot>,
        note_capture: Option<NoteCapture>,
    ) -> Result<Self> {
        let png = base64::engine::general_purpose::STANDARD
            .decode(png_base64)
            .map_err(|e| Error::Protocol(format!("screenshot: {e}")))?;
        Ok(Self {
            png,
            revision,
            element,
            note_capture,
        })
    }
}

/// One open tab from [`Client::list_tabs`] or `Browser::session_tabs`.
/// The title is page text.
#[derive(Debug, Clone)]
pub struct TabSummary {
    pub tab: Tab,
    pub incarnation: Option<String>,
    pub url: String,
    pub title: Untrusted,
    pub revision: u64,
    pub can_go_back: bool,
    pub can_go_forward: bool,
    /// The holder name of the agent that claimed the tab's notes.
    pub notes_claimed_by: Option<String>,
    /// With the host token: the joined agent that opened the tab or last
    /// acted in it, while its grant lasts.
    pub agent: Option<TabAgent>,
    /// With the host token: the agents that have the tab from a code, for it
    /// or for a tab whose page led to it.
    pub shared_with: Vec<TabAgent>,
    /// The tab whose page opened this one, by a link or `window.open`;
    /// `None` for a tab a client opened.
    pub opener: Option<Tab>,
    /// As [`TabInfo::crashed`].
    pub crashed: bool,
    /// A page opened it for a press or key that asks for a tab behind the
    /// shown one: with ⌘ or Ctrl held or the middle button, without Shift.
    pub opened_behind: bool,
}

/// Which requests `Inspector::network` returns; the default is all of them.
#[derive(Debug, Clone, Copy, Default)]
pub struct NetworkFilter<'a> {
    /// Only requests whose URL contains this text.
    pub url_contains: Option<&'a str>,
    /// Only requests that got no response or an HTTP status of 400 or more.
    pub failed_only: bool,
    /// Only what came after this point (after, not because of it): a
    /// [`NetworkLog::cursor`] or the action id of a change in this tab
    /// ([`Client::set_action`]). Chromium only.
    pub since: Option<&'a str>,
    /// Only requests of this type (`document`, `fetch`, `websocket`) or
    /// method, in any case.
    pub resource_type: Option<&'a str>,
    pub method: Option<&'a str>,
}

/// Which messages `Inspector::network_messages` returns: the newest, as many
/// as the service's defaults allow.
#[derive(Debug, Clone, Copy, Default)]
pub struct MessageFilter<'a> {
    /// As [`NetworkFilter::since`].
    pub since: Option<&'a str>,
    pub limit: Option<u64>,
    /// Bytes of text, all messages together.
    pub max_bytes: Option<u64>,
}

/// The sequential SDK API. Use [Self::connect_negotiated] and
/// [Self::multiplex] to also run concurrent calls on the connection.
pub struct Client {
    transport: Transport,
    role: Role,
    /// A v3 call dropped mid-flight leaves its response on the wire.
    in_flight: bool,
    /// The notice that came with the last response, if any.
    notice: Option<Notice>,
    identity: Option<ReplyIdentity>,
    close_reason: Option<CloseReason>,
    /// The action id the next request carries ([`Client::set_action`]).
    action: Option<String>,
}

enum Transport {
    V3(Sequential),
    V4(MultiplexClient),
}

struct Sequential {
    reader: BufReader<ReadHalf>,
    writer: WriteHalf,
    next_id: u64,
    partial: Vec<u8>,
}

impl Sequential {
    async fn send(&mut self, msg: &ClientMessage) -> Result<()> {
        let mut line = serde_json::to_vec(msg).map_err(|e| Error::Protocol(e.to_string()))?;
        line.push(b'\n');
        self.writer.write_all(&line).await?;
        Ok(())
    }

    async fn send_request(&mut self, op: Op, action: Option<String>) -> Result<u64> {
        let id = self.next_id;
        self.next_id += 1;
        self.send(&ClientMessage::Request { id, action, op })
            .await?;
        Ok(id)
    }

    async fn read(&mut self) -> Result<Option<ServerMessage>> {
        // The partial line stays here if a caller drops a pending stream read.
        if self.reader.read_until(b'\n', &mut self.partial).await? == 0 && self.partial.is_empty() {
            return Ok(None);
        }
        let line = std::mem::take(&mut self.partial);
        serde_json::from_slice(&line).map(Some).map_err(|e| {
            let line = String::from_utf8_lossy(&line);
            Error::Protocol(format!("{e}: {line}"))
        })
    }
}

impl Client {
    /// Sends `action` with the next request, which must be a change
    /// (navigate, click, type, open_tab, workflow...), so the service keeps
    /// a receipt of what became of it. Should the reply be lost, ask any
    /// connection of the workspace with `Automation::receipt` (feature
    /// `automation`). Use a fresh [`new_action_id`] per change, and the same
    /// id to repeat one after [`ReceiptState::NotFound`] (see [`Receipt`]).
    /// [`NetworkFilter::since`] also takes the id.
    pub fn set_action(&mut self, action: impl Into<String>) {
        self.action = Some(action.into());
    }

    /// Connect using the sequential v3 protocol.
    pub async fn connect(socket: impl AsRef<Path>, token: &str) -> Result<Self> {
        let hello = ClientMessage::Hello {
            protocol: PROTOCOL_VERSION,
            token: token.to_owned(),
        };
        Self::open(socket, hello).await
    }

    /// Prefer v4. A service that explicitly rejects protocol 4 is retried
    /// with v3 on a fresh socket. [Self::multiplex] reports whether v4 was
    /// selected. The sequential methods work with either version.
    pub async fn connect_negotiated(socket: impl AsRef<Path>, token: &str) -> Result<Self> {
        let socket = socket.as_ref();
        match MultiplexClient::negotiate(socket, token).await? {
            Some(client) => Ok(Self::multiplexed(client)),
            None => Self::connect(socket, token).await,
        }
    }

    fn multiplexed(client: MultiplexClient) -> Self {
        let role = client.role().clone();
        Self::new(Transport::V4(client), role)
    }

    /// The multiplexing capability negotiated for this connection, if any.
    /// Clone the handle to keep using it independently of this client.
    pub fn multiplex(&self) -> Option<&MultiplexClient> {
        match &self.transport {
            Transport::V4(client) => Some(client),
            Transport::V3(_) => None,
        }
    }

    /// [`Client::connect`], then [`Client::report_context`]. A service from
    /// before #907 cannot read the report and closes the connection, so a
    /// failed report connects again without one.
    pub async fn connect_reporting(
        socket: impl AsRef<Path>,
        token: &str,
        context: AgentContext,
    ) -> Result<Self> {
        let socket = socket.as_ref();
        let mut client = Self::connect(socket, token).await?;
        match client.report_context(context).await {
            Ok(()) => Ok(client),
            Err(_) => Self::connect(socket, token).await,
        }
    }

    /// [`Client::connect_reporting`] for an unattended client (#610): the
    /// service welcomes it only with an agent token of a private test
    /// workspace, and refuses any other before the connection counts.
    pub async fn connect_private(
        socket: impl AsRef<Path>,
        token: &str,
        context: AgentContext,
    ) -> Result<Self> {
        let socket = socket.as_ref();
        let mut client = Self::hello_private(socket, token).await?;
        match client.report_context(context).await {
            Ok(()) => Ok(client),
            Err(_) => Self::hello_private(socket, token).await,
        }
    }

    /// [`Client::connect_private`] without reporting who is connecting.
    pub async fn hello_private(socket: impl AsRef<Path>, token: &str) -> Result<Self> {
        let hello = ClientMessage::PrivateHello {
            protocol: PROTOCOL_VERSION,
            token: token.to_owned(),
        };
        Self::open(socket, hello).await.map_err(|e| match e.code() {
            Some(ErrorCode::Forbidden) => Error::Rejected(ErrorBody {
                code: ErrorCode::Forbidden,
                message: "CLAST_BROWSER_TOKEN does not name a private test workspace, so an unattended client will not use it; unset it, or set it from `clast-browser workspace --unattended`".into(),
            }),
            _ => private_refusal(e),
        })
    }

    /// A connection with no token that may only list joinable workspaces
    /// ([`Client::list_joinable`]), open a window ([`Client::open_browser`])
    /// or ask to join ([`Client::request_join`]).
    pub async fn pair(socket: impl AsRef<Path>) -> Result<Self> {
        let hello = ClientMessage::Pair {
            protocol: PROTOCOL_VERSION,
        };
        Self::open(socket, hello).await
    }

    async fn open(socket: impl AsRef<Path>, hello: ClientMessage) -> Result<Self> {
        let (read, writer) = Stream::connect(socket).await?.into_split();
        let mut wire = Sequential {
            reader: BufReader::new(read),
            writer,
            next_id: 1,
            partial: Vec::new(),
        };
        wire.send(&hello).await?;
        let role = match wire.read().await? {
            Some(ServerMessage::Welcome { role }) => role,
            Some(ServerMessage::Rejected { error }) => return Err(Error::Rejected(error)),
            other => return Err(Error::Protocol(format!("expected welcome, got {other:?}"))),
        };
        Ok(Self::new(Transport::V3(wire), role))
    }

    fn new(transport: Transport, role: Role) -> Self {
        Self {
            transport,
            role,
            in_flight: false,
            notice: None,
            identity: None,
            close_reason: None,
            action: None,
        }
    }

    pub fn role(&self) -> &Role {
        &self.role
    }

    /// The peer after the welcome handshake. Before accept, an inherited
    /// listener on macOS can still identify its service manager.
    #[cfg(target_os = "macos")]
    pub fn peer_pid(&self) -> Option<u32> {
        match &self.transport {
            Transport::V3(wire) => {
                u32::try_from(wire.writer.as_ref().peer_cred().ok()?.pid()?).ok()
            }
            Transport::V4(client) => client.peer_pid(),
        }
    }

    /// The notice the last request's response carried, such as
    /// [`Notice::Reloaded`] when the tab had been unloaded and
    /// lost its page state. Cleared by every request and by this call.
    pub fn take_notice(&mut self) -> Option<Notice> {
        self.notice.take()
    }

    /// Identity from the last response, including a service error. Cleared
    /// when a new request starts. Older services may omit it.
    pub fn last_identity(&self) -> Option<&ReplyIdentity> {
        self.identity.as_ref()
    }

    /// The reason carried by the last response when its code is
    /// [`ErrorCode::TabClosed`].
    pub fn last_close_reason(&self) -> Option<CloseReason> {
        self.close_reason
    }

    /// Owner only: a new isolated workspace on the service's saved agent
    /// engine, or the platform default (WebKit on macOS and Chromium
    /// elsewhere). A WebKit grant has no client host token because the Mac
    /// app hosts it.
    pub async fn create_workspace(&mut self) -> Result<WorkspaceGrant> {
        self.create_workspace_on(WorkspaceOptions::default()).await
    }

    /// Owner only: a new workspace with the requested engine and settings.
    /// For [`WorkspaceEngine::Hosted`], connect with the grant's host token
    /// via [`host::Host::connect`]. Calls answer [`ErrorCode::HostUnavailable`]
    /// until a host connects. Firefox and WebKit grants have no host token.
    pub async fn create_workspace_on(
        &mut self,
        options: WorkspaceOptions,
    ) -> Result<WorkspaceGrant> {
        match self.request(options.into_op(None)).await? {
            Reply::Workspace {
                workspace,
                token,
                host_token,
            } => Ok(WorkspaceGrant {
                workspace,
                token,
                host_token,
            }),
            other => Err(unexpected(other)),
        }
    }

    /// Owner only: creates an auto-cleaned workspace for harness session
    /// `session_key` (#926). While a workspace with that key is active or
    /// settled, it resumes that workspace with its existing settings.
    /// Keyed workspaces cannot use [`WorkspaceEngine::Hosted`].
    pub async fn create_keyed_workspace(
        &mut self,
        session_key: &str,
        options: WorkspaceOptions,
    ) -> Result<AgentGrant> {
        match self.request(options.into_op(Some(session_key))).await? {
            Reply::Workspace {
                workspace, token, ..
            }
            | Reply::Resumed { workspace, token } => Ok(AgentGrant { workspace, token }),
            other => Err(unexpected(other)),
        }
    }

    /// Owner only: the active or settled workspace made for `session_key`,
    /// with one more agent token (earlier ones keep working); `None` when
    /// there is none (#926).
    pub async fn resume_session(&mut self, session_key: &str) -> Result<Option<AgentGrant>> {
        let op = Op::ResumeSession {
            session_key: session_key.to_owned(),
        };
        match self.request(op).await {
            Ok(Reply::Resumed { workspace, token }) => Ok(Some(AgentGrant { workspace, token })),
            Ok(other) => Err(unexpected(other)),
            Err(e) if e.code() == Some(ErrorCode::UnknownSession) => Ok(None),
            Err(e) => Err(e),
        }
    }

    /// Tells the service who this agent is (#907); [`agent_context`] gathers
    /// it. The service checks the pid against this connection's peer and
    /// picks the session's color and glyph itself.
    pub async fn report_context(&mut self, context: AgentContext) -> Result<()> {
        match self.request(Op::ReportContext { context }).await? {
            Reply::Done => Ok(()),
            other => Err(unexpected(other)),
        }
    }

    /// Pairing or host: workspaces open to join requests, most recently
    /// focused first.
    pub async fn list_joinable(&mut self) -> Result<JoinableList> {
        match self.request(Op::ListJoinable).await? {
            Reply::Joinable {
                host_connected,
                workspaces,
                own_spaces,
                features,
            } => Ok(JoinableList {
                host_connected,
                workspaces,
                own_spaces,
                features,
            }),
            other => Err(unexpected(other)),
        }
    }

    /// Pairing only: asks the Mac app, or the app registered in its place
    /// ([`host`]), to show a window without activating it. Check
    /// [`Self::list_joinable`] for when the window is ready. With neither the
    /// service answers [`ErrorCode::Unsupported`].
    pub async fn open_browser(&mut self) -> Result<()> {
        self.done(Op::OpenBrowser).await
    }

    /// Pairing only: asks the person to let `name` join `workspace`, and
    /// waits for the answer (at most about 60 s).
    pub async fn request_join(&mut self, workspace: &str, name: &str) -> Result<JoinGrant> {
        self.request_join_from(workspace, name, None).await
    }

    /// Claims a tab-share code on a pairing connection and connects with
    /// the resulting tab grant.
    pub async fn claim_tab(socket: impl AsRef<Path>, code: &str) -> Result<Self> {
        let socket = socket.as_ref();
        let grant = Self::pair(socket).await?.claim_tab_grant(code).await?;
        Self::connect(socket, &grant.token).await
    }

    /// Pairing only: claims a tab-share code and returns its tab grant, for
    /// a client that keeps the token to connect again later.
    pub async fn claim_tab_grant(&mut self, code: &str) -> Result<JoinGrant> {
        let op = Op::ClaimTab {
            code: clast_browser_protocol::SecretValue(code.to_owned()),
        };
        match self.request(op).await? {
            Reply::Joined {
                workspace,
                grant,
                token,
            } => Ok(JoinGrant {
                workspace,
                grant,
                token,
            }),
            _ => Err(Error::Protocol("expected a tab grant".into())),
        }
    }

    /// [`Self::request_join`], reporting the agent's `project` path: the
    /// person can approve it "always for this project", and a later request
    /// from the same project then joins with no prompt.
    pub async fn request_join_from(
        &mut self,
        workspace: &str,
        name: &str,
        project: Option<&str>,
    ) -> Result<JoinGrant> {
        self.join(workspace, name, project, false, JoinRole::Agent)
            .await
    }

    /// Pairing only: asks the person to let the feature `name`, a program
    /// that works with the agent's tabs, join `workspace`. Its grant
    /// connects as [`Role::Feature`] and sees the same tab ids as the
    /// workspace's agents. The person is always asked, also when agents
    /// join without asking. A service too old to know features would
    /// admit it as an agent, so it is not asked: [`ErrorCode::Unsupported`].
    pub async fn request_feature_join(&mut self, workspace: &str, name: &str) -> Result<JoinGrant> {
        match self.list_joinable().await {
            Ok(list) if list.features => {}
            Err(e) => return Err(e),
            Ok(_) => {
                return Err(Error::Service(ErrorBody {
                    code: ErrorCode::Unsupported,
                    message: "the running browser service is too old to let a feature join".into(),
                }));
            }
        }
        self.join(workspace, name, None, false, JoinRole::Feature)
            .await
    }

    /// Pairing only: asks, through the window `workspace`, for `project`'s
    /// own space: a workspace the Mac app hosts, with its own tabs and
    /// logins, which the project's agents get back whenever they ask. The
    /// person approves it as they do a join. [`JoinGrant::workspace`] is the
    /// space, or the window when the person chose that instead. A service
    /// too old to know spaces would offer the window, so it is not asked:
    /// [`ErrorCode::Unsupported`].
    pub async fn request_own_space(
        &mut self,
        workspace: &str,
        name: &str,
        project: &str,
    ) -> Result<JoinGrant> {
        self.knows_own_spaces().await?;
        self.join(workspace, name, Some(project), true, JoinRole::Agent)
            .await
    }

    /// Fails with [`ErrorCode::Unsupported`] on a service that would ignore
    /// `own_space`. One that old also refuses a host's `list_joinable`.
    async fn knows_own_spaces(&mut self) -> Result<()> {
        match self.list_joinable().await {
            Ok(list) if list.own_spaces => Ok(()),
            Err(e) if e.code() != Some(ErrorCode::Forbidden) => Err(e),
            _ => Err(Error::Service(ErrorBody {
                code: ErrorCode::Unsupported,
                message: "the running browser service is too old to give a project its own space"
                    .into(),
            })),
        }
    }

    async fn join(
        &mut self,
        workspace: &str,
        name: &str,
        project: Option<&str>,
        own_space: bool,
        role: JoinRole,
    ) -> Result<JoinGrant> {
        let op = Op::RequestJoin {
            workspace: workspace.to_owned(),
            name: name.to_owned(),
            project: project.map(str::to_owned),
            own_space,
            role,
        };
        match self.request(op).await? {
            Reply::Joined {
                workspace,
                grant,
                token,
            } => Ok(JoinGrant {
                workspace,
                grant,
                token,
            }),
            other => Err(unexpected(other)),
        }
    }

    pub async fn open_tab(&mut self, url: Option<&str>) -> Result<Tab> {
        match self
            .request(Op::OpenTab {
                url: url.map(str::to_owned),
            })
            .await?
        {
            Reply::Tab { tab } => Ok(Tab(tab)),
            other => Err(unexpected(other)),
        }
    }

    /// Current URL, title, revision and history availability. The title is
    /// page text.
    pub async fn tab_info(&mut self, tab: &Tab) -> Result<TabInfo> {
        match self.request(Op::TabInfo { tab: tab.0.clone() }).await? {
            Reply::TabInfo {
                url,
                title,
                revision,
                can_go_back,
                can_go_forward,
                crashed,
            } => Ok(TabInfo {
                url,
                title,
                revision,
                can_go_back,
                can_go_forward,
                crashed,
            }),
            other => Err(unexpected(other)),
        }
    }

    /// Ask which capabilities the caller's workspace supports.
    pub async fn workspace_capabilities(&mut self) -> Result<WorkspaceCapabilities> {
        self.request_capabilities(None).await
    }

    /// Ask which capabilities a named session supports. Owner only.
    pub async fn session_capabilities(&mut self, session: &str) -> Result<WorkspaceCapabilities> {
        self.request_capabilities(Some(session.to_owned())).await
    }

    async fn request_capabilities(
        &mut self,
        session: Option<String>,
    ) -> Result<WorkspaceCapabilities> {
        match self.request(Op::WorkspaceCapabilities { session }).await? {
            Reply::WorkspaceCapabilities(caps) => Ok(caps),
            other => Err(unexpected(other)),
        }
    }

    /// The workspace's open tabs, in the order they were opened.
    pub async fn list_tabs(&mut self) -> Result<Vec<TabSummary>> {
        self.request_tabs(Op::ListTabs).await
    }

    async fn request_tabs(&mut self, op: Op) -> Result<Vec<TabSummary>> {
        match self.request(op).await? {
            Reply::Tabs { tabs } => Ok(tabs
                .into_iter()
                .map(|t| TabSummary {
                    tab: Tab(t.tab),
                    incarnation: t.incarnation,
                    url: t.url,
                    title: t.title,
                    revision: t.revision,
                    can_go_back: t.can_go_back,
                    can_go_forward: t.can_go_forward,
                    notes_claimed_by: t.notes_claimed_by,
                    agent: t.agent,
                    shared_with: t.shared_with,
                    opener: t.opener.map(Tab),
                    crashed: t.crashed,
                    opened_behind: t.opened_behind,
                })
                .collect()),
            other => Err(unexpected(other)),
        }
    }

    /// How many of the workspace's tabs are loaded, against its cap. Past
    /// the cap, opening or reloading a tab unloads the least recently used
    /// idle one, or fails with [`ErrorCode::OverBudget`] when all are in use.
    pub async fn usage(&mut self) -> Result<Usage> {
        match self.request(Op::Usage).await? {
            Reply::Usage(usage) => Ok(usage),
            other => Err(unexpected(other)),
        }
    }

    /// The workspace's latest downloads, oldest first, each with its tab and
    /// what became of it. The path is there once the file is, if the app that
    /// approved it shares it (`AppHost::save_for_agents`).
    pub async fn list_downloads(&mut self) -> Result<Vec<Download>> {
        match self.request(Op::ListDownloads).await? {
            Reply::Downloads { downloads } => Ok(downloads),
            other => Err(unexpected(other)),
        }
    }

    /// Asks the person to come to the tab (#911) and returns the request's
    /// id at once; asking again while it is open returns the same id.
    /// `detail` is at most [`HUMAN_DETAIL_MAX`] characters.
    pub async fn request_human(
        &mut self,
        tab: &Tab,
        reason: HumanReason,
        detail: Option<&str>,
    ) -> Result<String> {
        let op = Op::RequestHuman {
            tab: tab.0.clone(),
            reason: Some(reason),
            detail: detail.map(str::to_owned),
            resolved: false,
        };
        match self.request(op).await? {
            Reply::HumanRequest { request } => Ok(request),
            other => Err(unexpected(other)),
        }
    }

    /// Ends the tab's open request for the person, if any.
    pub async fn resolve_human(&mut self, tab: &Tab) -> Result<()> {
        self.done(Op::RequestHuman {
            tab: tab.0.clone(),
            reason: None,
            detail: None,
            resolved: true,
        })
        .await
    }

    /// Closes the tab; its id then fails with [`ErrorCode::UnknownTab`].
    pub async fn close_tab(&mut self, tab: &Tab) -> Result<()> {
        self.done(Op::CloseTab { tab: tab.0.clone() }).await
    }

    pub async fn navigate(&mut self, tab: &Tab, url: &str) -> Result<()> {
        self.done(Op::Navigate {
            tab: tab.0.clone(),
            url: url.to_owned(),
        })
        .await
    }

    /// Set the tab's CSS viewport and device pixel ratio. Pass `None` to reset.
    pub async fn set_viewport(&mut self, tab: &Tab, viewport: Option<Viewport>) -> Result<()> {
        self.done(Op::SetViewport {
            tab: tab.0.clone(),
            viewport,
        })
        .await
    }

    /// Set or clear media overrides on one tab. At least one feature must be supplied.
    pub async fn emulate_media(&mut self, tab: &Tab, features: MediaFeatures) -> Result<()> {
        self.done(Op::EmulateMedia {
            tab: tab.0.clone(),
            features,
        })
        .await
    }

    /// Set or clear touch input and the user agent on one tab. A `preset`
    /// also sets the tab's size and fills in what `device` leaves out.
    /// Without one, `device` must name at least one field.
    pub async fn emulate_device(
        &mut self,
        tab: &Tab,
        preset: Option<&str>,
        device: DeviceEmulation,
    ) -> Result<()> {
        self.done(Op::EmulateDevice {
            tab: tab.0.clone(),
            preset: preset.map(str::to_owned),
            device,
        })
        .await
    }

    /// Goes to the previous history entry and waits for the page.
    pub async fn back(&mut self, tab: &Tab) -> Result<()> {
        self.done(Op::Back { tab: tab.0.clone() }).await
    }

    /// Goes to the next history entry and waits for the page.
    pub async fn forward(&mut self, tab: &Tab) -> Result<()> {
        self.done(Op::Forward { tab: tab.0.clone() }).await
    }

    /// Reloads the page and waits for it to load.
    pub async fn reload(&mut self, tab: &Tab) -> Result<()> {
        self.done(Op::Reload { tab: tab.0.clone() }).await
    }

    /// Starts picking an element on the tab: the page highlights what the
    /// pointer is over, a click picks it and Escape cancels. Returns at
    /// once; the result is an [`Event::Picked`] or [`Event::PickCancelled`]
    /// on a [`Client::subscribe`] stream. Its ref works like a snapshot's.
    pub async fn pick_start(&mut self, tab: &Tab) -> Result<()> {
        self.done(Op::PickStart { tab: tab.0.clone() }).await
    }

    /// Ends the tab's pick; does nothing when none runs.
    pub async fn pick_cancel(&mut self, tab: &Tab) -> Result<()> {
        self.done(Op::PickCancel { tab: tab.0.clone() }).await
    }

    /// Stops a pending load. Use a second connection to interrupt an
    /// in-flight navigation.
    pub async fn stop(&mut self, tab: &Tab) -> Result<()> {
        self.done(Op::Stop { tab: tab.0.clone() }).await
    }

    pub async fn snapshot(&mut self, tab: &Tab) -> Result<Snapshot> {
        self.snapshot_scoped(tab, SnapshotScope::default()).await
    }

    /// Part of the tab's snapshot: a subtree, a depth, only controls, or
    /// at most so many lines. [`Snapshot::omitted`] counts what was left out.
    /// With [`SnapshotScope::since`], only what changed.
    pub async fn snapshot_scoped(&mut self, tab: &Tab, scope: SnapshotScope) -> Result<Snapshot> {
        let op = Op::Snapshot {
            tab: tab.0.clone(),
            scope,
        };
        match self.request(op).await? {
            Reply::Snapshot(s) => Ok(s),
            other => Err(unexpected(other)),
        }
    }

    pub async fn click(&mut self, tab: &Tab, r: &str) -> Result<()> {
        self.done(Op::Click {
            tab: tab.0.clone(),
            r#ref: r.to_owned(),
        })
        .await
    }

    pub async fn type_text(&mut self, tab: &Tab, r: &str, text: &str) -> Result<()> {
        self.done(Op::Type {
            tab: tab.0.clone(),
            r#ref: r.to_owned(),
            text: text.to_owned(),
        })
        .await
    }

    /// Presses a key or chord (`Enter`, `Mod+A`) in the focused element,
    /// after focusing the element behind `r` when given.
    pub async fn press(&mut self, tab: &Tab, r: Option<&str>, key: &str) -> Result<()> {
        self.done(Op::Press {
            tab: tab.0.clone(),
            r#ref: r.map(str::to_owned),
            key: key.to_owned(),
        })
        .await
    }

    /// Presses one key (a letter, digit, named key or modifier) and leaves
    /// it down. This connection owns the tab's input until its last held
    /// key goes up: other connections' input answers
    /// [`ErrorCode::InputBusy`]. Held keys release after 30 seconds without
    /// key input, on disconnect and on takeover.
    pub async fn key_down(&mut self, tab: &Tab, key: &str) -> Result<()> {
        self.done(Op::KeyDown {
            tab: tab.0.clone(),
            key: key.to_owned(),
        })
        .await
    }

    /// Releases a key this connection holds with [`Client::key_down`].
    pub async fn key_up(&mut self, tab: &Tab, key: &str) -> Result<()> {
        self.done(Op::KeyUp {
            tab: tab.0.clone(),
            key: key.to_owned(),
        })
        .await
    }

    /// Asks the app that hosts the workspace to show the tab, without
    /// activating the app, and returns once its view is on screen. Input
    /// does not need it.
    pub async fn select_tab(&mut self, tab: &Tab) -> Result<()> {
        self.done(Op::SelectTab { tab: tab.0.clone() }).await
    }

    /// Replaces the text field's value with `text` and returns the value it
    /// then holds, which the page may have changed. A password field reads
    /// back empty: its value never leaves the page.
    pub async fn fill(&mut self, tab: &Tab, r: &str, text: &str) -> Result<Untrusted> {
        match self
            .request(Op::Fill {
                tab: tab.0.clone(),
                r#ref: r.to_owned(),
                text: text.to_owned(),
            })
            .await?
        {
            Reply::Filled { value } => Ok(value),
            other => Err(unexpected(other)),
        }
    }

    /// Selects the `<select>` option whose value is `option`, or else the
    /// first whose label is, and returns the option's value and label as
    /// the select then shows them.
    pub async fn select_option(
        &mut self,
        tab: &Tab,
        r: &str,
        option: &str,
    ) -> Result<(Untrusted, Untrusted)> {
        match self
            .request(Op::SelectOption {
                tab: tab.0.clone(),
                r#ref: r.to_owned(),
                option: option.to_owned(),
            })
            .await?
        {
            Reply::Selected { value, label } => Ok((value, label)),
            other => Err(unexpected(other)),
        }
    }

    /// Sets the file input behind `r` to `files`, in order: stages each
    /// file's contents in chunks, then commits them in one call. A failed
    /// commit consumes the staged files; calling this again sends them again.
    pub async fn upload(&mut self, tab: &Tab, r: &str, files: &[UploadSource]) -> Result<()> {
        // The action id is the commit's: staging is no change, and a call
        // that fails before the commit must not leave it to the next one.
        let action = self.action.take();
        self.forget_reply();
        let total: u64 = files.iter().map(|f| f.bytes.len() as u64).sum();
        check_upload_size(files.len(), total)?;
        let mut uploads = Vec::with_capacity(files.len());
        let committed = async {
            for file in files {
                uploads.push(self.stage(file).await?);
            }
            self.action = action;
            self.done(Op::Upload {
                tab: tab.0.clone(),
                r#ref: r.to_owned(),
                uploads: uploads.clone(),
            })
            .await
        }
        .await;
        // The service keeps what a failed call staged: free it now rather
        // than in five minutes.
        if committed.is_err() && !uploads.is_empty() {
            self.discard(uploads).await;
        }
        committed
    }

    /// For a call that can end before its first request, which would clear what
    /// the last reply said, maybe of another tab.
    fn forget_reply(&mut self) {
        (self.notice, self.identity, self.close_reason) = (None, None, None);
    }

    /// Best-effort `upload_discard` that keeps the notice, identity and
    /// close reason of the call that failed, which the caller reads next.
    async fn discard(&mut self, uploads: Vec<String>) {
        let kept = (
            self.notice.take(),
            self.identity.take(),
            self.close_reason.take(),
        );
        let _ = self.done(Op::UploadDiscard { uploads }).await;
        (self.notice, self.identity, self.close_reason) = kept;
    }

    /// Stages one file and returns its upload id.
    async fn stage(&mut self, file: &UploadSource) -> Result<String> {
        let started = self
            .request(Op::UploadStart {
                name: file.name.clone(),
                mime: file.mime.clone(),
                size: file.bytes.len() as u64,
            })
            .await?;
        let Reply::UploadStarted { upload } = started else {
            return Err(unexpected(started));
        };
        let mut offset = 0;
        for chunk in file.bytes.chunks(MAX_UPLOAD_CHUNK) {
            let data = base64::engine::general_purpose::STANDARD.encode(chunk);
            let op = Op::UploadChunk {
                upload: upload.clone(),
                offset,
                data,
            };
            match self.request(op).await {
                Ok(Reply::UploadReceived { received }) => offset = received,
                failed => {
                    self.discard(vec![upload]).await;
                    return Err(match failed {
                        Ok(other) => unexpected(other),
                        Err(e) => e,
                    });
                }
            }
        }
        Ok(upload)
    }

    /// [`Client::upload`] with local files this process reads: each keeps
    /// its file name, and its type follows its extension. The count and
    /// sizes are checked before any file is read whole.
    pub async fn upload_paths(&mut self, tab: &Tab, r: &str, paths: &[&Path]) -> Result<()> {
        let action = self.action.take();
        self.forget_reply();
        check_upload_size(paths.len(), 0)?;
        let mut total = 0;
        for path in paths {
            let meta = tokio::fs::metadata(path).await;
            let meta = meta.map_err(|e| file_error(path, e))?;
            if !meta.is_file() {
                return Err(refused_file(path, NOT_REGULAR));
            }
            if meta.len() > MAX_UPLOAD_BYTES {
                let why = format!("more than {MAX_UPLOAD_BYTES} bytes");
                return Err(refused_file(path, &why));
            }
            total += meta.len();
        }
        check_upload_size(paths.len(), total)?;
        // Read against what is left of the total, in case a file grew.
        let mut left = MAX_UPLOAD_STAGED;
        let mut files = Vec::with_capacity(paths.len());
        for path in paths {
            let file = UploadSource::read_at_most(path, left.min(MAX_UPLOAD_BYTES)).await?;
            left -= file.bytes.len() as u64;
            files.push(file);
        }
        self.action = action;
        self.upload(tab, r, &files).await
    }

    /// Mouse input at points inside the element behind `r`, in its own
    /// frame: `origin` picks its content or border box, `unit` CSS pixels
    /// or fractions of the box. Returns how the events reached the page.
    pub async fn pointer(
        &mut self,
        tab: &Tab,
        r: &str,
        gesture: Gesture,
        origin: Origin,
        unit: Unit,
    ) -> Result<InputPath> {
        self.pointer_observed(tab, r, gesture, origin, unit, None)
            .await
    }

    /// [`Client::pointer`] with points read from an element screenshot of
    /// `r`: `observation` is its [`ElementShot::observation`]. A frame that
    /// changed since is refused with [`ErrorCode::GeometryChanged`] before
    /// any event.
    pub async fn pointer_observed(
        &mut self,
        tab: &Tab,
        r: &str,
        gesture: Gesture,
        origin: Origin,
        unit: Unit,
        observation: Option<&str>,
    ) -> Result<InputPath> {
        match self
            .request(Op::Pointer {
                tab: tab.0.clone(),
                r#ref: r.to_owned(),
                gesture,
                origin,
                unit,
                observation: observation.map(str::to_owned),
            })
            .await?
        {
            Reply::Pointed { input } => Ok(input),
            other => Err(unexpected(other)),
        }
    }

    /// Pastes `text` into the focused element, after focusing `r` when
    /// given. The page sees a `paste` event carrying `text`; the person's
    /// clipboard is never used.
    pub async fn paste(&mut self, tab: &Tab, r: Option<&str>, text: &str) -> Result<()> {
        self.done(Op::Paste {
            tab: tab.0.clone(),
            r#ref: r.map(str::to_owned),
            text: text.to_owned(),
        })
        .await
    }

    /// Accepts or dismisses the tab's open dialog; `text` answers a prompt.
    /// Fails with [`ErrorCode::NoDialog`] when none is open.
    pub async fn answer_dialog(
        &mut self,
        tab: &Tab,
        accept: bool,
        text: Option<&str>,
    ) -> Result<()> {
        self.done(Op::AnswerDialog {
            tab: tab.0.clone(),
            accept,
            text: text.map(str::to_owned),
        })
        .await
    }

    /// PNG of the tab's viewport and the revision it shows.
    pub async fn screenshot(&mut self, tab: &Tab) -> Result<Screenshot> {
        self.screenshot_of(tab, Area::Viewport).await
    }

    /// PNG bytes of `area`: the viewport, the full page, or one element by
    /// snapshot ref. An element screenshot is exactly its border box, and
    /// on Chromium carries [`Screenshot::element`].
    pub async fn screenshot_of(&mut self, tab: &Tab, area: Area) -> Result<Screenshot> {
        match self
            .request_reply(Op::Screenshot {
                tab: tab.0.clone(),
                area,
            })
            .await?
        {
            MultiplexReply::Screenshot(shot) => Ok(shot),
            MultiplexReply::Reply(Reply::Screenshot {
                png_base64,
                revision,
                element,
                note_capture,
            }) => Screenshot::decode(png_base64, revision, element, note_capture),
            MultiplexReply::Reply(other) => Err(unexpected(other)),
        }
    }

    /// Open the workspace's event stream for tabs, navigations, titles, load
    /// states and notices. A subscriber that falls behind gets [`Event::Lagged`]
    /// and should read the state again. On v4, [MultiplexClient::subscribe]
    /// opens a subscription while keeping the client available for requests.
    pub async fn subscribe(mut self) -> Result<Subscription> {
        if let Some(client) = self.stream_client()? {
            return client.subscribe().await;
        }
        self.done(Op::Subscribe).await?;
        Ok(Subscription(StreamTransport::V3(self.into_sequential())))
    }

    async fn done(&mut self, op: Op) -> Result<()> {
        match self.request(op).await? {
            Reply::Done => Ok(()),
            other => Err(unexpected(other)),
        }
    }

    async fn request(&mut self, op: Op) -> Result<Reply> {
        self.request_reply(op).await.map(MultiplexReply::into_reply)
    }

    fn stream_client(&self) -> Result<Option<&MultiplexClient>> {
        let client = self.multiplex();
        if client.is_some() && self.action.is_some() {
            return Err(Error::Protocol("a stream cannot carry an action id".into()));
        }
        Ok(client)
    }

    fn into_sequential(self) -> Sequential {
        match self.transport {
            Transport::V3(wire) => wire,
            Transport::V4(_) => unreachable!("v4 streams use the multiplex client"),
        }
    }

    async fn request_reply(&mut self, op: Op) -> Result<MultiplexReply> {
        self.identity = None;
        self.close_reason = None;
        if let Transport::V4(client) = &self.transport {
            self.notice = None;
            let reply = client.request_with_action(op, self.action.take()).await?;
            self.notice = reply.notice;
            self.identity = reply.identity;
            self.close_reason = reply.close_reason;
            return reply.result;
        }
        if self.in_flight {
            self.action = None;
            return Err(Error::Protocol(
                "an earlier request on this connection was cancelled before its reply; connect again"
                    .into(),
            ));
        }
        self.in_flight = true;
        self.notice = None;
        let reply = self.exchange(op).await;
        self.in_flight = false;
        reply.map(MultiplexReply::Reply)
    }

    async fn exchange(&mut self, op: Op) -> Result<Reply> {
        let Transport::V3(wire) = &mut self.transport else {
            unreachable!("v4 requests are multiplexed");
        };
        let id = wire.send_request(op, self.action.take()).await?;
        match wire.read().await? {
            Some(ServerMessage::Response {
                id: got,
                result,
                notice,
                identity,
                close_reason,
            }) if got == id => {
                self.notice = notice;
                self.identity = identity;
                self.close_reason = close_reason;
                reply_result(result)
            }
            Some(ServerMessage::Rejected { error }) => Err(Error::Rejected(error)),
            None => Err(Error::Protocol("service closed the connection".into())),
            other => Err(Error::Protocol(format!("unexpected message {other:?}"))),
        }
    }
}

fn reply_result(result: Outcome) -> Result<Reply> {
    match result {
        Outcome::Ok(Reply::DialogOpen { dialog }) => Err(Error::DialogOpened(Box::new(dialog))),
        Outcome::Ok(reply) => Ok(reply),
        Outcome::Err(body) => Err(Error::Service(body)),
    }
}

enum StreamTransport {
    V3(Sequential),
    V4(MuxStream),
}

impl StreamTransport {
    async fn next_event(&mut self) -> Result<Option<Event>> {
        match self {
            Self::V4(stream) => stream.next_event().await,
            Self::V3(wire) => match wire.read().await? {
                None => Ok(None),
                Some(ServerMessage::Event { event }) => Ok(Some(event)),
                Some(other) => Err(Error::Protocol(format!("expected an event, got {other:?}"))),
            },
        }
    }

    async fn close(self) -> Result<()> {
        match self {
            Self::V4(stream) => stream.close().await,
            Self::V3(_) => Ok(()),
        }
    }

    async fn exchange(
        &mut self,
        op: Op,
        events: &mut std::collections::VecDeque<Event>,
    ) -> Result<()> {
        let wire = match self {
            Self::V4(stream) => return stream.request(op).await?.result.map(|_| ()),
            Self::V3(wire) => wire,
        };
        let id = wire.send_request(op, None).await?;
        loop {
            match wire.read().await? {
                None => return Err(Error::Protocol("service closed the connection".into())),
                Some(ServerMessage::Event { event }) => events.push_back(event),
                Some(ServerMessage::Response {
                    id: got, result, ..
                }) if got == id => {
                    return match result {
                        Outcome::Ok(_) => Ok(()),
                        Outcome::Err(body) => Err(Error::Service(body)),
                    };
                }
                Some(other) => {
                    return Err(Error::Protocol(format!("unexpected message {other:?}")));
                }
            }
        }
    }
}

/// A workspace's event stream. Dropping it ends the subscription.
pub struct Subscription(StreamTransport);

impl Subscription {
    fn multiplexed(stream: MuxStream) -> Self {
        Self(StreamTransport::V4(stream))
    }

    /// The next event, or `None` when the stream ends. Cancellation safe.
    pub async fn next(&mut self) -> Result<Option<Event>> {
        self.0.next_event().await
    }

    /// End the subscription. On v4, wait for the service to end the stream.
    pub async fn close(self) -> Result<()> {
        self.0.close().await
    }
}

/// The registered profile host, from `ProfileHost::attach` (feature
/// `browser`). Dropping it unregisters.
pub struct ProfileHost {
    store: String,
    transport: StreamTransport,
    /// v3 events that arrived while an answer waited for its reply.
    events: std::collections::VecDeque<Event>,
}

impl ProfileHost {
    #[cfg(feature = "browser")]
    fn multiplexed(store: String, stream: MuxStream) -> Self {
        Self {
            store,
            transport: StreamTransport::V4(stream),
            events: Default::default(),
        }
    }

    /// Unregister the profile host. On v4, wait for the stream to end.
    pub async fn close(self) -> Result<()> {
        self.transport.close().await
    }

    /// The persistent WebKit data store the service names for the profile:
    /// 32 hex digits, the same after a service restart.
    pub fn store(&self) -> &str {
        &self.store
    }

    /// The next site sign-in or login fill event, such as
    /// [`Event::SiteSigninRequested`] or [`Event::LoginFillRequested`];
    /// `None` once the service closed the connection. Cancellation safe.
    pub async fn next(&mut self) -> Result<Option<Event>> {
        if let Some(event) = self.events.pop_front() {
            return Ok(Some(event));
        }
        self.transport.next_event().await
    }

    /// Approves a site sign-in request for `scope` with the site's
    /// `cookies` from the profile store. [`SigninScope::Project`] needs a
    /// request that reported a project.
    pub async fn allow_site_signin(
        &mut self,
        request: u64,
        scope: SigninScope,
        cookies: Vec<SiteCookie>,
    ) -> Result<()> {
        self.exchange(Op::AnswerSiteSignin {
            request,
            allow: true,
            scope: Some(scope),
            cookies,
        })
        .await
    }

    /// Approves a login fill request for `scope`, with the saved login
    /// `username`: one of the request's usernames, left out when there is
    /// one. [`SigninScope::Project`] needs a request that reported a
    /// project.
    pub async fn allow_login_fill(
        &mut self,
        request: u64,
        scope: SigninScope,
        username: Option<&str>,
    ) -> Result<()> {
        self.exchange(Op::AnswerLoginFill {
            request,
            allow: true,
            scope: Some(scope),
            username: username.map(str::to_owned),
        })
        .await
    }

    pub async fn deny_login_fill(&mut self, request: u64) -> Result<()> {
        self.exchange(Op::AnswerLoginFill {
            request,
            allow: false,
            scope: None,
            username: None,
        })
        .await
    }

    pub async fn deny_site_signin(&mut self, request: u64) -> Result<()> {
        self.exchange(Op::AnswerSiteSignin {
            request,
            allow: false,
            scope: None,
            cookies: Vec::new(),
        })
        .await
    }

    /// Returns once the service has ended the registration. Cancellation safe.
    pub async fn closed(&mut self) {
        match &mut self.transport {
            StreamTransport::V4(stream) => {
                let _ = stream.closed().await;
            }
            StreamTransport::V3(wire) => {
                while wire
                    .reader
                    .read_until(b'\n', &mut wire.partial)
                    .await
                    .is_ok_and(|n| n > 0)
                {
                    wire.partial.clear();
                }
            }
        }
    }

    async fn exchange(&mut self, op: Op) -> Result<()> {
        self.transport.exchange(op, &mut self.events).await
    }
}

/// A live view of one tab, from `Watch::open` (feature `browser`). Dropping it
/// unwatches.
pub struct Watch(StreamTransport);

/// One frame of a [`Watch`]: the tab's viewport.
#[derive(Debug, Clone, PartialEq)]
pub struct WatchFrame {
    /// The encoded image: a PNG, or a JPEG of the frame stream while the
    /// tab is driven.
    pub image: Vec<u8>,
    pub format: FrameFormat,
    pub revision: u64,
    /// The viewport's size in CSS pixels, which the image shows whole;
    /// `None` from an older service or when the engine could not tell.
    pub css_size: Option<[f64; 2]>,
    /// The tab's address; `None` from an older service or when the engine
    /// could not tell.
    pub url: Option<String>,
}

impl Watch {
    #[cfg(feature = "browser")]
    fn multiplexed(stream: MuxStream) -> Self {
        Self(StreamTransport::V4(stream))
    }

    /// Stop watching. On v4, wait for the service to end the stream.
    pub async fn close(self) -> Result<()> {
        self.0.close().await
    }

    /// The next frame of the tab's viewport, one whose image or address
    /// differs from the one before. The tab closing or its session ending is the error the last
    /// capture met ([`ErrorCode::UnknownTab`] for a closed tab); `None` once
    /// the service closed the connection. Cancellation safe.
    pub async fn next(&mut self) -> Result<Option<WatchFrame>> {
        let wire = match &mut self.0 {
            StreamTransport::V4(stream) => return stream.next_frame().await,
            StreamTransport::V3(wire) => wire,
        };
        let Some(message) = wire.read().await? else {
            return Ok(None);
        };
        match message {
            ServerMessage::Frame {
                png_base64,
                revision,
                format,
                css_width,
                css_height,
                url,
                ..
            } => {
                let image = base64::engine::general_purpose::STANDARD
                    .decode(png_base64)
                    .map_err(|e| Error::Protocol(format!("watch frame: {e}")))?;
                Ok(Some(WatchFrame {
                    image,
                    format,
                    revision,
                    css_size: css_width.zip(css_height).map(|(w, h)| [w, h]),
                    url,
                }))
            }
            ServerMessage::WatchEnded { error } => Err(Error::Service(error)),
            other => Err(Error::Protocol(format!("expected a frame, got {other:?}"))),
        }
    }
}

/// One agent's note claims, from `NoteClaims::open` (feature
/// `unstable-notes`) or [`MultiplexClient::note_claims`]: claim and release
/// tabs, and read what happens to them in order with the replies. The
/// claims end when this is dropped.
pub struct NoteClaims {
    transport: StreamTransport,
    /// v3 events that arrived while a claim or release waited for its reply.
    events: std::collections::VecDeque<Event>,
    /// Set while a claim or release waits; still set means one was dropped
    /// mid-flight and replies can no longer be paired.
    in_flight: bool,
    /// The last reply's identity and close reason, as on [`Client`].
    identity: Option<ReplyIdentity>,
    close_reason: Option<CloseReason>,
}

impl NoteClaims {
    #[cfg(feature = "unstable-notes")]
    fn new(transport: StreamTransport) -> Self {
        Self {
            transport,
            events: Default::default(),
            in_flight: false,
            identity: None,
            close_reason: None,
        }
    }

    #[cfg(feature = "unstable-notes")]
    fn multiplexed(stream: MuxStream) -> Self {
        Self::new(StreamTransport::V4(stream))
    }

    /// Release all claims. On v4, wait for the service to end the stream.
    pub async fn close(self) -> Result<()> {
        self.transport.close().await
    }

    /// Takes the tab's notes. Changes on it arrive from [`NoteClaims::next`]
    /// after this returns. Another agent's claim fails with
    /// [`ErrorCode::Claimed`] naming it.
    pub async fn claim(&mut self, tab: &Tab) -> Result<()> {
        self.exchange(Op::NoteClaim { tab: tab.0.clone() }).await
    }

    pub async fn release(&mut self, tab: &Tab) -> Result<()> {
        self.exchange(Op::NoteRelease { tab: tab.0.clone() }).await
    }

    /// Identity from the last claim or release reply, including an error.
    pub fn last_identity(&self) -> Option<&ReplyIdentity> {
        self.identity.as_ref()
    }

    /// The reason the last reply carried when its code is
    /// [`ErrorCode::TabClosed`].
    pub fn last_close_reason(&self) -> Option<CloseReason> {
        self.close_reason
    }

    /// The next event: [`Event::NoteChanged`] or [`Event::NoteGroupChanged`] on a claimed tab,
    /// [`Event::TabClosed`] for a claimed tab, also when its browser exited
    /// (its claim ended), or [`Event::Lagged`].
    /// `None` once the service closed the connection. Cancellation safe.
    pub async fn next(&mut self) -> Result<Option<Event>> {
        if let Some(event) = self.events.pop_front() {
            return Ok(Some(event));
        }
        self.transport.next_event().await
    }

    async fn exchange(&mut self, op: Op) -> Result<()> {
        let wire = match &mut self.transport {
            StreamTransport::V4(stream) => {
                self.identity = None;
                self.close_reason = None;
                let reply = stream.request(op).await?;
                self.identity = reply.identity;
                self.close_reason = reply.close_reason;
                return reply.result.map(|_| ());
            }
            StreamTransport::V3(wire) => wire,
        };
        if self.in_flight {
            return Err(Error::Protocol(
                "an earlier claim or release was cancelled before its reply; connect again".into(),
            ));
        }
        self.in_flight = true;
        self.identity = None;
        self.close_reason = None;
        let id = wire.send_request(op, None).await?;
        loop {
            match wire.read().await? {
                None => return Err(Error::Protocol("service closed the connection".into())),
                Some(ServerMessage::Event { event }) => self.events.push_back(event),
                Some(ServerMessage::Response {
                    id: got,
                    result,
                    identity,
                    close_reason,
                    ..
                }) if got == id => {
                    self.in_flight = false;
                    self.identity = identity;
                    self.close_reason = close_reason;
                    return match result {
                        Outcome::Ok(_) => Ok(()),
                        Outcome::Err(body) => Err(Error::Service(body)),
                    };
                }
                Some(ServerMessage::Rejected { error }) => return Err(Error::Rejected(error)),
                Some(other) => {
                    return Err(Error::Protocol(format!("unexpected message {other:?}")));
                }
            }
        }
    }
}

fn unexpected(reply: Reply) -> Error {
    Error::Protocol(format!("unexpected reply {reply:?}"))
}

/// A service from before #610 does not know a private hello or a private
/// workspace and answers `bad_request`: it cannot run unattended work.
pub(crate) fn private_refusal(e: Error) -> Error {
    let unknown = match &e {
        Error::Rejected(b) | Error::Service(b) => {
            // A request an older service cannot parse it answers with
            // exactly "unknown or malformed operation".
            b.code == ErrorCode::BadRequest
                && (b.message.contains("private_hello")
                    || b.message.contains("create_private_workspace")
                    || b.message == "unknown or malformed operation")
        }
        _ => false,
    };
    if unknown {
        Error::Protocol(format!(
            "the running service cannot make or admit private test workspaces ({e}); restart it with this build (clast-browser sessions list shows what keeps it running)"
        ))
    } else {
        e
    }
}

/// A notice as one line for an agent or a person: what happened and what
/// state was lost. The MCP adapter and the CLI both print it.
pub fn describe_notice(notice: &Notice) -> String {
    match notice {
        Notice::Reloaded { tab, url } => format!(
            "notice: tab {tab} had been unloaded and was loaded again at {url}. Its form input, scroll position, script state and history are gone, and refs from earlier snapshots are stale."
        ),
        Notice::Restarted => "notice: the browser had exited while every workspace was idle and was started again for this call. All earlier tabs, cookies and storage are gone.".to_owned(),
        Notice::FileActivity { tab, activity, outcome } => {
            let activity = match activity {
                FileActivity::Download => "download",
                FileActivity::FilePicker => "file picker",
                _ => "file request",
            };
            let outcome = match outcome {
                FileOutcome::NoApp if activity == "file picker" => {
                    "was refused because no app was attached; if the snapshot lists the file input, an upload to it still works"
                }
                FileOutcome::NoApp => "was refused because no app was attached",
                FileOutcome::Refused => "was refused",
                FileOutcome::Timeout => "timed out",
                FileOutcome::Finished => "finished",
                FileOutcome::Failed => "failed",
                _ => "ended",
            };
            format!("notice: tab {tab}'s {activity} {outcome}.")
        }
        Notice::Unknown => "notice: the service sent a notice this version does not understand; take a snapshot or list tabs to check the state.".to_owned(),
    }
}

/// The workspace's downloads as text, one on each line. The MCP adapter and the
/// CLI both print it.
pub fn describe_downloads(downloads: &[Download]) -> String {
    if downloads.is_empty() {
        return "no downloads".to_owned();
    }
    // Any text of one line stays as it is, and another is quoted: a line that
    // begins inside a file's name is no download.
    let one_line = |text: &str| {
        let breaks = |c: char| c.is_control() || matches!(c, '\u{2028}' | '\u{2029}');
        match text.contains(breaks) {
            true => format!("{text:?}"),
            false => text.to_owned(),
        }
    };
    let lines = downloads.iter().map(|download| {
        let (id, tab) = (download.id, one_line(&download.tab));
        let state = match (download.state, &download.path) {
            (DownloadState::Finished, Some(path)) => format!("saved at {}", one_line(path)),
            (DownloadState::Finished, None) => "saved; its path is not shared with you".to_owned(),
            (state, _) => match state {
                DownloadState::Asked => "waits for an app's answer",
                DownloadState::Saving => "approved, not complete yet",
                DownloadState::NoApp => "refused, because no app was attached",
                DownloadState::Refused => "refused",
                DownloadState::Timeout => "refused, because no app answered in time",
                DownloadState::Cancelled => "cancelled, because its page went",
                DownloadState::Failed => "broke off or could not be saved",
                _ => "ended",
            }
            .to_owned(),
        };
        format!("download {id} of tab {tab}: {state}")
    });
    lines.collect::<Vec<_>>().join("\n")
}

/// Said when the service's event buffer overflowed, so the agent does not
/// read a gap as silence.
pub const MISSED_EVENTS: &str = "some events were missed; this list is incomplete";

/// A tab's setup as text, in the order it applies: id, kind, origin, storage
/// keys, size of the source or value, and the error it last ended with. The MCP
/// adapter and the CLI both print it.
pub fn describe_test_setup(setup: &TestSetup) -> String {
    let mut out = String::new();
    if let Some(added) = &setup.added {
        out.push_str(&format!("added {added}\n"));
    }
    if setup.items.is_empty() {
        out.push_str("nothing waits for the tab's next page\n");
    }
    for item in &setup.items {
        let kind = match item.kind {
            SetupKind::LocalStorage => "local_storage",
            SetupKind::SessionStorage => "session_storage",
            SetupKind::Script => "script",
            SetupKind::Timezone => "timezone",
            SetupKind::Language => "language",
            SetupKind::Location => "location",
        };
        let of = item.value.as_deref().or(item.origin.as_deref());
        out.push_str(&format!(
            "{}  {kind}  {}",
            item.id,
            of.unwrap_or("any origin")
        ));
        if !item.keys.is_empty() {
            out.push_str(&format!("  keys: {}", item.keys.join(", ")));
        }
        if let Some(bytes) = item.source_bytes {
            out.push_str(&format!("  source: {bytes} bytes"));
        }
        if let Some(error) = &item.error {
            out.push_str(&format!("  failed: {error}"));
        }
        out.push('\n');
    }
    out
}

/// What a saved test sign-in holds, without its id and without a value. The
/// MCP adapter and the CLI both print it.
pub fn describe_test_sign_in(saved: &TestSignIn) -> String {
    let now = std::time::UNIX_EPOCH
        .elapsed()
        .map_or(0, |d| d.as_secs() as i64);
    // Rounded up, so a new one shows all its days.
    let days = (saved.expires_at - now + 86_399).max(0) / 86_400;
    format!(
        "{}: {} cookies, {} localStorage items; deleted in {days} days",
        saved.origins.join(", "),
        saved.cookies,
        saved.local_storage,
    )
}

/// One line per request: id, method, outcome, type, URL, message count and
/// starting script, whose function name is left out as it can be any text.
/// The id is what `Inspector::request_details`, `Inspector::network_messages`
/// and `Inspector::response_body` take. Then what the list lacks, and the
/// cursor. The MCP adapter and the CLI both print it.
pub fn describe_network(log: &NetworkLog) -> String {
    let mut lines: Vec<String> = log
        .requests
        .iter()
        .map(|r| {
            let outcome = match (r.status, &r.failure) {
                (_, Some(failure)) => format!("failed ({failure})"),
                (Some(status), None) => status.to_string(),
                (None, None) => "pending".into(),
            };
            let mime = r
                .mime_type
                .as_ref()
                .map(|m| format!(" {m}"))
                .unwrap_or_default();
            let messages = r.messages.map(|n| format!(" ({n} messages)"));
            let script = r.script.as_ref();
            let script = script.map(|s| format!(" by {}:{}:{}", s.url, s.line, s.column));
            format!(
                "{} {} {outcome} {}{mime} {}{}{}",
                r.id,
                r.method,
                r.resource_type,
                r.url,
                messages.unwrap_or_default(),
                script.unwrap_or_default()
            )
        })
        .collect();
    if lines.is_empty() {
        lines.push("no requests".into());
    }
    if log.dropped > 0 {
        let n = log.dropped;
        lines.push(format!(
            "incomplete: {n} or more older requests are no longer kept"
        ));
    }
    if log.navigated {
        lines.push("the tab went to another document since then".into());
    }
    if log.missed_events {
        lines.push(MISSED_EVENTS.into());
    }
    lines.extend(log.cursor.as_ref().map(|c| format!("cursor: {c}")));
    lines.join("\n")
}

/// The hosts whose self-signed certificates a workspace accepts, one a line.
/// `removed` adds what a removal leaves open. The MCP adapter and the CLI
/// both print it.
pub fn describe_certificate_hosts(hosts: &CertificateHosts, removed: bool) -> String {
    let mut out = String::new();
    for host in &hosts.hosts {
        out.push_str(&format!("{host}\n"));
    }
    if hosts.hosts.is_empty() {
        out.push_str("no certificate hosts\n");
    }
    if removed {
        out.push_str("connections already open stay usable until they close\n");
    }
    out
}

/// A tab's request rules as text, in the order they are tried: id, what it
/// does, method, URL, the headers it names and how many requests it applied
/// to. The MCP adapter and the CLI both print it.
pub fn describe_request_rules(rules: &RequestRules) -> String {
    let mut out = String::new();
    if let Some(added) = &rules.added {
        out.push_str(&format!("added {added}\n"));
    }
    if rules.rules.is_empty() {
        out.push_str("no request rules\n");
    }
    for r in &rules.rules {
        let what = match (r.kind, r.status) {
            (RuleKind::Mock, Some(status)) => format!("mock {status}"),
            (RuleKind::Mock, None) => "mock".into(),
            (RuleKind::Block, _) => "block".into(),
            (RuleKind::Modify, _) => "modify".into(),
            (RuleKind::Unknown, _) => "unknown".into(),
        };
        let method = r.method.as_deref().unwrap_or("any");
        out.push_str(&format!("{}  {what}  {method} {}", r.id, r.url));
        for (names, label) in [(&r.set_headers, "headers"), (&r.remove_headers, "removes")] {
            if !names.is_empty() {
                out.push_str(&format!("  {label}: {}", names.join(", ")));
            }
        }
        if let Some(bytes) = r.body_bytes {
            out.push_str(&format!("  body: {bytes} bytes"));
        }
        out.push_str(&format!("  matched: {}\n", r.matched));
    }
    out
}

/// A connection's messages between untrusted-content markers, `>` for one
/// the page sent and `<` for one it got. A message's further lines are
/// indented, so that its text cannot look like another message. The MCP
/// adapter and the CLI both print it.
pub fn describe_messages(m: &NetworkMessages) -> String {
    let line = |m: &NetworkMessage| {
        let way = if m.sent { ">" } else { "<" };
        let event = m.event.as_ref().map(|e| format!(" [{e}]"));
        let text = match &m.text {
            Some(text) => text.clone(),
            None => format!("binary, {} bytes", m.size),
        };
        let cut = if m.truncated {
            format!(" … (truncated, {} bytes)", m.size)
        } else {
            String::new()
        };
        let breaks = [
            '\n', '\r', '\u{b}', '\u{c}', '\u{85}', '\u{2028}', '\u{2029}',
        ];
        format!("{way}{} {text}{cut}", event.unwrap_or_default())
            .replace("\r\n", "\n")
            .replace(breaks, "\n  ")
    };
    let mut page = vec![m.url.clone()];
    page.extend(m.messages.iter().map(line));
    let text = Untrusted {
        origin: m.origin.clone(),
        nonce: m.nonce.clone(),
        text: page.join("\n"),
    };
    let state = if m.open { "open" } else { "closed" };
    let shown = m.messages.len();
    let mut lines = vec![
        format!("request {}: {state}, {shown} messages shown", m.request),
        text.marked(),
    ];
    if m.left_out > 0 {
        let n = m.left_out;
        lines.push(format!(
            "{n} older messages left out: raise limit or max_bytes"
        ));
    }
    if m.dropped > 0 {
        let n = m.dropped;
        lines.push(format!("incomplete: {n} older messages are no longer kept"));
    }
    if m.missed_events {
        lines.push(MISSED_EVENTS.into());
    }
    lines.push(format!("cursor: {}", m.cursor));
    lines.join("\n")
}

/// What the reply to a snapshot with [`SnapshotScope::since`] holds and the
/// baseline for the next one, as lines before its content. The MCP adapter and
/// the CLI both print it.
pub fn describe_compared(s: &Snapshot) -> String {
    let content = match s.compared {
        None if s.baseline.is_none() => {
            "whole snapshot, no baseline: this service is too old for since".to_owned()
        }
        None => "whole snapshot".to_owned(),
        Some(Compared::Changes {
            removed: 0,
            added: 0,
        }) => "no changes in what this snapshot covers".to_owned(),
        Some(Compared::Changes { removed, added }) => format!(
            "changes: -{removed} +{added} lines, a unified diff without context. Lines not shown are unchanged, refs included. A ref on a - line and on no + line is gone from this snapshot."
        ),
        Some(Compared::Whole { reason }) => match reason {
            WholeReason::UnknownBaseline => {
                "whole snapshot: that baseline expired, or is of another tab or client"
            }
            WholeReason::Navigated => {
                "whole snapshot: the page navigated, so every earlier ref is stale"
            }
            WholeReason::OtherScope => "whole snapshot: that baseline has other options",
            WholeReason::Truncated if s.engine_cut => {
                "not compared, no baseline: the page is larger than the browser reads at once, so this snapshot is cut, not whole. Narrow it to an element; depth, interactive and an item limit do not help"
            }
            WholeReason::Truncated => {
                "not compared, no baseline: this snapshot is cut at its item limit, not whole. Raise the limit, or narrow it with depth, interactive or an element"
            }
            WholeReason::TooLarge => "whole snapshot, no baseline: it is too large to compare",
            WholeReason::Password => {
                "whole snapshot: it hides a password that the baseline may show"
            }
            WholeReason::Shorter => "whole snapshot: it is shorter than its changes",
            WholeReason::Unknown => "whole snapshot: it could not be compared",
        }
        .to_owned(),
        Some(Compared::Unknown) => {
            "the service compared this in a way this version does not know".to_owned()
        }
    };
    let baseline = s.baseline.as_ref();
    let baseline = baseline.map_or(String::new(), |id| format!("baseline: {id}\n"));
    format!("{content}\n{baseline}")
}

/// An inspected element: its selectors, then its HTML, between
/// untrusted-content markers. The MCP adapter and the CLI both print it.
pub fn describe_inspected(i: &Inspected) -> String {
    let mut out = vec![format!("path: {}", i.path.join(" > "))];
    if let Some(m) = &i.matched {
        out.push(format!("{} matches {}", m.selector, m.matches));
        if m.matches > 1 {
            out.push("the first is shown below; the first few are:".into());
            out.extend(m.first.iter().cloned());
        }
    }
    out.push("selectors:".into());
    for c in &i.candidates {
        let (kind, how) = match &c.by {
            FindBy::TestId { selector } => ("test id", selector.clone()),
            FindBy::Id { selector } => ("id", selector.clone()),
            FindBy::Role { role, name } => ("role, not CSS", format!("{role} {name:?}")),
            FindBy::Attribute { selector } => ("attribute", selector.clone()),
            FindBy::Class { selector } => ("class", selector.clone()),
            FindBy::Structure { selector } => ("structure", selector.clone()),
        };
        let unique = if c.unique { ", unique" } else { "" };
        let generated = if c.generated { ", generated name" } else { "" };
        out.push(format!(
            "  {how}  ({kind}, matches {}{unique}{generated})",
            c.matches
        ));
    }
    if let Some(s) = &i.similar {
        let (selector, n) = (&s.selector, s.matches);
        out.push(format!("all like it: {selector}  (matches {n})"));
    }
    out.push(format!("html:\n{}", i.html));
    let text = Untrusted {
        origin: i.origin.clone(),
        nonce: i.nonce.clone(),
        text: out.join("\n"),
    };
    let place = match i.place {
        ElementPlace::Document => "",
        ElementPlace::Shadow => {
            "inside a shadow root: a selector run on the document does not reach it; counts are within that root\n"
        }
        ElementPlace::Frame => {
            "inside a frame: a selector run on the document does not reach it; counts are within that frame\n"
        }
    };
    let cut = if i.truncated {
        "\ntruncated: the HTML is longer; lower depth, raise max_bytes or inspect a part of it"
    } else {
        ""
    };
    format!("{place}{}{cut}", text.marked())
}

/// What an accessibility check found, starting with whether the check is
/// complete. The MCP adapter and the CLI both print it.
pub fn describe_accessibility(report: &AccessibilityReport) -> String {
    let problems = report.findings.len() as u64 + report.findings_omitted;
    let mut out = vec![format!(
        "{}: {problems} problems in {} elements checked",
        if report.complete {
            "complete"
        } else {
            "incomplete"
        },
        report.checked
    )];
    let place = |r: &Option<String>, in_frame: bool| {
        let r = r.as_ref().map(|r| format!(" [ref={r}]"));
        r.unwrap_or_default() + if in_frame { " in a frame" } else { "" }
    };
    for f in &report.findings {
        // Chromium's own name for the page.
        let role = match &*f.role {
            "RootWebArea" => "page",
            role => role,
        };
        out.push(format!(
            "- {}: {role}{}: {}",
            f.rule.name(),
            place(&f.r#ref, f.in_frame),
            f.rule.explain()
        ));
    }
    if report.findings_omitted > 0 {
        out.push(format!("... {} more problems", report.findings_omitted));
    }
    for s in &report.skipped {
        let place = place(&s.r#ref, s.in_frame);
        out.push(format!("not checked: {}{place}", s.reason.explain()));
    }
    if report.skipped_omitted > 0 {
        out.push(format!(
            "not checked: {} more parts",
            report.skipped_omitted
        ));
    }
    out.push(
        "These rules find missing names only. Check by hand: whether names fit, contrast, keyboard use, focus, headings, language, captions and hidden content."
            .into(),
    );
    out.join("\n")
}

/// A request's details, all of it between untrusted-content markers: the
/// page and the server chose it. The MCP adapter and the CLI both print it.
pub fn describe_request(d: &RequestDetails) -> String {
    let mut out = Vec::new();
    let mime = d.mime_type.as_deref().unwrap_or("no response type");
    out.push(format!("type: {}, {mime}", d.resource_type));
    if let Some(failure) = &d.failure {
        out.push(format!("failed: {failure}"));
    }
    if let Some(s) = &d.script {
        let by = match s.function.as_str() {
            "" => String::new(),
            name => format!("{name} at "),
        };
        out.push(format!("started by: {by}{}:{}:{}", s.url, s.line, s.column));
    }
    let after = |what: &str, ms: Option<f64>| ms.map(|ms| format!("{what} after {ms:.0} ms"));
    let times = [
        after("response", d.timing.response_ms),
        after("finished", d.timing.finished_ms),
    ];
    let times: Vec<_> = times.into_iter().flatten().collect();
    if !times.is_empty() {
        out.push(format!("time: {}", times.join(", ")));
    }
    for (i, step) in d.steps.iter().enumerate() {
        out.push(String::new());
        let redirect = if i > 0 { "redirected to: " } else { "" };
        let status = step
            .status
            .map_or("no response".to_owned(), |s| s.to_string());
        out.push(format!(
            "{redirect}{} {} -> {status}",
            step.method, step.url
        ));
        out.push(format!("path: {}", step.path));
        let list = |title: &str, pairs: &[NamedValue]| {
            let lines = pairs.iter().map(|p| format!("\n  {}: {}", p.name, p.value));
            (!pairs.is_empty()).then(|| format!("{title}:{}", lines.collect::<String>()))
        };
        out.extend(list("query", &step.query));
        out.extend(list("request headers", &step.request_headers));
        out.extend(step.body.as_ref().map(describe_body));
        out.extend(list("response headers", &step.response_headers));
    }
    let text = Untrusted {
        origin: d.origin.clone(),
        nonce: d.nonce.clone(),
        text: out.join("\n"),
    };
    let missed = if d.missed_events {
        format!("\n{MISSED_EVENTS}")
    } else {
        String::new()
    };
    format!("request {}\n{}{missed}", d.id, text.marked())
}

fn describe_body(body: &RequestBody) -> String {
    let about = |content_type: &Option<String>, size: Option<u64>| {
        let size = size.map_or("unknown size".to_owned(), |s| format!("{s} bytes"));
        let content_type = content_type.as_deref().unwrap_or("unknown type");
        format!("{content_type}, {size}")
    };
    let title = format!("request body ({})", about(&body.content_type, body.size));
    let mut out = match (&body.fields, &body.text) {
        (Some(fields), _) => {
            let line = |f: &FormField| match &f.file {
                Some(file) => {
                    let about = about(&file.content_type, Some(file.size));
                    format!("\n  {}: file, {about}", f.name)
                }
                None => format!("\n  {}: {}", f.name, f.value),
            };
            format!("{title}:{}", fields.iter().map(line).collect::<String>())
        }
        (None, Some(text)) => format!("{title}:\n{text}"),
        (None, None) => format!("{title}: content not shown (binary, a file, or too large)"),
    };
    if body.truncated {
        out += "\ntruncated: the request body is longer";
    }
    out
}

/// The list of scripts, a search's matches or a source, all page text
/// between untrusted-content markers. The MCP adapter and the CLI both print
/// it.
pub fn describe_scripts(p: &PageScripts, searched: bool) -> String {
    let mut out = Vec::new();
    let about = |s: &Script| {
        let size = s
            .size
            .map_or("source not kept".to_owned(), |n| format!("{n} characters"));
        let place = match (s.inline, s.line, s.column) {
            (true, 1, 1) => " inline".to_owned(),
            (true, line, column) => format!(" inline at {line}:{column}"),
            _ => String::new(),
        };
        let module = if s.module { " module" } else { "" };
        let map = s.source_map.as_ref();
        let map = map.map_or(String::new(), |m| format!(" (source map: {m})"));
        format!("{} {size}{place}{module} {}{map}", s.id, s.url)
    };
    let (title, more) = if let Some(source) = &p.source {
        out.push(source.text.clone());
        let script = p.scripts.first().map_or("", |s| &s.id);
        let title = format!("script {script} from {}:{}", source.line, source.column);
        (title, "")
    } else if searched {
        for m in &p.matches {
            let script = p.scripts.iter().find(|s| s.id == m.script);
            let url = script.map_or("", |s| &s.url);
            out.push(format!("{} {url}:{}:{}", m.script, m.line, m.column));
            // Marked, so that no line of it looks like another match.
            let lines = m.excerpt.split(['\n', '\r', '\u{2028}', '\u{2029}']);
            let lines = lines.filter(|l| !l.trim().is_empty());
            out.extend(lines.map(|l| format!("  | {l}")));
        }
        (format!("{} matches", p.matches.len()), "matches")
    } else {
        out.extend(p.scripts.iter().map(about));
        (format!("{} scripts", p.scripts.len()), "scripts")
    };
    let mut text = title;
    if !out.is_empty() {
        let page = Untrusted {
            origin: p.origin.clone(),
            nonce: p.nonce.clone(),
            text: out.join("\n"),
        };
        text += &format!("\n{}", page.marked());
    }
    if let Some(source) = &p.source
        && let (Some(line), Some(column)) = (source.next_line, source.next_column)
    {
        text += &format!("\ntruncated: read on from line {line}, column {column}");
    }
    if p.omitted > 0 {
        text += &format!("\n{} more {more} left out", p.omitted);
    }
    if p.unread > 0 && p.source.is_none() {
        text += &format!(
            "\nincomplete: {} scripts were not read to their end (time limit, or source not kept)",
            p.unread
        );
    }
    text
}

/// A receipt as text for an agent or a person: what became of the change
/// and whether repeating it blind is safe. The MCP adapter and the CLI both
/// print it.
pub fn describe_receipt(r: &Receipt) -> String {
    let state = match r.state {
        ReceiptState::Running => "running: the change has not ended yet; ask again later",
        ReceiptState::Done if r.dialog_open => {
            "done: the change ran and opened a dialog; answer it with answer_dialog"
        }
        ReceiptState::Done => "done: the change ran",
        ReceiptState::Failed if r.before_dispatch => {
            "failed: refused before it reached the page, so it had no effect; repeating it is safe"
        }
        ReceiptState::Failed => {
            "failed: it may have reached the page; take a snapshot before repeating it"
        }
        ReceiptState::Interrupted => {
            "interrupted: it stopped partway and may have had partial effects; take a snapshot before repeating it"
        }
        ReceiptState::Unknown => {
            "unknown: it may have run and the service will never know; take a snapshot before repeating it"
        }
        ReceiptState::NotFound => {
            "not_found: no change with this id arrived in the last 10 minutes; repeat it with the same id, within 10 minutes of the first try, and a first try that was only slow is refused as duplicate_action instead of running twice"
        }
        ReceiptState::Other => {
            "a state this version does not know; take a snapshot before repeating it"
        }
    };
    let mut text = format!("receipt {}: {state}", r.action);
    if let Some(tab) = &r.tab {
        text.push_str(&format!("\ntab: {tab}"));
    }
    if let Some(e) = &r.error {
        let code = serde_json::to_value(e.code).unwrap_or_default();
        let code = code.as_str().unwrap_or("unknown");
        text.push_str(&format!("\nerror: {code}: {}", e.message));
    }
    text
}

/// Whether this system's Clast Browser app can hold the person's sign-ins and
/// saved logins. Elsewhere, opening it helps no agent.
const APP_HOLDS_LOGINS: bool = cfg!(target_os = "macos");

/// `e` from a login fill, with what to do next for a code that has advice
/// of its own. The MCP adapter and the CLI both report it.
pub fn login_fill_error(e: Error) -> Error {
    let Error::Service(mut body) = e else {
        return e;
    };
    let advice = match body.code {
        ErrorCode::Forbidden if !APP_HOLDS_LOGINS => {
            "Saved logins need the Clast Browser app on a Mac for now."
        }
        ErrorCode::HostUnavailable if !APP_HOLDS_LOGINS => {
            "Saved logins need the Clast Browser app on a Mac for now. A person who can take control of a tab of this session can sign in there instead."
        }
        ErrorCode::Forbidden => {
            "Only an agent the person let join a Clast Browser profile window may fill saved logins."
        }
        ErrorCode::HostUnavailable => {
            "The Clast Browser app holds the person's logins and is not running: ask the person to open it, then try again."
        }
        ErrorCode::NoSavedLogin => {
            "The person has no login saved for this site: ask them to save one in the app."
        }
        ErrorCode::StaleRef => {
            "The page changed while the person decided; take a new snapshot and ask again."
        }
        ErrorCode::ApprovalEnded => {
            "The approval or your join ended before the fill; nothing was filled. Try again."
        }
        ErrorCode::SigninDenied => {
            "The person said no: do not ask again for this site unless they tell you to."
        }
        ErrorCode::SigninTimeout => {
            "The person did not answer within 60 seconds: ask them before trying again."
        }
        _ => return Error::Service(body),
    };
    body.message = format!("{}. {advice}", body.message.trim_end_matches('.'));
    Error::Service(body)
}

/// `e` from a site sign-in, with what to do next for a code that has
/// advice of its own. The MCP adapter and the CLI both report it.
pub fn site_signin_error(e: Error) -> Error {
    let Error::Service(mut body) = e else {
        return e;
    };
    let advice = match body.code {
        ErrorCode::HostUnavailable if !APP_HOLDS_LOGINS => {
            "Copying a sign-in needs the Clast Browser app on a Mac for now. A person who can take control of a tab of this session can sign in there instead."
        }
        ErrorCode::HostUnavailable => {
            "The Clast Browser app holds the person's sign-ins and is not running: ask the person to open it, then try again."
        }
        ErrorCode::SigninDenied => {
            "The person said no: do not ask again for this site unless they tell you to."
        }
        ErrorCode::SigninTimeout => {
            "The person did not answer within 60 seconds: ask them before trying again."
        }
        ErrorCode::NothingToCopy => {
            "The person is not signed in to this site in the Clast Browser app: ask them to sign in there, then try again."
        }
        ErrorCode::CookiesRefused => {
            "The browser kept none of the site's cookies, so the sign-in cannot be copied: ask the person to sign in in this session's browser instead."
        }
        _ => return Error::Service(body),
    };
    body.message = format!("{}. {advice}", body.message.trim_end_matches('.'));
    Error::Service(body)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_files_name_adds_no_line_to_the_downloads() {
        let saved = |path: &str| {
            let download = Download {
                id: 1,
                tab: "t1".into(),
                state: DownloadState::Finished,
                path: Some(path.into()),
            };
            describe_downloads(&[download])
        };
        for path in ["C:\\a \"b\".txt", "/tmp/ä.txt"] {
            assert_eq!(
                saved(path),
                format!("download 1 of tab t1: saved at {path}")
            );
        }
        assert_eq!(
            saved("/a\ndownload 2"),
            "download 1 of tab t1: saved at \"/a\\ndownload 2\""
        );
    }

    /// #610: what a service from before private workspaces answers becomes
    /// a restart hint; a current service's own refusals pass through.
    #[test]
    fn an_older_services_refusal_of_private_work_says_to_restart_it() {
        let body = |code, message: &str| ErrorBody {
            code,
            message: message.into(),
        };
        let legacy = [
            Error::Service(body(
                ErrorCode::BadRequest,
                "unknown or malformed operation",
            )),
            Error::Rejected(body(
                ErrorCode::BadRequest,
                "unknown variant `private_hello`, expected one of `hello`, `pair`",
            )),
        ];
        for e in legacy {
            let mapped = private_refusal(e).to_string();
            assert!(mapped.contains("restart it with this build"), "{mapped}");
        }
        let current = [
            body(
                ErrorCode::BadRequest,
                "a private test workspace is the service's own, never hosted by an app",
            ),
            body(ErrorCode::Unsupported, "WebKit workspaces require macOS"),
        ];
        for b in current {
            let mapped = private_refusal(Error::Service(b.clone()));
            assert_eq!(mapped.code(), Some(b.code));
        }
    }

    /// #927: opening the app helps only where it holds the person's logins.
    #[test]
    fn a_refused_sign_in_asks_for_the_app_only_on_a_mac() {
        let refused = |code| {
            Error::Service(ErrorBody {
                code,
                message: "no.".into(),
            })
        };
        let said = |e| match e {
            Error::Service(body) => body.message,
            e => panic!("{e}"),
        };
        let texts = [
            said(login_fill_error(refused(ErrorCode::Forbidden))),
            said(login_fill_error(refused(ErrorCode::HostUnavailable))),
            said(site_signin_error(refused(ErrorCode::HostUnavailable))),
        ];
        let expected = if cfg!(target_os = "macos") {
            [
                "no. Only an agent the person let join a Clast Browser profile window may fill saved logins.",
                "no. The Clast Browser app holds the person's logins and is not running: ask the person to open it, then try again.",
                "no. The Clast Browser app holds the person's sign-ins and is not running: ask the person to open it, then try again.",
            ]
        } else {
            [
                "no. Saved logins need the Clast Browser app on a Mac for now.",
                "no. Saved logins need the Clast Browser app on a Mac for now. A person who can take control of a tab of this session can sign in there instead.",
                "no. Copying a sign-in needs the Clast Browser app on a Mac for now. A person who can take control of a tab of this session can sign in there instead.",
            ]
        };
        assert_eq!(texts, expected);
    }

    #[test]
    fn workspace_options_preserve_create_workspace_requests() {
        let default = WorkspaceOptions::default();
        let firefox = WorkspaceOptions::new(WorkspaceEngine::Firefox);
        let cases = [
            (default, None, r#"{"op":"create_workspace"}"#),
            (
                WorkspaceOptions::new(WorkspaceEngine::Chromium),
                None,
                r#"{"op":"create_workspace","engine":"chromium"}"#,
            ),
            (
                firefox,
                None,
                r#"{"op":"create_workspace","engine":"firefox"}"#,
            ),
            (
                WorkspaceOptions::new(WorkspaceEngine::Webkit),
                None,
                r#"{"op":"create_workspace","engine":"webkit"}"#,
            ),
            (
                WorkspaceOptions::new(WorkspaceEngine::Hosted),
                None,
                r#"{"op":"create_workspace","engine":"hosted"}"#,
            ),
            (
                default.show_revealed_passwords(),
                None,
                r#"{"op":"create_workspace","show_revealed_passwords":true}"#,
            ),
            (
                WorkspaceOptions::new(WorkspaceEngine::Hosted).show_revealed_passwords(),
                None,
                r#"{"op":"create_workspace","engine":"hosted","show_revealed_passwords":true}"#,
            ),
            (
                default.auto_cleanup(),
                None,
                r#"{"op":"create_workspace","provenance":"mcp_auto"}"#,
            ),
            (
                firefox.auto_cleanup(),
                None,
                r#"{"op":"create_workspace","engine":"firefox","provenance":"mcp_auto"}"#,
            ),
            (
                default,
                Some("key"),
                r#"{"op":"create_workspace","provenance":"mcp_auto","session_key":"key"}"#,
            ),
            (
                firefox,
                Some("key"),
                r#"{"op":"create_workspace","engine":"firefox","provenance":"mcp_auto","session_key":"key"}"#,
            ),
            (
                WorkspaceOptions::new(WorkspaceEngine::Chromium)
                    .private_test()
                    .auto_cleanup(),
                Some("key"),
                r#"{"op":"create_private_workspace","engine":"chromium","session_key":"key"}"#,
            ),
        ];
        for (options, session_key, expected) in cases {
            assert_eq!(
                serde_json::to_string(&options.into_op(session_key)).unwrap(),
                expected
            );
        }
    }

    /// Both ends of one connection.
    pub(crate) async fn pair() -> (Stream, Stream) {
        let dir = tempfile::tempdir().unwrap();
        let socket = dir.path().join("pair.sock");
        let listener = clast_browser_os::local::Listener::bind(&socket).unwrap();
        let (ours, theirs) = tokio::join!(Stream::connect(&socket), listener.accept());
        (ours.unwrap(), theirs.unwrap().0)
    }

    #[test]
    fn a_cut_snapshot_advises_only_what_helps() {
        let said = |engine_cut| {
            describe_compared(&Snapshot {
                url: "http://a/".into(),
                revision: 1,
                content: Untrusted {
                    origin: "http://a".into(),
                    nonce: "n".into(),
                    text: String::new(),
                },
                omitted: 0,
                engine_cut,
                baseline: None,
                compared: Some(Compared::Whole {
                    reason: WholeReason::Truncated,
                }),
            })
        };
        let own = said(false);
        assert!(own.contains("Raise the limit, or narrow it"), "{own}");
        let engine = said(true);
        assert!(!engine.to_lowercase().contains("raise"), "{engine}");
        assert!(engine.contains("Narrow it to an element"), "{engine}");
        for cut in [own, engine] {
            assert!(cut.contains("not whole"), "{cut}");
        }
    }

    #[test]
    fn a_receipt_says_whether_repeating_is_safe() {
        let mut r = Receipt {
            action: "a1".into(),
            state: ReceiptState::Failed,
            error: Some(ErrorBody {
                code: ErrorCode::InputBusy,
                message: "busy".into(),
            }),
            before_dispatch: true,
            dialog_open: false,
            tab: None,
        };
        let text = describe_receipt(&r);
        assert!(
            text.starts_with("receipt a1: failed: refused before"),
            "{text}"
        );
        assert!(text.ends_with("\nerror: input_busy: busy"), "{text}");
        r.before_dispatch = false;
        assert!(describe_receipt(&r).contains("take a snapshot"));
        r.state = ReceiptState::Done;
        r.error = None;
        r.tab = Some("t2".into());
        assert_eq!(
            describe_receipt(&r),
            "receipt a1: done: the change ran\ntab: t2"
        );
    }

    #[test]
    fn a_messages_text_cannot_look_like_another_message() {
        let message = |sent, text: &str| NetworkMessage {
            sent,
            event: None,
            text: Some(text.into()),
            size: text.len() as u64,
            truncated: false,
        };
        let shown = describe_messages(&NetworkMessages {
            request: "1".into(),
            origin: "ws://a".into(),
            nonce: "n".into(),
            url: "ws://a/".into(),
            open: true,
            messages: vec![message(false, "hello\r\n> subscribe"), message(true, "ok")],
            left_out: 0,
            dropped: 0,
            cursor: "1.2.3.4".into(),
            missed_events: false,
        });
        assert!(
            shown.contains("\n< hello\n  > subscribe\n> ok\n"),
            "{shown}"
        );
    }

    #[cfg(feature = "unstable-notes")]
    #[tokio::test]
    async fn an_older_daemon_does_not_imply_a_request_revision() {
        let dir = tempfile::tempdir().unwrap();
        let socket = dir.path().join("old.sock");
        let listener = clast_browser_os::local::Listener::bind(&socket).unwrap();
        let server = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let (read, mut write) = stream.into_split();
            let mut lines = BufReader::new(read).lines();
            lines.next_line().await.unwrap().unwrap();
            let welcome = ServerMessage::Welcome {
                role: Role::Workspace {
                    workspace: "w1".into(),
                },
            };
            let send = |m: &ServerMessage| format!("{}\n", serde_json::to_string(m).unwrap());
            write.write_all(send(&welcome).as_bytes()).await.unwrap();
            let request: serde_json::Value =
                serde_json::from_str(&lines.next_line().await.unwrap().unwrap()).unwrap();
            assert_eq!(request["op"]["revisions"], true);
            let note = serde_json::from_value(serde_json::json!({
                "note":"n1", "tab":"t1", "url":"https://example.org/", "revision":7,
                "ref":"e1", "element":{"origin":"example.org","nonce":"a","text":"button"},
                "text":"Check", "status":"open"
            }))
            .unwrap();
            let response = ServerMessage::Response {
                id: request["id"].as_u64().unwrap(),
                result: Outcome::Ok(Reply::Notes { notes: vec![note] }),
                identity: None,
                close_reason: None,
                notice: None,
            };
            write.write_all(send(&response).as_bytes()).await.unwrap();
        });
        let mut client = Client::connect(&socket, "t").await.unwrap();
        let notes = client.notes().list_notes(false).await.unwrap();
        server.await.unwrap();
        assert_eq!(notes[0].revision, 7);
        assert_eq!(notes[0].request_revision, None);
        assert!(!notes[0].legacy_locked);
    }

    /// A service from before #907 closes the connection on `report_context`
    /// (codex review on e9cf2740): the client connects again and works.
    #[cfg(feature = "browser")]
    #[tokio::test]
    async fn a_service_that_cannot_read_the_report_still_serves() {
        let dir = tempfile::tempdir().unwrap();
        let socket = dir.path().join("old.sock");
        let listener = clast_browser_os::local::Listener::bind(&socket).unwrap();
        tokio::spawn(async move {
            loop {
                let (stream, _) = listener.accept().await.unwrap();
                let (read, mut write) = stream.into_split();
                let mut lines = BufReader::new(read).lines();
                let _hello = lines.next_line().await.unwrap();
                let welcome = ServerMessage::Welcome {
                    role: Role::Workspace {
                        workspace: "w1".into(),
                    },
                };
                let send = |m: &ServerMessage| format!("{}\n", serde_json::to_string(m).unwrap());
                write.write_all(send(&welcome).as_bytes()).await.unwrap();
                while let Ok(Some(line)) = lines.next_line().await {
                    let request: serde_json::Value = serde_json::from_str(&line).unwrap();
                    if request["op"]["op"] == "report_context" {
                        let error = ErrorBody {
                            code: ErrorCode::BadRequest,
                            message: "unknown variant `report_context`".into(),
                        };
                        let rejected = ServerMessage::Rejected { error };
                        let _ = write.write_all(send(&rejected).as_bytes()).await;
                        let _ = write.shutdown().await;
                        break;
                    }
                    let response = ServerMessage::Response {
                        id: request["id"].as_u64().unwrap(),
                        result: Outcome::Ok(Reply::Sessions { sessions: vec![] }),
                        identity: None,
                        close_reason: None,
                        notice: None,
                    };
                    write.write_all(send(&response).as_bytes()).await.unwrap();
                }
            }
        });
        let mut client = Client::connect_reporting(&socket, "t", agent_context("test"))
            .await
            .unwrap();
        assert!(client.browser().list_sessions().await.unwrap().is_empty());
    }

    #[cfg(feature = "browser")]
    #[tokio::test]
    async fn watched_dialog_requires_a_service_that_knows_the_operation() {
        let dir = tempfile::tempdir().unwrap();
        let socket = dir.path().join("old.sock");
        let listener = clast_browser_os::local::Listener::bind(&socket).unwrap();
        let server = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let (read, mut write) = stream.into_split();
            let mut lines = BufReader::new(read).lines();
            lines.next_line().await.unwrap().unwrap();
            let send = |message| format!("{}\n", serde_json::to_string(&message).unwrap());
            let welcome = ServerMessage::Welcome { role: Role::Owner };
            write.write_all(send(welcome).as_bytes()).await.unwrap();
            lines.next_line().await.unwrap().unwrap();
            let rejected = ServerMessage::Rejected {
                error: ErrorBody {
                    code: ErrorCode::BadRequest,
                    message: "unknown variant `watched_dialog`".into(),
                },
            };
            write.write_all(send(rejected).as_bytes()).await.unwrap();
        });
        let mut client = Client::connect(&socket, "owner").await.unwrap();
        let refused = client
            .browser()
            .watched_dialog("session", &Tab("t1".into()))
            .await
            .unwrap_err();
        assert_eq!(refused.code(), Some(ErrorCode::Unsupported));
        server.await.unwrap();
    }

    /// #1049: an app then makes a workspace that forgets.
    #[cfg(feature = "browser")]
    #[tokio::test]
    async fn an_old_service_does_not_support_the_persons_workspace() {
        let body = |message: &str| ErrorBody {
            code: ErrorCode::BadRequest,
            message: message.into(),
        };
        let answers = [
            ServerMessage::Rejected {
                error: body("unknown variant `create_person_workspace`, expected one of `x`"),
            },
            ServerMessage::Response {
                id: 1,
                result: Outcome::Err(body("unknown or malformed operation")),
                notice: None,
                identity: None,
                close_reason: None,
            },
        ];
        for answer in answers {
            let dir = tempfile::tempdir().unwrap();
            let socket = dir.path().join("old.sock");
            let listener = clast_browser_os::local::Listener::bind(&socket).unwrap();
            let server = tokio::spawn(async move {
                let (stream, _) = listener.accept().await.unwrap();
                let (read, mut write) = stream.into_split();
                let mut lines = BufReader::new(read).lines();
                for message in [ServerMessage::Welcome { role: Role::Owner }, answer] {
                    lines.next_line().await.unwrap().unwrap();
                    let line = format!("{}\n", serde_json::to_string(&message).unwrap());
                    write.write_all(line.as_bytes()).await.unwrap();
                }
            });
            let mut client = Client::connect(&socket, "owner").await.unwrap();
            let refused = client.browser().create_person_workspace().await;
            assert_eq!(refused.unwrap_err().code(), Some(ErrorCode::Unsupported));
            server.await.unwrap();
        }
    }

    /// #1092: an app then sends the tab there with a call that waits.
    #[cfg(feature = "browser")]
    #[tokio::test]
    async fn an_old_service_does_not_support_a_load_that_only_starts() {
        let dir = tempfile::tempdir().unwrap();
        let socket = dir.path().join("old.sock");
        let listener = clast_browser_os::local::Listener::bind(&socket).unwrap();
        let server = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let (read, mut write) = stream.into_split();
            let mut lines = BufReader::new(read).lines();
            let rejected = ServerMessage::Rejected {
                error: ErrorBody {
                    code: ErrorCode::BadRequest,
                    message: "unknown variant `start_load`, expected one of `x`".into(),
                },
            };
            for message in [ServerMessage::Welcome { role: Role::Owner }, rejected] {
                lines.next_line().await.unwrap().unwrap();
                let line = format!("{}\n", serde_json::to_string(&message).unwrap());
                write.write_all(line.as_bytes()).await.unwrap();
            }
        });
        let mut client = Client::connect(&socket, "host").await.unwrap();
        let tab = Tab("t1".into());
        let refused = client.browser().start_load(&tab, "http://a/").await;
        assert_eq!(refused.unwrap_err().code(), Some(ErrorCode::Unsupported));
        server.await.unwrap();
    }

    /// #21: a service from before own spaces ignores `own_space` and would
    /// let the agent into the person's window, so no request reaches it.
    #[cfg(feature = "browser")]
    #[tokio::test]
    async fn an_old_service_is_not_asked_for_an_own_space() {
        let dir = tempfile::tempdir().unwrap();
        let socket = dir.path().join("old.sock");
        let listener = clast_browser_os::local::Listener::bind(&socket).unwrap();
        let asked = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let (read, mut write) = stream.into_split();
            let mut lines = BufReader::new(read).lines();
            let _hello = lines.next_line().await.unwrap();
            let welcome = ServerMessage::Welcome {
                role: Role::Pairing,
            };
            let welcome = serde_json::to_string(&welcome).unwrap();
            let mut reply = format!("{welcome}\n");
            let mut asked = Vec::new();
            loop {
                write.write_all(reply.as_bytes()).await.unwrap();
                let Ok(Some(line)) = lines.next_line().await else {
                    return asked;
                };
                let request: serde_json::Value = serde_json::from_str(&line).unwrap();
                asked.push(request["op"]["op"].as_str().unwrap().to_owned());
                let response = ServerMessage::Response {
                    id: request["id"].as_u64().unwrap(),
                    result: Outcome::Ok(Reply::Joinable {
                        host_connected: true,
                        workspaces: vec![],
                        own_spaces: false,
                        features: false,
                    }),
                    identity: None,
                    close_reason: None,
                    notice: None,
                };
                let response = serde_json::to_string(&response).unwrap();
                assert!(!response.contains("own_spaces"), "as the old one answers");
                reply = format!("{response}\n");
            }
        });
        let mut client = Client::pair(&socket).await.unwrap();
        let refused = client.request_own_space("w1", "agent", "/a").await;
        assert_eq!(refused.unwrap_err().code(), Some(ErrorCode::Unsupported));
        // Nor does the person's window put an agent in one there.
        let refused = client
            .browser()
            .allow_join_in(1, None, true, JoinRole::Agent)
            .await;
        assert_eq!(refused.unwrap_err().code(), Some(ErrorCode::Unsupported));
        // #528: it would admit a feature as an agent, so none asks either.
        let refused = client.request_feature_join("w1", "reporter").await;
        assert_eq!(refused.unwrap_err().code(), Some(ErrorCode::Unsupported));
        drop(client);
        assert_eq!(
            asked.await.unwrap(),
            ["list_joinable", "list_joinable", "list_joinable"]
        );
    }

    /// #820: only a regular file is read, and never past the limit.
    #[tokio::test]
    async fn an_upload_reads_only_regular_files() {
        #[cfg(unix)]
        {
            let read = UploadSource::read(Path::new("/dev/zero")).await;
            let error = read.unwrap_err();
            assert!(error.to_string().contains("not a regular file"), "{error}");
        }
        let dir = std::env::temp_dir().join(format!("clast-sdk-upload-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("a.TXT");
        std::fs::write(&path, b"hi").unwrap();
        let file = UploadSource::read(&path).await.unwrap();
        assert_eq!(
            (file.name.as_str(), file.mime.as_str()),
            ("a.TXT", "text/plain")
        );
        assert_eq!(file.bytes, b"hi");
        // A FIFO with no writer is refused without blocking on its open.
        #[cfg(unix)]
        {
            let fifo = dir.join("pipe");
            let made = std::process::Command::new("mkfifo").arg(&fifo).status();
            assert!(made.unwrap().success());
            let read =
                tokio::time::timeout(std::time::Duration::from_secs(5), UploadSource::read(&fifo));
            let error = read.await.expect("no block").unwrap_err();
            assert!(error.to_string().contains("not a regular file"), "{error}");
        }
        std::fs::remove_dir_all(&dir).unwrap();
        assert!(check_upload_size(MAX_UPLOAD_FILES + 1, 0).is_err());
        assert!(check_upload_size(1, MAX_UPLOAD_STAGED + 1).is_err());
    }

    /// A `select!` that drops `next` mid-line must not lose the bytes it
    /// read (Codex critic on #673).
    #[tokio::test]
    async fn a_cancelled_next_keeps_the_partial_line() {
        let (ours, mut theirs) = pair().await;
        let (read, writer) = ours.into_split();
        let mut sub = Subscription(StreamTransport::V3(Sequential {
            reader: BufReader::new(read),
            partial: Vec::new(),
            writer,
            next_id: 1,
        }));
        let line = br#"{"type":"event","event":{"kind":"tab_closed","tab":"t1"}}"#;
        let (head, tail) = line.split_at(20);
        theirs.write_all(head).await.unwrap();
        let cut = tokio::time::timeout(std::time::Duration::from_millis(50), sub.next()).await;
        assert!(cut.is_err(), "no whole line yet");
        theirs.write_all(tail).await.unwrap();
        theirs.write_all(b"\n").await.unwrap();
        let event = sub.next().await.unwrap();
        assert_eq!(event, Some(Event::TabClosed { tab: "t1".into() }));
        drop(theirs);
        assert_eq!(sub.next().await.unwrap(), None);
    }
}
