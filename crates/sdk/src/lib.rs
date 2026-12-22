//! Client for the clast browser service (0.x). An app that shows a workspace's
//! tabs itself serves them through [`host`].
//!
//! ```no_run
//! # async fn demo(owner_token: &str) -> Result<(), clast_browser_sdk::Error> {
//! use clast_browser_sdk::Client;
//! let socket = "/run/user/1000/clast-browser.sock";
//! let grant = Client::connect(socket, owner_token).await?.create_workspace().await?;
//! let mut ws = Client::connect(socket, &grant.token).await?;
//! let tab = ws.open_tab(Some("https://example.com")).await?;
//! let snap = ws.snapshot(&tab).await?;
//! println!("{}", snap.content.marked());
//! # Ok(()) }
//! ```

use std::collections::BTreeMap;
use std::path::Path;

mod endpoint;
pub mod host;
mod site_brief;
mod start;
mod unit;
mod v4;
pub use clast_browser_protocol::settings;
pub use clast_browser_protocol::{
    BriefAction, BriefElement, BriefEndpoint, BriefField, BriefGap, BriefSource, BriefType,
    SiteBrief,
};
pub use endpoint::{
    Endpoint, HostedTokens, parse_workspace_engine, session_key, workspace_engine_from_env,
};
pub use site_brief::describe_site_brief;
pub use start::{Ensured, serve_args, socket_locked};
pub use v4::{MultiplexClient, MultiplexReply, MultiplexResponse};

use base64::Engine as _;
use clast_browser_os::local::{ReadHalf, Stream, WriteHalf};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

pub use clast_browser_protocol::WatchedDialog;
pub use clast_browser_protocol::{AgentMark, TabAgent};
pub use clast_browser_protocol::{
    Area, Bounds, CaptureGeometry, Condition, ConsoleLog, ConsoleMessage, Contributor, Dialog,
    DialogKind, ErrorBody, ErrorCode, Event, EvidenceHandle, EvidenceKind, Extracted, FailedStep,
    GrantEntry, JoinEnd, JoinRole, JoinScope, Joinable, Level, LoadState, LoadTimings, LongTask,
    MAX_EXTRACT_BYTES, MAX_SLEEP_MS, MarkerOutline, NetworkLog, NetworkRequest, Note, NoteAnswer,
    NoteCapture, NoteCaptureTarget, NoteImage, NoteMarkers, NoteRound, NoteStatus, Notice,
    Provenance, Recording, ResponseBody, Role, SessionInfo, SessionState, Snapshot, SnapshotScope,
    Step, Target, TraceSummary, Untrusted, Usage, WORKFLOW_DEADLINE_MS, WorkflowReport,
    WorkflowStep, WorkspaceEngine, same_page,
};
pub use clast_browser_protocol::{BUILD_ID, BrowserMode, CloseReason, ReplyIdentity};
pub use clast_browser_protocol::{BrowserStats, ProcessStats, SessionStats, Stats, TabStats};
pub use clast_browser_protocol::{Capability, Op, Reply, WorkspaceCapabilities};
use clast_browser_protocol::{ClientMessage, Outcome, PROTOCOL_VERSION, ServerMessage};
pub use clast_browser_protocol::{
    CookieSameSite, LoginField, SigninEntry, SigninKind, SigninScope, SiteCookie,
};
pub use clast_browser_protocol::{
    DRIVE_KEYS, DriveInput, FrameFormat, MAX_DRIVE_SCALE, Popup, PopupOption,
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
pub use clast_browser_protocol::{PageScripts, Script, ScriptMatch, ScriptSource, ScriptsQuery};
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

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("socket: {0}")]
    Io(#[from] std::io::Error),
    #[error("protocol: {0}")]
    Protocol(String),
    /// The service refused the connection (bad token, version).
    #[error("rejected: {0:?}")]
    Rejected(ErrorBody),
    /// The service ran the request and it failed.
    #[error("{:?}: {}", .0.code, .0.message)]
    Service(ErrorBody),
    /// The call ran and opened a modal dialog, so it did not wait for it to
    /// close ([`Reply::DialogOpen`]); whatever it would have returned is
    /// lost. Answer with [`Client::answer_dialog`]. Later changes to the
    /// tab fail with [`ErrorCode::DialogOpen`] until then.
    #[error("the call opened a {:?} dialog", .0.kind)]
    DialogOpened(Box<Dialog>),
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
            .ok_or_else(|| Error::Protocol(format!("{} has no file name", path.display())))?
            .to_owned();
        let not_regular = || Error::Protocol(format!("{} is not a regular file", path.display()));
        let mut open = tokio::fs::OpenOptions::new();
        open.read(true);
        // A FIFO with no writer would block the open; regular files ignore
        // the flag.
        #[cfg(unix)]
        open.custom_flags(libc::O_NONBLOCK);
        let file = open.open(path).await?;
        if !file.metadata().await?.is_file() {
            return Err(not_regular());
        }
        let mut bytes = Vec::new();
        file.take(limit + 1).read_to_end(&mut bytes).await?;
        if bytes.len() as u64 > limit {
            let e = format!("{} has more than {limit} bytes", path.display());
            return Err(Error::Protocol(e));
        }
        Ok(Self {
            mime: mime_of(&name).to_owned(),
            bytes,
            name,
        })
    }
}

/// Refuses an upload the service could not stage, before anything is sent
/// or read.
fn check_upload_size(files: usize, total: u64) -> Result<()> {
    if files == 0 || files > MAX_UPLOAD_FILES {
        let e = format!("an upload sets 1 to {MAX_UPLOAD_FILES} files, not {files}");
        return Err(Error::Protocol(e));
    }
    if total > MAX_UPLOAD_STAGED {
        let e = format!("the files have {total} bytes; at most {MAX_UPLOAD_STAGED} at once");
        return Err(Error::Protocol(e));
    }
    Ok(())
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

/// What [`Client::request_site_signin`] copied: `copied` cookies the
/// workspace's browser now holds as the profile does, and the names of
/// those it refused.
#[derive(Debug, Clone, PartialEq)]
pub struct SiteSignin {
    pub scope: SigninScope,
    pub copied: u64,
    pub refused: Vec<String>,
}

/// What [`Client::fill_login`] filled: the saved login `username` of
/// `site` into a `field`. `value` is `[secret]` for a password field and
/// the username for a username field: the password never reaches the
/// service or the agent.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LoginFill {
    pub site: String,
    pub username: String,
    pub value: String,
    pub field: LoginField,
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

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Tab(pub String);

#[derive(Debug, Clone)]
pub struct TabInfo {
    pub url: String,
    pub title: Untrusted,
    pub revision: u64,
    pub can_go_back: bool,
    pub can_go_forward: bool,
}

/// What [`Client::journal_save`] wrote.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SavedWorkflow {
    /// The file, on the service's machine.
    pub path: String,
    pub steps: u32,
    /// The `value_N` variables a replay needs.
    pub variables: Vec<String>,
    /// The `secret_N` references a replay needs.
    pub secrets: Vec<String>,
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

/// One open tab from [`Client::list_tabs`] or [`Client::session_tabs`].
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
    /// The tab whose page opened this one, by a link or `window.open`;
    /// `None` for a tab a client opened.
    pub opener: Option<Tab>,
}

/// Which requests [`Client::network`] returns; the default is all of them.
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

impl NetworkFilter<'_> {
    /// What the service leaves to the client: the type and the method, which
    /// need no more than the reply, and a service too old for `since`.
    fn apply(&self, mut log: NetworkLog) -> Result<NetworkLog> {
        if self.since.is_some() && log.cursor.is_none() {
            return Err(Error::Service(ErrorBody {
                code: ErrorCode::Unsupported,
                message:
                    "the running service is older than since and listed all requests; restart it"
                        .into(),
            }));
        }
        let is = |asked: Option<&str>, shown: &str| {
            asked.is_none_or(|asked| asked.eq_ignore_ascii_case(shown))
        };
        log.requests
            .retain(|r| is(self.resource_type, &r.resource_type) && is(self.method, &r.method));
        Ok(log)
    }
}

/// Which messages [`Client::network_messages`] returns: the newest, as many
/// as the service's defaults allow.
#[derive(Debug, Clone, Copy, Default)]
pub struct MessageFilter<'a> {
    /// As [`NetworkFilter::since`].
    pub since: Option<&'a str>,
    pub limit: Option<u64>,
    /// Bytes of text, all messages together.
    pub max_bytes: Option<u64>,
}

/// Evidence a workflow captured, from [`Client::evidence`].
#[derive(Debug, Clone)]
pub enum Evidence {
    Snapshot(Snapshot),
    /// PNG bytes of the viewport.
    Screenshot(Screenshot),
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
    /// connection of the workspace with [`Client::receipt`]. Use a fresh
    /// [`new_action_id`] per change, and the same id to repeat one after
    /// [`ReceiptState::NotFound`] (see [`Receipt`]).
    pub fn set_action(&mut self, action: impl Into<String>) {
        self.action = Some(action.into());
    }

    /// What became of the change sent with `action`
    /// ([`ReceiptState::NotFound`] when the workspace never received it in
    /// the last [`RECEIPT_TTL_MS`]).
    pub async fn receipt(&mut self, action: &str) -> Result<Receipt> {
        let op = Op::Receipt {
            action: action.to_owned(),
        };
        match self.request(op).await? {
            Reply::Receipt(receipt) => Ok(receipt),
            other => Err(unexpected(other)),
        }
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
            Some(client) => {
                let role = client.role().clone();
                Ok(Self::new(Transport::V4(client), role))
            }
            None => Self::connect(socket, token).await,
        }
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
    /// [`Notice::Reloaded`] when the tab had been unloaded while idle and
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
        self.new_workspace(None, Provenance::Explicit).await
    }

    /// Owner only: a new workspace on a specific engine.
    pub async fn create_workspace_on(&mut self, engine: WorkspaceEngine) -> Result<WorkspaceGrant> {
        self.new_workspace(Some(engine), Provenance::Explicit).await
    }

    /// Owner only: creates a test workspace whose snapshots show password
    /// fields that the page has revealed as text.
    pub async fn create_workspace_showing_revealed_passwords(
        &mut self,
        engine: Option<WorkspaceEngine>,
    ) -> Result<WorkspaceGrant> {
        self.new_workspace_with_passwords(engine, Provenance::Explicit, Some(true))
            .await
    }

    /// Owner only: a new workspace in the service's shared Chromium.
    pub async fn create_chromium_workspace(&mut self) -> Result<WorkspaceGrant> {
        self.create_workspace_on(WorkspaceEngine::Chromium).await
    }

    /// Owner only: [`Client::create_workspace`] for a workspace the MCP
    /// server makes because no token was configured: the service ends it
    /// once it has been settled for `sessions.keep_settled`.
    pub async fn create_auto_workspace(&mut self) -> Result<WorkspaceGrant> {
        self.new_workspace(None, Provenance::McpAuto).await
    }

    /// Owner only: [`Client::create_auto_workspace`] for harness session
    /// `session_key` (#926). While one made with that key is active or
    /// settled, this resumes it instead, like [`Client::resume_session`].
    pub async fn create_keyed_workspace(&mut self, session_key: &str) -> Result<AgentGrant> {
        self.keyed_workspace(None, session_key).await
    }

    /// Owner only: [`Client::create_keyed_workspace`] on the pinned Firefox
    /// ([`Client::create_firefox_workspace`]). A workspace already made with
    /// `session_key` is resumed whatever its engine.
    pub async fn create_keyed_firefox_workspace(
        &mut self,
        session_key: &str,
    ) -> Result<AgentGrant> {
        self.keyed_workspace(Some(WorkspaceEngine::Firefox), session_key)
            .await
    }

    pub(crate) async fn keyed_workspace(
        &mut self,
        engine: Option<WorkspaceEngine>,
        session_key: &str,
    ) -> Result<AgentGrant> {
        let op = Op::CreateWorkspace {
            engine,
            provenance: Some(Provenance::McpAuto),
            session_key: Some(session_key.to_owned()),
            show_revealed_passwords: None,
        };
        match self.request(op).await? {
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

    /// Owner only: a new workspace whose tabs live in an app that connects
    /// as its host ([`host::Host::connect`]) with the grant's host token.
    /// Calls answer [`ErrorCode::HostUnavailable`] until one does.
    pub async fn create_hosted_workspace(&mut self) -> Result<WorkspaceGrant> {
        self.new_workspace(Some(WorkspaceEngine::Hosted), Provenance::Explicit)
            .await
    }

    /// Owner only: [`Client::create_firefox_workspace`] for a workspace the
    /// MCP server makes ([`Client::create_auto_workspace`]).
    pub async fn create_auto_firefox_workspace(&mut self) -> Result<WorkspaceGrant> {
        self.new_workspace(Some(WorkspaceEngine::Firefox), Provenance::McpAuto)
            .await
    }

    /// Owner only: a new workspace on the pinned Firefox, which the service
    /// starts and hosts itself (Linux only; elsewhere
    /// [`ErrorCode::Unsupported`]). The grant's `host_token` is empty: no
    /// client hosts this workspace.
    pub async fn create_firefox_workspace(&mut self) -> Result<WorkspaceGrant> {
        self.new_workspace(Some(WorkspaceEngine::Firefox), Provenance::Explicit)
            .await
    }

    /// Owner only: a new workspace on WebKit with no window the person
    /// sees, hosted by the Mac app, which the service starts windowless
    /// when none runs (macOS only; elsewhere [`ErrorCode::Unsupported`]).
    /// The grant's `host_token` is empty: no client hosts this workspace.
    pub async fn create_webkit_workspace(&mut self) -> Result<WorkspaceGrant> {
        self.new_workspace(Some(WorkspaceEngine::Webkit), Provenance::Explicit)
            .await
    }

    pub(crate) async fn new_workspace(
        &mut self,
        engine: Option<WorkspaceEngine>,
        provenance: Provenance,
    ) -> Result<WorkspaceGrant> {
        self.new_workspace_with_passwords(engine, provenance, None)
            .await
    }

    async fn new_workspace_with_passwords(
        &mut self,
        engine: Option<WorkspaceEngine>,
        provenance: Provenance,
        show_revealed_passwords: Option<bool>,
    ) -> Result<WorkspaceGrant> {
        // Absent on the wire means explicit, as for clients before sessions.
        let provenance = (provenance != Provenance::Explicit).then_some(provenance);
        let op = Op::CreateWorkspace {
            engine,
            provenance,
            session_key: None,
            show_revealed_passwords,
        };
        match self.request(op).await? {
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

    /// Owner only: the service's effective settings and the source of each.
    pub async fn settings(&mut self) -> Result<Vec<settings::Setting>> {
        match self.request(Op::Settings).await? {
            Reply::Settings { settings } => Ok(settings),
            other => Err(unexpected(other)),
        }
    }

    /// Owner only: every workspace.
    /// Tells the service who this agent is (#907); [`agent_context`] gathers
    /// it. The service checks the pid against this connection's peer and
    /// picks the session's color and glyph itself.
    pub async fn report_context(&mut self, context: AgentContext) -> Result<()> {
        match self.request(Op::ReportContext { context }).await? {
            Reply::Done => Ok(()),
            other => Err(unexpected(other)),
        }
    }

    pub async fn list_sessions(&mut self) -> Result<Vec<SessionInfo>> {
        match self.request(Op::ListSessions).await? {
            Reply::Sessions { sessions } => Ok(sessions),
            other => Err(unexpected(other)),
        }
    }

    /// Owner only: what the browser's processes and each session's tabs
    /// cost. Takes about a second, the CPU sample.
    pub async fn stats(&mut self) -> Result<Stats> {
        match self.request(Op::Stats).await? {
            Reply::Stats(stats) => Ok(stats),
            other => Err(unexpected(other)),
        }
    }

    /// Owner only: history entries, newest first; with `text`, those whose
    /// URL or title contains it, ignoring case.
    pub async fn history(
        &mut self,
        text: Option<&str>,
        limit: Option<usize>,
    ) -> Result<Vec<HistoryEntry>> {
        let text = text.map(str::to_owned);
        match self.request(Op::HistoryList { text, limit }).await? {
            Reply::History { entries } => Ok(entries),
            other => Err(unexpected(other)),
        }
    }

    /// Owner only: removes the history entries with these ids.
    pub async fn history_delete(&mut self, ids: &[String]) -> Result<()> {
        let ids = ids.to_vec();
        match self.request(Op::HistoryDelete { ids }).await? {
            Reply::Done => Ok(()),
            other => Err(unexpected(other)),
        }
    }

    /// Owner only: removes every history entry, or those visited at or
    /// after `since` (Unix milliseconds).
    pub async fn history_clear(&mut self, since: Option<u64>) -> Result<()> {
        match self.request(Op::HistoryClear { since }).await? {
            Reply::Done => Ok(()),
            other => Err(unexpected(other)),
        }
    }

    /// Owner only: the UTC days and event counts of retained session journals.
    pub async fn journal_list(&mut self) -> Result<Vec<JournalDay>> {
        match self.request(Op::JournalList).await? {
            Reply::JournalList { days } => Ok(days),
            other => Err(unexpected(other)),
        }
    }

    /// Owner only: one page of retained events in a session, oldest first.
    pub async fn journal_show(
        &mut self,
        session: &str,
        cursor: Option<JournalCursor>,
    ) -> Result<(Vec<JournalEvent>, Option<JournalCursor>)> {
        match self
            .request(Op::JournalShow {
                session: session.to_owned(),
                cursor,
            })
            .await?
        {
            Reply::JournalShow { events, next } => Ok((events, next)),
            other => Err(unexpected(other)),
        }
    }

    /// Owner only: saves the retained events of `session` from event id
    /// `from` to `to` as the replayable workflow `name`.
    pub async fn journal_save(
        &mut self,
        session: &str,
        from: &str,
        to: &str,
        name: &str,
        force: bool,
    ) -> Result<SavedWorkflow> {
        match self
            .request(Op::JournalSave {
                session: session.to_owned(),
                from: from.to_owned(),
                to: to.to_owned(),
                name: name.to_owned(),
                force,
            })
            .await?
        {
            Reply::JournalSaved {
                path,
                steps,
                variables,
                secrets,
            } => Ok(SavedWorkflow {
                path,
                steps,
                variables,
                secrets,
            }),
            other => Err(unexpected(other)),
        }
    }

    /// Host only: the local dev servers to show on a new tab.
    pub async fn list_dev_servers(&mut self) -> Result<Vec<DevServerProject>> {
        match self.request(Op::ListDevServers).await? {
            Reply::DevServers { projects } => Ok(projects),
            other => Err(unexpected(other)),
        }
    }

    /// Owner only: puts the session in `ending`; ten seconds later its tabs
    /// close and its tokens and connections end, unless
    /// [`Client::cancel_end`] comes first.
    pub async fn end_session(&mut self, id: &str) -> Result<()> {
        self.done(Op::EndSession {
            id: id.to_owned(),
            delete_space: false,
        })
        .await
    }

    /// Owner only: [`Self::end_session`] for a project's own space
    /// ([`SessionInfo::space`]), which deletes its logins and tabs. Ask the
    /// person first.
    pub async fn delete_space(&mut self, id: &str) -> Result<()> {
        self.done(Op::EndSession {
            id: id.to_owned(),
            delete_space: true,
        })
        .await
    }

    /// Owner only: restores a session that is `ending`.
    pub async fn cancel_end(&mut self, id: &str) -> Result<()> {
        self.done(Op::CancelEnd { id: id.to_owned() }).await
    }

    /// Owner only: a `settled` session is active again; its tabs load
    /// their last URLs on their next use, still signed in.
    pub async fn revive_session(&mut self, id: &str) -> Result<()> {
        self.done(Op::ReviveSession { id: id.to_owned() }).await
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

    /// Pairing only: asks the Mac app to show a window without activating
    /// it. Check [`Self::list_joinable`] for when the window is ready.
    /// Without a Mac app the service answers [`ErrorCode::Unsupported`].
    pub async fn open_browser(&mut self) -> Result<()> {
        self.done(Op::OpenBrowser).await
    }

    /// Pairing only: asks the person to let `name` join `workspace`, and
    /// waits for the answer (at most about 60 s).
    pub async fn request_join(&mut self, workspace: &str, name: &str) -> Result<JoinGrant> {
        self.request_join_from(workspace, name, None).await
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

    /// This process's working directory as the project a join request
    /// reports ([`Self::request_join_from`]); `None` when it is unreadable,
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

    /// Host only: lets agents ask to join under `title`, or stops that
    /// with `None`, for as long as this connection lasts.
    pub async fn set_joinable(&mut self, title: Option<&str>) -> Result<()> {
        let title = title.map(str::to_owned);
        self.done(Op::SetJoinable {
            title,
            profile: false,
        })
        .await
    }

    /// Host only: [`Self::set_joinable`] for a window on the person's
    /// profile. Every join asks the person, whatever
    /// `sessions.auto_allow_join` says, and grants the person did not
    /// approve that way end now.
    pub async fn set_profile_joinable(&mut self, title: &str) -> Result<()> {
        let title = Some(title.to_owned());
        self.done(Op::SetJoinable {
            title,
            profile: true,
        })
        .await
    }

    /// Host only: the person focused the workspace's window.
    pub async fn focused(&mut self) -> Result<()> {
        self.done(Op::Focused).await
    }

    /// Host only: approves or denies an [`Event::JoinRequested`].
    pub async fn answer_join(&mut self, request: u64, allow: bool) -> Result<()> {
        self.done(Op::AnswerJoin {
            request,
            allow,
            scope: None,
            own_space: None,
            role: JoinRole::Agent,
        })
        .await
    }

    /// Host only: approves an [`Event::JoinRequested`] for `scope`.
    /// [`JoinScope::Project`] needs a request that reported a project.
    pub async fn allow_join(&mut self, request: u64, scope: JoinScope) -> Result<()> {
        self.done(Op::AnswerJoin {
            request,
            allow: true,
            scope: Some(scope),
            own_space: None,
            role: JoinRole::Agent,
        })
        .await
    }

    /// Host only: approves an [`Event::JoinRequested`], choosing where the
    /// agent works: its project's own space, or this window. With no
    /// `scope` the approval lasts as [`Self::answer_join`]'s does. A service
    /// too old to know spaces would let the agent into the window, so the
    /// request stays unanswered there: [`ErrorCode::Unsupported`].
    pub async fn allow_join_in(
        &mut self,
        request: u64,
        scope: Option<JoinScope>,
        own_space: bool,
    ) -> Result<()> {
        if own_space {
            self.knows_own_spaces().await?;
        }
        self.done(Op::AnswerJoin {
            request,
            allow: true,
            scope,
            own_space: Some(own_space),
            role: JoinRole::Agent,
        })
        .await
    }

    /// Host only: approves a feature's [`Event::JoinRequested`] (its `role`
    /// is [`JoinRole::Feature`]) for `scope`, or until revoked with none.
    /// An approval that does not name the role is refused, so only a host
    /// that showed the person it was a feature can let it in.
    pub async fn allow_feature_join(
        &mut self,
        request: u64,
        scope: Option<JoinScope>,
    ) -> Result<()> {
        self.done(Op::AnswerJoin {
            request,
            allow: true,
            scope,
            own_space: None,
            role: JoinRole::Feature,
        })
        .await
    }

    /// Host only: approved grants that still work.
    pub async fn list_grants(&mut self) -> Result<Vec<GrantEntry>> {
        match self.request(Op::ListGrants).await? {
            Reply::Grants { grants } => Ok(grants),
            other => Err(unexpected(other)),
        }
    }

    /// Host only: ends a grant and closes its connections.
    pub async fn revoke_grant(&mut self, grant: &str) -> Result<()> {
        let grant = grant.to_owned();
        self.done(Op::RevokeGrant { grant }).await
    }

    /// An agent's connection: asks the person to copy their sign-in to
    /// `site`, a registrable domain, from the profile into this workspace,
    /// and waits for the copy (at most about 60 s for the person).
    /// `project` is the agent's project path, which the person can approve
    /// "always" ([`SigninScope::Project`]).
    pub async fn request_site_signin(
        &mut self,
        site: &str,
        project: Option<&str>,
    ) -> Result<SiteSignin> {
        let op = Op::RequestSiteSignin {
            site: site.to_owned(),
            project: project.map(str::to_owned),
        };
        match self.request(op).await? {
            Reply::SiteSignin {
                scope,
                copied,
                refused,
            } => Ok(SiteSignin {
                scope,
                copied,
                refused,
            }),
            other => Err(unexpected(other)),
        }
    }

    /// Owner only: the site sign-in approvals in force.
    pub async fn list_site_signins(&mut self) -> Result<Vec<SigninEntry>> {
        match self.request(Op::ListSiteSignins).await? {
            Reply::SiteSignins { approvals } => Ok(approvals),
            other => Err(unexpected(other)),
        }
    }

    /// Owner only: ends a site sign-in approval; returns once the cookies
    /// its copies own are gone.
    pub async fn revoke_site_signin(&mut self, approval: &str) -> Result<()> {
        let approval = approval.to_owned();
        self.done(Op::RevokeSiteSignin { approval }).await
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
            } => Ok(TabInfo {
                url,
                title,
                revision,
                can_go_back,
                can_go_forward,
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

    /// One session's open tabs, in the order they were opened. Owner only.
    /// Does not start or wake its browser.
    pub async fn session_tabs(&mut self, session: &str) -> Result<Vec<TabSummary>> {
        self.request_tabs(Op::ListSessionTabs {
            session: session.to_owned(),
        })
        .await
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
                    opener: t.opener.map(Tab),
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

    /// Takes control of the tab for a person: other clients' mutations of
    /// it answer [`ErrorCode::UnderHumanControl`] until [`Client::hand_back`]
    /// or this connection closes. Reads still work for everyone.
    pub async fn take_over(&mut self, tab: &Tab) -> Result<()> {
        self.done(Op::Takeover { tab: tab.0.clone() }).await
    }

    /// Gives control of the tab back to every client; refs issued before
    /// are stale.
    pub async fn hand_back(&mut self, tab: &Tab) -> Result<()> {
        self.done(Op::HandBack { tab: tab.0.clone() }).await
    }

    /// Owner only: sends a person's `input` to `tab` of the headless
    /// session `session` (#10). The first input takes the tab over for this
    /// connection: an agent's call already running finishes first, and
    /// another driven tab is handed back. Agents' changes of the tab answer
    /// [`ErrorCode::UnderHumanControl`] until [`Client::drive_end`] or this
    /// connection closes, and a [`Watch`] of it streams at
    /// `view.drive_fps`. Points are viewport CSS pixels.
    /// A [`DriveInput::Copy`] answers with its text: use
    /// [`Client::drive_copy`] for it. Popups open in the page; a client
    /// that shows them itself uses [`Client::drive_popups`].
    pub async fn drive(&mut self, session: &str, tab: &Tab, input: DriveInput) -> Result<()> {
        let op = Op::Drive {
            session: session.to_owned(),
            tab: tab.0.clone(),
            input,
            popups: false,
        };
        self.done(op).await
    }

    /// Owner only: the dialog open in a watched tab, even before takeover.
    /// A service without support for this operation answers
    /// [`ErrorCode::Unsupported`] and closes the connection.
    pub async fn watched_dialog(&mut self, session: &str, tab: &Tab) -> Result<WatchedDialogState> {
        self.request_watched_dialog(session, tab, None).await
    }

    /// Answers the identified dialog from the connection driving the tab
    /// and returns the dialog now open, if any. An answer to a closed or
    /// replaced dialog fails with [`ErrorCode::NoDialog`].
    pub async fn answer_watched_dialog(
        &mut self,
        session: &str,
        tab: &Tab,
        dialog_id: u64,
        accept: bool,
        text: Option<String>,
    ) -> Result<WatchedDialogState> {
        self.request_watched_dialog(
            session,
            tab,
            Some(clast_browser_protocol::WatchedDialogAnswer {
                id: dialog_id,
                accept,
                text,
            }),
        )
        .await
    }

    async fn request_watched_dialog(
        &mut self,
        session: &str,
        tab: &Tab,
        answer: Option<clast_browser_protocol::WatchedDialogAnswer>,
    ) -> Result<WatchedDialogState> {
        let reply = self
            .request(Op::WatchedDialog {
                session: session.to_owned(),
                tab: tab.0.clone(),
                answer,
            })
            .await;
        match reply {
            Ok(Reply::WatchedDialog {
                dialog,
                driving,
                right_click,
                opening,
                loading,
            }) => Ok(WatchedDialogState {
                dialog,
                driving,
                right_click,
                opening,
                loading: loading || opening,
            }),
            Ok(other) => Err(unexpected(other)),
            Err(Error::Rejected(body))
                if body.code == ErrorCode::BadRequest
                    && body.message.contains("unknown variant `watched_dialog`") =>
            {
                Err(Error::Service(ErrorBody {
                    code: ErrorCode::Unsupported,
                    message: "Update the browser service to show dialogs in the watched tab."
                        .into(),
                }))
            }
            Err(error) => Err(error),
        }
    }

    /// Owner only: [`Client::drive`] for a client that shows the page's
    /// popups itself (#15). A press or release on a `<select>` or a color
    /// input answers with the [`Popup`] the page would have opened, which
    /// stays closed: show it, then send [`DriveInput::Choose`] or
    /// [`DriveInput::Color`] naming it. A date or time field keeps its
    /// picker closed and takes typed digits. A service older than this
    /// answers as [`Client::drive`] does.
    pub async fn drive_popups(
        &mut self,
        session: &str,
        tab: &Tab,
        input: DriveInput,
    ) -> Result<Option<Popup>> {
        let op = Op::Drive {
            session: session.to_owned(),
            tab: tab.0.clone(),
            input,
            popups: true,
        };
        match self.request(op).await? {
            Reply::Done => Ok(None),
            Reply::Popup { popup } => Ok(Some(popup)),
            other => Err(unexpected(other)),
        }
    }

    /// Owner only: [`Client::drive`] with [`DriveInput::Copy`] (#14): the
    /// page's selected text, for the person's clipboard, empty when nothing
    /// is selected. With `cut`, a selection in an editable field is
    /// deleted too.
    pub async fn drive_copy(&mut self, session: &str, tab: &Tab, cut: bool) -> Result<String> {
        let op = Op::Drive {
            session: session.to_owned(),
            tab: tab.0.clone(),
            input: DriveInput::Copy { cut },
            popups: false,
        };
        match self.request(op).await? {
            Reply::Copied { text } => Ok(text),
            other => Err(unexpected(other)),
        }
    }

    /// Owner only: a hover ([`DriveInput::Move`] without `pressed`) of a tab
    /// the person drives (#15): the CSS cursor keyword under the pointer.
    pub async fn drive_hover(&mut self, session: &str, tab: &Tab, at: [f64; 2]) -> Result<String> {
        let op = Op::Drive {
            session: session.to_owned(),
            tab: tab.0.clone(),
            input: DriveInput::Move {
                x: at[0],
                y: at[1],
                pressed: false,
            },
            popups: false,
        };
        match self.request(op).await? {
            Reply::Cursor { cursor } => Ok(cursor),
            other => Err(unexpected(other)),
        }
    }

    /// Owner only: hands back a tab [`Client::drive`] took; refs issued
    /// before are stale. A tab nobody holds is a no-op.
    pub async fn drive_end(&mut self, session: &str, tab: &Tab) -> Result<()> {
        let op = Op::DriveEnd {
            session: session.to_owned(),
            tab: tab.0.clone(),
        };
        self.done(op).await
    }

    pub async fn snapshot(&mut self, tab: &Tab) -> Result<Snapshot> {
        self.snapshot_scoped(tab, SnapshotScope::default()).await
    }

    /// Part of the tab's snapshot: a subtree, a depth, only controls, or
    /// at most so many lines. [`Snapshot::omitted`] counts what was left out.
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

    /// The HTML of one element and the selectors that find it, the most
    /// stable first, with credentials as [`REDACTED`]. A selector may match
    /// several elements: the first is shown and the rest are counted. `None`
    /// for `depth` or `max_bytes` uses the service's default.
    pub async fn inspect(
        &mut self,
        tab: &Tab,
        target: Target,
        depth: Option<u32>,
        max_bytes: Option<u64>,
    ) -> Result<Inspected> {
        let op = Op::Inspect {
            tab: tab.0.clone(),
            target,
            depth,
            max_bytes,
        };
        match self.request(op).await? {
            Reply::Inspected(inspected) => Ok(*inspected),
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

    /// An agent joined to a profile window by a grant: fills a saved login
    /// into the password field behind `r`, in the person's browser, and
    /// waits for the person's approval when the first fill for the site, or
    /// several saved logins, ask for one (at most about 60 s). The password
    /// stays in the Keychain and the host: the reply shows `[secret]` for a
    /// password field and the username for a username field. A
    /// page that navigated, or replaced the field, meanwhile answers
    /// [`ErrorCode::StaleRef`] and nothing is filled.
    pub async fn fill_login(&mut self, tab: &Tab, r: &str) -> Result<LoginFill> {
        let op = Op::FillLogin {
            tab: tab.0.clone(),
            r#ref: r.to_owned(),
        };
        match self.request(op).await? {
            Reply::LoginFilled {
                site,
                username,
                value,
                field,
            } => Ok(LoginFill {
                site,
                username,
                value,
                field,
            }),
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
        let mut total = 0;
        for path in paths {
            let meta = tokio::fs::metadata(path).await?;
            if !meta.is_file() {
                let e = format!("{} is not a regular file", path.display());
                return Err(Error::Protocol(e));
            }
            if meta.len() > MAX_UPLOAD_BYTES {
                let e = format!("{} has more than {MAX_UPLOAD_BYTES} bytes", path.display());
                return Err(Error::Protocol(e));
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

    /// Pick once on an owner's dedicated connection. Dropping the connection
    /// cancels a pending pick. Input continues over the watch's driver.
    pub async fn pick_clip(&mut self, session: &str, tab: &Tab) -> Result<(String, u64)> {
        match self
            .request(Op::WatchClip {
                session: session.into(),
                tab: tab.0.clone(),
                reference: None,
            })
            .await?
        {
            Reply::ClipTarget {
                reference,
                revision,
            } => Ok((reference, revision)),
            other => Err(unexpected(other)),
        }
    }

    /// One page-only frame in a watched session, on an owner connection.
    pub async fn clip_frame(
        &mut self,
        session: &str,
        tab: &Tab,
        reference: &str,
    ) -> Result<Screenshot> {
        match self
            .request(Op::WatchClip {
                session: session.into(),
                tab: tab.0.clone(),
                reference: Some(reference.into()),
            })
            .await?
        {
            Reply::Screenshot {
                png_base64,
                revision,
                element,
                note_capture,
            } => Screenshot::decode(png_base64, revision, element, note_capture),
            other => Err(unexpected(other)),
        }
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

    /// Console messages and uncaught exceptions at `min_level` or above
    /// (all when `None`), oldest first. Message text is page text.
    pub async fn console(&mut self, tab: &Tab, min_level: Option<Level>) -> Result<ConsoleLog> {
        match self
            .request(Op::Console {
                tab: tab.0.clone(),
                min_level,
            })
            .await?
        {
            Reply::Console(log) => Ok(log),
            other => Err(unexpected(other)),
        }
    }

    /// Requests the tab made, in the order they started; see
    /// [`NetworkFilter`].
    pub async fn network(&mut self, tab: &Tab, filter: NetworkFilter<'_>) -> Result<NetworkLog> {
        match self
            .request(Op::Network {
                tab: tab.0.clone(),
                url_contains: filter.url_contains.map(str::to_owned),
                failed_only: filter.failed_only,
                since: filter.since.map(str::to_owned),
            })
            .await?
        {
            Reply::Network(log) => filter.apply(log),
            other => Err(unexpected(other)),
        }
    }

    /// Messages of the WebSocket or event stream `request` (an id from
    /// [`Client::network`]), with credentials as [`REDACTED`]. Chromium
    /// only: other engines answer [`ErrorCode::Unsupported`].
    pub async fn network_messages(
        &mut self,
        tab: &Tab,
        request: &str,
        filter: MessageFilter<'_>,
    ) -> Result<NetworkMessages> {
        match self
            .request(Op::NetworkMessages {
                tab: tab.0.clone(),
                request: request.to_owned(),
                since: filter.since.map(str::to_owned),
                limit: filter.limit,
                max_bytes: filter.max_bytes,
            })
            .await?
        {
            Reply::NetworkMessages(messages) => Ok(messages),
            other => Err(unexpected(other)),
        }
    }

    /// The body of `request` (an id from [`Client::network`]), at most
    /// `max_bytes` of it; `None` uses the service's default.
    pub async fn response_body(
        &mut self,
        tab: &Tab,
        request: &str,
        max_bytes: Option<u64>,
    ) -> Result<ResponseBody> {
        match self
            .request(Op::ResponseBody {
                tab: tab.0.clone(),
                request: request.to_owned(),
                max_bytes,
            })
            .await?
        {
            Reply::ResponseBody(body) => Ok(body),
            other => Err(unexpected(other)),
        }
    }

    /// What `request` (an id from [`Client::network`]) sent and got back,
    /// redirects included, with credentials as [`REDACTED`]. Each request
    /// body is cut to `max_bytes`; `None` uses the service's default.
    /// Chromium only: other engines answer [`ErrorCode::Unsupported`].
    pub async fn request_details(
        &mut self,
        tab: &Tab,
        request: &str,
        max_bytes: Option<u64>,
    ) -> Result<RequestDetails> {
        match self
            .request(Op::RequestDetails {
                tab: tab.0.clone(),
                request: request.to_owned(),
                max_bytes,
            })
            .await?
        {
            Reply::RequestDetails(details) => Ok(*details),
            other => Err(unexpected(other)),
        }
    }

    /// The scripts of the tab's page: the list, the places that match
    /// `query.search`, or the source of `query.script`, with credentials as
    /// [`REDACTED`]. Chromium only: other engines answer
    /// [`ErrorCode::Unsupported`].
    pub async fn scripts(&mut self, tab: &Tab, query: ScriptsQuery) -> Result<PageScripts> {
        let tab = tab.0.clone();
        match self.request(Op::Scripts { tab, query }).await? {
            Reply::Scripts(scripts) => Ok(*scripts),
            other => Err(unexpected(other)),
        }
    }

    /// A read-only structural summary of the calling session's evidence for
    /// the current origin of `tab`. Chromium supports this read.
    pub async fn site_brief(&mut self, tab: &Tab) -> Result<SiteBrief> {
        match self.request(Op::SiteBrief { tab: tab.0.clone() }).await? {
            Reply::SiteBrief(brief) => Ok(*brief),
            other => Err(unexpected(other)),
        }
    }

    /// Starts a performance trace of the tab (`chromium.*`: Chromium only;
    /// other engines answer [`ErrorCode::Unsupported`]).
    pub async fn chromium_trace_start(&mut self, tab: &Tab) -> Result<()> {
        self.done(Op::ChromiumTraceStart { tab: tab.0.clone() })
            .await
    }

    /// Stops the tab's trace: load timings, long tasks and the largest
    /// contributors, plus the path of the raw trace on the service's machine.
    pub async fn chromium_trace_stop(&mut self, tab: &Tab) -> Result<TraceSummary> {
        match self
            .request(Op::ChromiumTraceStop { tab: tab.0.clone() })
            .await?
        {
            Reply::Trace(summary) => Ok(summary),
            other => Err(unexpected(other)),
        }
    }

    /// Starts recording the tab as a video (`chromium.*`: Chromium only;
    /// other engines answer [`ErrorCode::Unsupported`]). A tab records once
    /// at a time; closing it discards the recording.
    pub async fn chromium_record_start(&mut self, tab: &Tab) -> Result<()> {
        self.done(Op::ChromiumRecordStart { tab: tab.0.clone() })
            .await
    }

    /// Stops the tab's recording: its duration, frame count and the path of
    /// the `.mov` file on the service's machine.
    pub async fn chromium_record_stop(&mut self, tab: &Tab) -> Result<Recording> {
        match self
            .request(Op::ChromiumRecordStop { tab: tab.0.clone() })
            .await?
        {
            Reply::Recording(recording) => Ok(recording),
            other => Err(unexpected(other)),
        }
    }

    /// Runs `steps` on the tab in one request, stopping at the first that
    /// fails and is not optional. A failed step, also one naming an unknown
    /// tab, is part of the report; an error means no step ran (malformed
    /// steps, a tab from an earlier browser) or the connection failed.
    pub async fn workflow(
        &mut self,
        tab: &Tab,
        steps: impl IntoIterator<Item = impl Into<WorkflowStep>>,
    ) -> Result<WorkflowReport> {
        self.workflow_with_secrets(tab, steps, BTreeMap::new())
            .await
    }

    /// [`Client::workflow`] with `secrets` that its type, fill and paste
    /// steps name with [`Text::Secret`]. The report, its evidence, and the
    /// workspace's events while it runs show each value as `[secret]`, and
    /// it captures no screenshot.
    pub async fn workflow_with_secrets(
        &mut self,
        tab: &Tab,
        steps: impl IntoIterator<Item = impl Into<WorkflowStep>>,
        secrets: BTreeMap<String, SecretValue>,
    ) -> Result<WorkflowReport> {
        match self
            .request(Op::Workflow {
                tab: tab.0.clone(),
                steps: steps.into_iter().map(Into::into).collect(),
                secrets,
            })
            .await?
        {
            Reply::Workflow(report) => Ok(*report),
            other => Err(unexpected(other)),
        }
    }

    /// Owner only: runs the workflow saved as `name` in workspace `session`
    /// on the tab (a new one when `None`, named by the report's `tab`),
    /// without an agent: its report is a [`Client::workflow`]'s. `vars` gives each `value_N` its
    /// text, `secrets` each `secret_N` its value (shown as `[secret]`
    /// everywhere, as a workflow's are). A variable left out stops the run at
    /// the step that needs it, as a failed step.
    pub async fn run_saved(
        &mut self,
        session: &str,
        tab: Option<&Tab>,
        name: &str,
        vars: BTreeMap<String, String>,
        secrets: BTreeMap<String, SecretValue>,
    ) -> Result<WorkflowReport> {
        match self
            .request(Op::RunSaved {
                session: session.to_owned(),
                tab: tab.map(|t| t.0.clone()),
                name: name.to_owned(),
                vars,
                secrets,
            })
            .await?
        {
            Reply::Workflow(report) => Ok(*report),
            other => Err(unexpected(other)),
        }
    }

    /// Evidence a workflow of this workspace captured, by its handle.
    pub async fn evidence(&mut self, handle: &str) -> Result<Evidence> {
        self.evidence_in(None, handle).await
    }

    /// Owner only: evidence of a replay ([`Client::run_saved`]) in workspace
    /// `session`, by its handle.
    pub async fn session_evidence(&mut self, session: &str, handle: &str) -> Result<Evidence> {
        self.evidence_in(Some(session), handle).await
    }

    async fn evidence_in(&mut self, session: Option<&str>, handle: &str) -> Result<Evidence> {
        match self
            .request(Op::Evidence {
                handle: handle.to_owned(),
                session: session.map(str::to_owned),
            })
            .await?
        {
            Reply::Snapshot(s) => Ok(Evidence::Snapshot(s)),
            Reply::Screenshot {
                png_base64,
                revision,
                element,
                note_capture,
            } => Screenshot::decode(png_base64, revision, element, note_capture)
                .map(Evidence::Screenshot),
            other => Err(unexpected(other)),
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

    /// Owner only: opens a live view of `tab` in the
    /// headless session `session` (#9). [`Watch::next`] returns the tab's
    /// viewport each time the page changes, at most `view.watch_fps` times
    /// a second (`view.drive_fps` while [`Client::drive`] drives it); a
    /// frame not read in time is replaced by a newer one. The
    /// agent keeps working in the tab, and the session does not settle
    /// while watched. Dropping the [`Watch`] unwatches. A hosted session
    /// answers [`ErrorCode::Unsupported`].
    pub async fn watch(mut self, session: &str, tab: &Tab) -> Result<Watch> {
        if let Some(client) = self.stream_client()? {
            return client.watch(session, tab).await;
        }
        let op = Op::Watch {
            session: session.to_owned(),
            tab: tab.0.clone(),
        };
        self.done(op).await?;
        Ok(Watch(StreamTransport::V3(self.into_sequential())))
    }

    /// Owner only: registers this connection as the profile host, the app
    /// whose windows share the person's persistent browser profile. The
    /// registration lasts until the returned [`ProfileHost`] is dropped or
    /// the service goes away, with or without windows. One profile host at
    /// a time: while another is registered this answers
    /// [`ErrorCode::HostTaken`].
    pub async fn attach_profile(mut self) -> Result<ProfileHost> {
        if let Some(client) = self.stream_client()? {
            return client.attach_profile().await;
        }
        match self.request(Op::AttachProfile).await? {
            Reply::Profile { store } => Ok(ProfileHost {
                store,
                transport: StreamTransport::V3(self.into_sequential()),
                events: Default::default(),
            }),
            other => Err(unexpected(other)),
        }
    }

    /// Pins a draft note on the element behind `r`, a ref from the tab's
    /// snapshot or picker at `revision`. With `screenshot`, the service
    /// keeps a PNG of the element ([`NoteImage::Pinned`]). Agents see the
    /// note only after [`Client::send_notes`].
    pub async fn create_note(
        &mut self,
        tab: &Tab,
        r: &str,
        revision: u64,
        text: &str,
        screenshot: bool,
    ) -> Result<Note> {
        self.note(Op::NoteCreate {
            tab: tab.0.clone(),
            r#ref: r.to_owned(),
            revision,
            text: text.to_owned(),
            screenshot,
        })
        .await
    }

    /// Sends every draft note to the workspace's agents; returns them.
    pub async fn send_notes(&mut self) -> Result<Vec<Note>> {
        self.notes(Op::NoteSend { tab: None }).await
    }

    /// Sends only the drafts pinned on `tab`; returns them.
    pub async fn send_tab_notes(&mut self, tab: &Tab) -> Result<Vec<Note>> {
        self.notes(Op::NoteSend {
            tab: Some(tab.0.clone()),
        })
        .await
    }

    /// The workspace's notes, oldest first. Only the host can include
    /// drafts created by the host, even when `drafts` is true.
    pub async fn list_notes(&mut self, drafts: bool) -> Result<Vec<Note>> {
        self.notes(Op::NoteList {
            drafts,
            revisions: true,
        })
        .await
    }

    /// Save exactly the draft or waiting request the person read.
    pub async fn edit_note(
        &mut self,
        note: &str,
        request_revision: u64,
        text: &str,
    ) -> Result<Note> {
        self.note(Op::NoteEdit {
            note: note.into(),
            request_revision,
            text: text.into(),
        })
        .await
    }

    /// Preserve unsent edits as a separate draft on the original target.
    pub async fn follow_up_note(&mut self, note: &str, text: &str) -> Result<Note> {
        self.note(Op::NoteFollowUp {
            note: note.into(),
            text: text.into(),
        })
        .await
    }

    /// Pick up this revision before acting. Refresh the list on a conflict.
    pub async fn acknowledge_note_at(&mut self, note: &str, request_revision: u64) -> Result<Note> {
        self.note(Op::NoteAckAt {
            note: note.into(),
            request_revision,
        })
        .await
    }

    /// Answer only the revision picked up by the agent.
    pub async fn answer_note_at(
        &mut self,
        note: &str,
        request_revision: u64,
        text: &str,
    ) -> Result<Note> {
        self.note(Op::NoteAnswerAt {
            note: note.into(),
            request_revision,
            text: text.into(),
        })
        .await
    }

    /// Shows this set of notes on the tab. Pass an empty slice to clear it.
    pub async fn set_note_markers(
        &mut self,
        tab: &Tab,
        note_ids: &[String],
    ) -> Result<NoteMarkers> {
        self.set_note_markers_outlined(tab, note_ids, None).await
    }

    /// Like [`Client::set_note_markers`], and also outlines one element: a
    /// note's, or the one a pick returned while its note is written.
    pub async fn set_note_markers_outlined(
        &mut self,
        tab: &Tab,
        note_ids: &[String],
        outline: Option<MarkerOutline>,
    ) -> Result<NoteMarkers> {
        match self
            .request(Op::SetNoteMarkers {
                tab: tab.0.clone(),
                note_ids: note_ids.to_vec(),
                outline,
            })
            .await?
        {
            Reply::NoteMarkers(markers) => Ok(markers),
            other => Err(unexpected(other)),
        }
    }

    /// Opens one agent's note claims stream under `holder`,
    /// the name the person sees. Needs the `events` capability.
    pub async fn note_claims(mut self, holder: &str) -> Result<NoteClaims> {
        if let Some(client) = self.stream_client()? {
            return client.note_claims(holder).await;
        }
        let holder = holder.to_owned();
        self.done(Op::NoteClaims { holder }).await?;
        Ok(NoteClaims::new(StreamTransport::V3(self.into_sequential())))
    }

    /// Compatibility path for older daemons or a legacy-locked request.
    pub async fn acknowledge_note(&mut self, note: &str) -> Result<Note> {
        let note = note.to_owned();
        self.note(Op::NoteAck { note }).await
    }

    /// Answers with a capture of the note's element at the tab's current
    /// revision; [`NoteAnswer::element_missing`] when it is gone.
    pub async fn answer_note(&mut self, note: &str, text: &str) -> Result<Note> {
        let (note, text) = (note.to_owned(), text.to_owned());
        self.note(Op::NoteAnswer { note, text }).await
    }

    pub async fn resolve_note(&mut self, note: &str) -> Result<Note> {
        let note = note.to_owned();
        self.note(Op::NoteResolve { note }).await
    }

    /// Opens the note again; it keeps its last answer.
    pub async fn reopen_note(&mut self, note: &str) -> Result<Note> {
        let note = note.to_owned();
        self.note(Op::NoteReopen { note }).await
    }

    /// Publish a reply only if the answered request is still current.
    pub async fn reply_note(
        &mut self,
        note: &str,
        request_revision: u64,
        text: &str,
    ) -> Result<Note> {
        self.note(Op::NoteReply {
            note: note.into(),
            request_revision,
            text: text.into(),
        })
        .await
    }

    /// Fetch an archived answer by its one-based round number.
    pub async fn note_round_image(&mut self, note: &str, round: u64) -> Result<Screenshot> {
        self.note_capture(Op::NoteRoundImage {
            note: note.into(),
            round,
        })
        .await
    }

    pub async fn note_image(&mut self, note: &str, image: NoteImage) -> Result<Screenshot> {
        self.note_capture(Op::NoteImage {
            note: note.into(),
            image,
        })
        .await
    }

    async fn note_capture(&mut self, op: Op) -> Result<Screenshot> {
        match self.request(op).await? {
            Reply::Screenshot {
                png_base64,
                revision,
                element,
                note_capture,
            } => Screenshot::decode(png_base64, revision, element, note_capture),
            other => Err(unexpected(other)),
        }
    }

    async fn note(&mut self, op: Op) -> Result<Note> {
        match self.request(op).await? {
            Reply::Note(note) => Ok(*note),
            other => Err(unexpected(other)),
        }
    }

    async fn notes(&mut self, op: Op) -> Result<Vec<Note>> {
        match self.request(op).await? {
            Reply::Notes { notes } => Ok(notes),
            other => Err(unexpected(other)),
        }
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

/// The registered profile host, from [`Client::attach_profile`]. Dropping
/// it unregisters.
pub struct ProfileHost {
    store: String,
    transport: StreamTransport,
    /// v3 events that arrived while an answer waited for its reply.
    events: std::collections::VecDeque<Event>,
}

impl ProfileHost {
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
        let wire = match &mut self.transport {
            StreamTransport::V4(stream) => return stream.request(op).await?.result.map(|_| ()),
            StreamTransport::V3(wire) => wire,
        };
        let id = wire.send_request(op, None).await?;
        loop {
            match wire.read().await? {
                None => return Err(Error::Protocol("service closed the connection".into())),
                Some(ServerMessage::Event { event }) => self.events.push_back(event),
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

/// A live view of one tab, from [`Client::watch`]. Dropping it unwatches.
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

/// One agent's note claims, from [`Client::note_claims`]: claim and release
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
    fn new(transport: StreamTransport) -> Self {
        Self {
            transport,
            events: Default::default(),
            in_flight: false,
            identity: None,
            close_reason: None,
        }
    }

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

    /// The next event: [`Event::NoteChanged`] on a claimed tab,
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

/// A notice as one line for an agent or a person: what happened and what
/// state was lost. The MCP adapter and the CLI both print it.
pub fn describe_notice(notice: &Notice) -> String {
    match notice {
        Notice::Reloaded { tab, url } => format!(
            "notice: tab {tab} had been unloaded while idle and was loaded again at {url}. Its form input, scroll position, script state and history are gone, and refs from earlier snapshots are stale."
        ),
        Notice::Restarted => "notice: the browser had exited while every workspace was idle and was started again for this call. All earlier tabs, cookies and storage are gone.".to_owned(),
        Notice::Unknown => "notice: the service sent a notice this version does not understand; take a snapshot or list tabs to check the state.".to_owned(),
    }
}

/// Said when the service's event buffer overflowed, so the agent does not
/// read a gap as silence.
pub const MISSED_EVENTS: &str = "some events were missed; this list is incomplete";

/// One line per request: id, method, outcome, type, URL, message count and
/// starting script, whose function name is left out as it can be any text.
/// The id is what [`Client::request_details`], [`Client::network_messages`]
/// and [`Client::response_body`] take. Then what the list lacks, and the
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

/// A site sign-in of `site` as one line for an agent or a person: what was
/// copied, for how long, and what the browser refused. The MCP adapter and
/// the CLI both print it.
pub fn describe_site_signin(site: &str, s: &SiteSignin) -> String {
    let scope = match s.scope {
        SigninScope::ThisTime => {
            "this time (until 2 minutes after this session's last connection closes, at most 24 hours)"
        }
        SigninScope::Site => "always for this site, until the person revokes it",
        SigninScope::Project => "always for this project, until the person revokes it",
        SigninScope::Unknown => "for a scope this version does not know",
    };
    let plural = if s.copied == 1 { "" } else { "s" };
    let mut text = format!(
        "signed in to {site}: copied {} cookie{plural}, approved {scope}",
        s.copied
    );
    if !s.refused.is_empty() {
        let names = s.refused.join(", ");
        text.push_str(&format!("; refused {}: {names}", s.refused.len()));
    }
    text
}

/// A saved-login fill as one line for an agent or a person. The MCP adapter
/// and the CLI both print it. The password is never in it.
pub fn describe_login_fill(f: &LoginFill) -> String {
    match f.field {
        LoginField::Password => format!(
            "filled the saved login {} of {} into the password field; the password stays hidden: {}",
            f.username, f.site, f.value
        ),
        LoginField::Username => format!(
            "filled the username {} of the saved login of {} into the username field; fill_login on the password field of the next page fills the same login",
            f.username, f.site
        ),
    }
}

/// `e` from a login fill, with what to do next for a code that has advice
/// of its own. The MCP adapter and the CLI both report it.
pub fn login_fill_error(e: Error) -> Error {
    let Error::Service(mut body) = e else {
        return e;
    };
    let advice = match body.code {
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

    /// Both ends of one connection.
    pub(crate) async fn pair() -> (Stream, Stream) {
        let dir = tempfile::tempdir().unwrap();
        let socket = dir.path().join("pair.sock");
        let listener = clast_browser_os::local::Listener::bind(&socket).unwrap();
        let (ours, theirs) = tokio::join!(Stream::connect(&socket), listener.accept());
        (ours.unwrap(), theirs.unwrap().0)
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

    /// A service from before `since` ignores it and lists everything.
    #[test]
    fn an_older_service_never_passes_for_one_that_knows_since() {
        let old = r#"{"requests":[
            {"id":"1","method":"GET","url":"http://a/","resource_type":"Document"},
            {"id":"2","method":"POST","url":"http://a/b","resource_type":"Fetch"}]}"#;
        let log = || serde_json::from_str::<NetworkLog>(old).unwrap();
        let since = NetworkFilter {
            since: Some("1.2.3.4"),
            ..Default::default()
        };
        let refused = since.apply(log()).unwrap_err();
        assert_eq!(refused.code(), Some(ErrorCode::Unsupported));
        let posts = NetworkFilter {
            resource_type: Some("fetch"),
            method: Some("post"),
            ..Default::default()
        };
        let posts = posts.apply(log()).unwrap().requests;
        assert_eq!((posts.len(), &*posts[0].id), (1, "2"));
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
        let notes = client.list_notes(false).await.unwrap();
        server.await.unwrap();
        assert_eq!(notes[0].revision, 7);
        assert_eq!(notes[0].request_revision, None);
        assert!(!notes[0].legacy_locked);
    }

    /// A service from before #907 closes the connection on `report_context`
    /// (codex review on e9cf2740): the client connects again and works.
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
        assert!(client.list_sessions().await.unwrap().is_empty());
    }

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
            .watched_dialog("session", &Tab("t1".into()))
            .await
            .unwrap_err();
        assert_eq!(refused.code(), Some(ErrorCode::Unsupported));
        server.await.unwrap();
    }

    /// #21: a service from before own spaces ignores `own_space` and would
    /// let the agent into the person's window, so no request reaches it.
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
        let refused = client.allow_join_in(1, None, true).await;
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
