use std::collections::{HashMap, VecDeque};
use std::io;
use std::path::Path;
use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll};
use std::time::Duration;

use clast_browser_os::local::Stream;
use clast_browser_protocol::v4::{
    ClientMessage, IMAGE_HEADER_LEN, ImageHeader, ImageKind, Outcome, PROTOCOL_VERSION,
    ServerMessage,
};
use tokio::io::{
    AsyncBufReadExt, AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, BufReader, ReadBuf,
};
use tokio::sync::{Notify, mpsc, oneshot};
use tokio::time::{Instant, MissedTickBehavior};

use super::{
    Area, CloseReason, DeviceEmulation, Error, ErrorBody, ErrorCode, Event, MediaFeatures, Notice,
    Op, Reply, ReplyIdentity, Result, Role, Screenshot, Subscription, Tab, Viewport, WatchFrame,
    WorkspaceCapabilities, reply_result, unexpected,
};
#[cfg(feature = "browser")]
use super::{ProfileHost, Watch};

#[cfg(test)]
mod tests;

/// One cloneable handle to an authenticated v4 connection.
/// Get one with [Client::multiplex](super::Client::multiplex).
#[derive(Clone)]
pub struct MultiplexClient {
    role: Role,
    commands: mpsc::Sender<Command>,
    routes: Routes,
    #[cfg(target_os = "macos")]
    peer_pid: Option<u32>,
}

/// A reply and its request-local metadata, including when the operation failed.
#[derive(Debug)]
pub struct MultiplexResponse {
    pub result: Result<MultiplexReply>,
    pub identity: Option<ReplyIdentity>,
    pub close_reason: Option<CloseReason>,
    pub notice: Option<Notice>,
}

#[derive(Debug)]
pub enum MultiplexReply {
    Reply(Reply),
    Screenshot(Screenshot),
}

impl MultiplexReply {
    pub(super) fn into_reply(self) -> Reply {
        match self {
            Self::Reply(reply) => reply,
            Self::Screenshot(shot) => {
                use base64::Engine as _;
                Reply::Screenshot {
                    png_base64: base64::engine::general_purpose::STANDARD.encode(shot.png),
                    revision: shot.revision,
                    element: shot.element,
                    note_capture: shot.note_capture,
                }
            }
        }
    }
}

impl MultiplexClient {
    // None means the service explicitly refused version 4.
    pub(super) async fn negotiate(socket: &Path, token: &str) -> Result<Option<Self>> {
        let socket = Stream::connect(socket).await?;
        #[cfg(target_os = "macos")]
        let peer_pid = clast_browser_os::local::peer_pid(&socket);
        let (reader, writer) = socket.into_split();
        let client = match Self::greet(reader, writer, token, None).await {
            Ok((client, run)) => {
                tokio::spawn(run);
                client
            }
            Err(Error::Rejected(error)) if refuses_v4(&error) => return Ok(None),
            Err(error) => return Err(error),
        };
        #[cfg(target_os = "macos")]
        let client = Self { peer_pid, ..client };
        Ok(Some(client))
    }

    /// Says hello over any pair of byte streams. The client works while the
    /// returned future runs, which ends with the connection.
    pub(super) async fn greet<R, W>(
        reader: R,
        mut writer: W,
        token: &str,
        pulse: Option<Pulse>,
    ) -> Result<(Self, impl Future<Output = ()> + use<R, W>)>
    where
        R: AsyncRead + Unpin,
        W: AsyncWrite + Unpin,
    {
        let heard = Heard::default();
        let mut reader = BufReader::new(Listening {
            reader,
            heard: heard.clone(),
        });
        let hello = super::ClientMessage::Hello {
            protocol: PROTOCOL_VERSION,
            token: token.to_owned(),
        };
        writer
            .write_all(&json_line(serde_json::to_vec(&hello))?)
            .await?;
        writer.flush().await?;
        let mut line = Vec::new();
        read_line(&mut reader, &mut line).await?;
        if let Ok(super::ServerMessage::Rejected { error }) = serde_json::from_slice(&line) {
            return Err(Error::Rejected(error));
        }
        let welcome = serde_json::from_slice(&line).map_err(|e| Error::Protocol(e.to_string()))?;
        let ServerMessage::Welcome {
            protocol: PROTOCOL_VERSION,
            role,
        } = welcome
        else {
            return Err(Error::Protocol("expected protocol 4 welcome".into()));
        };
        let (commands, rx) = mpsc::channel(96);
        let routes = Routes::default();
        let pulse = pulse.map(|pulse| (pulse, heard));
        // Made here, so that a runtime that ends before the first poll of
        // `run` still tells.
        let ending = Ending {
            routes: routes.clone(),
            reason: "its runtime shut down".into(),
        };
        let run = run(reader, writer, rx, ending, pulse);
        let client = Self {
            role,
            commands,
            routes,
            #[cfg(target_os = "macos")]
            peer_pid: None,
        };
        Ok((client, run))
    }

    /// Whether the connection has ended, so that every call fails.
    #[cfg(feature = "browser")]
    pub fn is_lost(&self) -> bool {
        self.routes.lock().unwrap().failure.is_some()
    }

    pub fn role(&self) -> &Role {
        &self.role
    }

    #[cfg(target_os = "macos")]
    pub(super) fn peer_pid(&self) -> Option<u32> {
        self.peer_pid
    }

    /// Run a call alongside other requests and streams. Dropping this future
    /// cancels a call that was sent. Cancellation cannot undo completed changes.
    /// Use the stream methods to open streams.
    ///
    /// The outer error is a transport or local error. Service errors are in
    /// the response alongside the identity, close reason and notice.
    pub async fn request(&self, op: Op) -> Result<MultiplexResponse> {
        self.request_with_action(op, None).await
    }

    /// As [Self::request], with an optional receipt id (see [super::Client::set_action]).
    pub async fn request_with_action(
        &self,
        op: Op,
        action: Option<String>,
    ) -> Result<MultiplexResponse> {
        if matches!(
            op,
            Op::Subscribe
                | Op::Watch { .. }
                | Op::NoteClaims { .. }
                | Op::AttachProfile
                | Op::AttachApp { .. }
        ) {
            return Err(Error::Protocol(
                "use the SDK stream method for this operation".into(),
            ));
        }
        let (_call, reply) = self.submit(op, action, None)?;
        self.response(reply).await
    }

    /// Ask which capabilities the caller's workspace supports.
    pub async fn workspace_capabilities(&self) -> Result<WorkspaceCapabilities> {
        self.request_capabilities(None).await
    }

    /// Ask which capabilities a named session supports. Owner only.
    pub async fn session_capabilities(&self, session: &str) -> Result<WorkspaceCapabilities> {
        self.request_capabilities(Some(session.to_owned())).await
    }

    async fn request_capabilities(&self, session: Option<String>) -> Result<WorkspaceCapabilities> {
        match self
            .request(Op::WorkspaceCapabilities { session })
            .await?
            .result?
            .into_reply()
        {
            Reply::WorkspaceCapabilities(caps) => Ok(caps),
            other => Err(unexpected(other)),
        }
    }

    /// Set the tab's CSS viewport and device pixel ratio. Pass `None` to reset.
    pub async fn set_viewport(&self, tab: &Tab, viewport: Option<Viewport>) -> Result<()> {
        let response = self
            .request(Op::SetViewport {
                tab: tab.0.clone(),
                viewport,
            })
            .await?;
        expect_done(response.result?)
    }

    /// Set or clear media overrides on one tab. At least one feature must be supplied.
    pub async fn emulate_media(&self, tab: &Tab, features: MediaFeatures) -> Result<()> {
        let response = self
            .request(Op::EmulateMedia {
                tab: tab.0.clone(),
                features,
            })
            .await?;
        expect_done(response.result?)
    }

    /// Evaluate JavaScript in a private test tab and await its marked outcome.
    /// A missing timeout uses the service default of 5000 ms.
    #[cfg(feature = "automation")]
    pub async fn run_page_script(
        &self,
        tab: &Tab,
        source: &str,
        timeout_ms: Option<u64>,
    ) -> Result<super::PageScriptResult> {
        match self
            .request(Op::RunPageScript {
                tab: tab.0.clone(),
                source: super::SecretValue(source.to_owned()),
                timeout_ms,
            })
            .await?
            .result?
        {
            MultiplexReply::Reply(Reply::PageScript(value)) => Ok(value),
            MultiplexReply::Reply(other) => Err(unexpected(other)),
            MultiplexReply::Screenshot(_) => Err(Error::Protocol(
                "expected page script result, got screenshot".into(),
            )),
        }
    }

    /// Set or clear touch input and the user agent on one tab, as
    /// [`super::Client::emulate_device`] does.
    pub async fn emulate_device(
        &self,
        tab: &Tab,
        preset: Option<&str>,
        device: DeviceEmulation,
    ) -> Result<()> {
        let response = self
            .request(Op::EmulateDevice {
                tab: tab.0.clone(),
                preset: preset.map(str::to_owned),
                device,
            })
            .await?;
        expect_done(response.result?)
    }

    /// Capture the viewport, full page or an element as raw PNG bytes.
    pub async fn screenshot_of(&self, tab: &Tab, area: Area) -> Result<Screenshot> {
        match self
            .request(Op::Screenshot {
                tab: tab.0.clone(),
                area,
            })
            .await?
            .result?
        {
            MultiplexReply::Screenshot(shot) => Ok(shot),
            MultiplexReply::Reply(reply) => Err(unexpected(reply)),
        }
    }

    pub async fn subscribe(&self) -> Result<Subscription> {
        let (stream, reply) = self.open(Op::Subscribe, StreamKind::Subscription).await?;
        expect_done(reply)?;
        Ok(Subscription::multiplexed(stream))
    }

    /// Owner only. A slow consumer receives the newest available frame.
    /// Feature `browser`.
    #[cfg(feature = "browser")]
    pub async fn watch(&self, session: &str, tab: &Tab) -> Result<Watch> {
        let op = Op::Watch {
            session: session.to_owned(),
            tab: tab.0.clone(),
        };
        let (stream, reply) = self.open(op, StreamKind::Watch).await?;
        expect_done(reply)?;
        Ok(Watch::multiplexed(stream))
    }

    /// Open the connection's note claims stream. Claims last until it ends.
    /// Feature `unstable-notes`.
    #[cfg(feature = "unstable-notes")]
    pub async fn note_claims(&self, holder: &str) -> Result<super::NoteClaims> {
        let op = Op::NoteClaims {
            holder: holder.to_owned(),
        };
        let (stream, reply) = self.open(op, StreamKind::ReliableEvents).await?;
        expect_done(reply)?;
        Ok(super::NoteClaims::multiplexed(stream))
    }

    /// Owner only. Register as the profile host until this stream ends.
    /// Feature `browser`.
    #[cfg(feature = "browser")]
    pub async fn attach_profile(&self) -> Result<ProfileHost> {
        let (stream, reply) = self
            .open(Op::AttachProfile, StreamKind::ReliableEvents)
            .await?;
        match reply.into_reply() {
            Reply::Profile { store } => Ok(ProfileHost::multiplexed(store, stream)),
            other => Err(unexpected(other)),
        }
    }

    /// Register a dedicated connection to answer downloads and file pickers.
    /// Feature `browser`.
    #[cfg(feature = "browser")]
    pub async fn attach_app(&self, session: Option<&str>) -> Result<super::AppHost> {
        let op = Op::AttachApp {
            session: session.map(str::to_owned),
        };
        let (stream, reply) = self.open(op, StreamKind::ReliableEvents).await?;
        expect_done(reply)?;
        Ok(super::AppHost::multiplexed(stream))
    }

    async fn open(&self, op: Op, kind: StreamKind) -> Result<(MuxStream, MultiplexReply)> {
        let inbox = Arc::new(Inbox::default());
        let (call, reply) = self.submit(op, None, Some((kind, inbox.clone())))?;
        let reply = self.response(reply).await?.result?;
        Ok((
            MuxStream {
                call,
                inbox,
                client: self.clone(),
            },
            reply,
        ))
    }

    fn submit(
        &self,
        op: Op,
        action: Option<String>,
        stream: Option<(StreamKind, Arc<Inbox>)>,
    ) -> Result<(Call, oneshot::Receiver<MultiplexResponse>)> {
        let mut routes = self.routes.lock().unwrap();
        if let Some(reason) = &routes.failure {
            return Err(connection_lost(reason));
        }
        let id = routes.next_id;
        routes.next_id = id
            .checked_add(1)
            .ok_or_else(|| Error::Protocol("request ids exhausted".into()))?;
        let line = json_line(serde_json::to_vec(&ClientMessage::Request {
            id,
            action,
            op,
        }))?;
        if line.len() > 1 << 20 {
            return Err(Error::Protocol(
                "request line exceeds the service limit".into(),
            ));
        }
        // Reserve room for cancellation in the same FIFO as the request.
        let cancel = self
            .commands
            .clone()
            .try_reserve_owned()
            .map_err(|e| match e {
                mpsc::error::TrySendError::Full(_) => busy(),
                mpsc::error::TrySendError::Closed(_) => connection_lost("writer closed"),
            })?;
        self.commands
            .try_send(Command::Request(line))
            .map_err(|e| match e {
                mpsc::error::TrySendError::Full(_) => busy(),
                mpsc::error::TrySendError::Closed(_) => connection_lost("writer closed"),
            })?;
        let (reply, rx) = oneshot::channel();
        routes.entries.insert(
            id,
            Entry {
                reply: Some(reply),
                stream,
                cancel: Some(cancel),
            },
        );
        Ok((
            Call {
                id,
                routes: self.routes.clone(),
            },
            rx,
        ))
    }

    async fn response(
        &self,
        rx: oneshot::Receiver<MultiplexResponse>,
    ) -> Result<MultiplexResponse> {
        rx.await.map_err(|_| {
            let routes = self.routes.lock().unwrap();
            connection_lost(
                routes
                    .failure
                    .as_deref()
                    .unwrap_or("response channel closed"),
            )
        })
    }
}

/// Whether the service refused a hello because it does not speak version 4.
pub(super) fn refuses_v4(error: &ErrorBody) -> bool {
    error.code == ErrorCode::BadRequest
        && (error.message == "protocol 4 unsupported"
            || error.message.starts_with("protocol 4 unsupported,"))
}

fn expect_done(reply: MultiplexReply) -> Result<()> {
    match reply.into_reply() {
        Reply::Done => Ok(()),
        other => Err(unexpected(other)),
    }
}

fn busy() -> Error {
    Error::Service(ErrorBody {
        code: ErrorCode::Busy,
        message: "too many queued calls or open streams".into(),
    })
}

fn connection_lost(reason: &str) -> Error {
    io::Error::new(
        io::ErrorKind::ConnectionAborted,
        format!("connection lost: {reason}"),
    )
    .into()
}

fn json_line(bytes: serde_json::Result<Vec<u8>>) -> Result<Vec<u8>> {
    let mut line = bytes.map_err(|e| Error::Protocol(e.to_string()))?;
    line.push(b'\n');
    Ok(line)
}

enum Command {
    Request(Vec<u8>),
    Cancel(u64),
}

type Routes = Arc<Mutex<Dispatch>>;

struct Dispatch {
    next_id: u64,
    entries: HashMap<u64, Entry>,
    failure: Option<String>,
}

impl Default for Dispatch {
    fn default() -> Self {
        Self {
            next_id: 1,
            entries: HashMap::new(),
            failure: None,
        }
    }
}

struct Entry {
    reply: Option<oneshot::Sender<MultiplexResponse>>,
    stream: Option<(StreamKind, Arc<Inbox>)>,
    cancel: Option<mpsc::OwnedPermit<Command>>,
}

impl Entry {
    fn cancel(&mut self, id: u64) {
        if let Some(permit) = self.cancel.take() {
            permit.send(Command::Cancel(id));
        }
    }
}

struct Call {
    id: u64,
    routes: Routes,
}

impl Drop for Call {
    fn drop(&mut self) {
        if let Some(mut entry) = self.routes.lock().unwrap().entries.remove(&self.id) {
            entry.cancel(self.id);
        }
    }
}

pub(super) struct MuxStream {
    call: Call,
    inbox: Arc<Inbox>,
    client: MultiplexClient,
}

impl MuxStream {
    pub(super) async fn request(&self, op: Op) -> Result<MultiplexResponse> {
        if !self
            .call
            .routes
            .lock()
            .unwrap()
            .entries
            .contains_key(&self.call.id)
        {
            return Err(Error::Protocol("stream has ended".into()));
        }
        self.client.request(op).await
    }

    pub(super) async fn next_event(&self) -> Result<Option<Event>> {
        match self.inbox.next().await? {
            Some(Item::Event(event)) => Ok(Some(event)),
            None => Ok(None),
            _ => Err(Error::Protocol("expected a stream event".into())),
        }
    }

    pub(super) async fn next_frame(&self) -> Result<Option<WatchFrame>> {
        match self.inbox.next().await? {
            Some(Item::Frame(frame)) => Ok(Some(frame)),
            None => Ok(None),
            _ => Err(Error::Protocol("expected a watch frame".into())),
        }
    }

    pub(super) async fn close(self) -> Result<()> {
        if let Some(entry) = self
            .call
            .routes
            .lock()
            .unwrap()
            .entries
            .get_mut(&self.call.id)
        {
            entry.cancel(self.call.id);
        }
        self.closed().await
    }

    pub(super) async fn closed(&self) -> Result<()> {
        while self.inbox.next().await?.is_some() {}
        Ok(())
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum StreamKind {
    Subscription,
    #[cfg_attr(
        not(any(feature = "browser", feature = "unstable-notes")),
        allow(dead_code)
    )]
    ReliableEvents,
    #[cfg_attr(not(feature = "browser"), allow(dead_code))]
    Watch,
}

enum Item {
    Event(Event),
    Frame(WatchFrame),
}

#[derive(Default)]
struct Inbox {
    state: Mutex<Buffered>,
    ready: Notify,
}

#[derive(Default)]
struct Buffered {
    items: VecDeque<(Item, usize)>,
    bytes: usize,
    missed: u64,
    end: Option<Option<Error>>,
}

impl Inbox {
    fn event(&self, event: Event, bytes: usize, lossy: bool) -> bool {
        const MAX_EVENTS: usize = 64;
        const MAX_EVENT_BYTES: usize = 8 << 20;
        let mut state = self.state.lock().unwrap();
        if state.missed > 0
            || state.items.len() >= MAX_EVENTS
            || bytes > MAX_EVENT_BYTES - state.bytes
        {
            if !lossy {
                return false;
            }
            let missed = match event {
                Event::Lagged { missed } => missed.unwrap_or(1),
                _ => 1,
            };
            state.missed = state.missed.saturating_add(missed);
        } else {
            state.bytes += bytes;
            state.items.push_back((Item::Event(event), bytes));
        }
        self.ready.notify_one();
        true
    }

    fn frame(&self, frame: WatchFrame) {
        let mut state = self.state.lock().unwrap();
        state.items.clear();
        state.items.push_back((Item::Frame(frame), 0));
        self.ready.notify_one();
    }

    fn end(&self, error: Option<Error>, discard: bool) {
        let mut state = self.state.lock().unwrap();
        if discard {
            state.items.clear();
            state.bytes = 0;
            state.missed = 0;
        }
        state.end = Some(error);
        self.ready.notify_one();
    }

    async fn next(&self) -> Result<Option<Item>> {
        loop {
            {
                let mut state = self.state.lock().unwrap();
                if let Some((item, bytes)) = state.items.pop_front() {
                    state.bytes -= bytes;
                    return Ok(Some(item));
                }
                if state.missed > 0 {
                    let missed = std::mem::take(&mut state.missed);
                    return Ok(Some(Item::Event(Event::Lagged {
                        missed: Some(missed),
                    })));
                }
                if let Some(end) = &mut state.end {
                    return end.take().map_or(Ok(None), Err);
                }
            }
            self.ready.notified().await;
        }
    }
}

async fn run(
    mut reader: BufReader<impl AsyncRead + Unpin>,
    mut writer: impl AsyncWrite + Unpin,
    mut commands: mpsc::Receiver<Command>,
    mut ending: Ending,
    pulse: Option<(Pulse, Heard)>,
) {
    let every = pulse.as_ref().map(|(pulse, _)| pulse.every);
    let (seen, mut pictures) = mpsc::unbounded_channel();
    // Only a connection with a pulse has a bridge, which wants to know.
    let seen = every.map(|_| seen);
    let routes = &ending.routes;
    let result = tokio::select! {
        read = receive(&mut reader, routes, seen) => read,
        write = send(&mut writer, &mut commands, &mut pictures, routes, every) => write,
        silent = silence(pulse) => silent,
    };
    ending.reason = result
        .err()
        .map_or_else(|| "writer closed".into(), |e| e.to_string());
}

/// Tells everyone who waits that the connection ended, also when its task is
/// dropped with the runtime.
struct Ending {
    routes: Routes,
    reason: String,
}

impl Drop for Ending {
    fn drop(&mut self) {
        let mut routes = self.routes.lock().unwrap();
        routes.failure = Some(self.reason.clone());
        for entry in routes.entries.drain().map(|(_, entry)| entry) {
            if let Some((_, inbox)) = entry.stream {
                inbox.end(Some(connection_lost(&self.reason)), true);
            }
        }
    }
}

/// What a client says for each picture of a watch it received. It is for
/// `clast-browser bridge`, which does not pass it on.
pub(super) const SEEN: &[u8] = b"{\"type\":\"seen\"}\n";

/// How a connection over a network, to `clast-browser bridge`, shows both
/// ends that it is alive. It also acknowledges each picture of a watch.
#[derive(Clone, Copy)]
#[cfg_attr(not(feature = "browser"), allow(dead_code))]
pub(super) struct Pulse {
    /// How often this end asks for something small.
    pub every: Duration,
    /// Hearing nothing for this long ends the connection.
    pub limit: Duration,
}

/// When something last came from the other end.
#[derive(Clone)]
struct Heard(Arc<Mutex<Instant>>);

impl Default for Heard {
    fn default() -> Self {
        Self(Arc::new(Mutex::new(Instant::now())))
    }
}

/// Notes every part of a message: a picture on a slow line is no silence.
struct Listening<R> {
    reader: R,
    heard: Heard,
}

impl<R: AsyncRead + Unpin> AsyncRead for Listening<R> {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        let read = Pin::new(&mut self.reader).poll_read(cx, buf);
        if read.is_ready() {
            *self.heard.0.lock().unwrap() = Instant::now();
        }
        read
    }
}

/// Ends once nothing came for the limit.
async fn silence(pulse: Option<(Pulse, Heard)>) -> Result<()> {
    let Some((Pulse { limit, .. }, heard)) = pulse else {
        return std::future::pending().await;
    };
    loop {
        let until = *heard.0.lock().unwrap() + limit;
        if until <= Instant::now() {
            let limit = limit.as_secs();
            let why = format!("heard nothing from the server for {limit} seconds");
            return Err(io::Error::new(io::ErrorKind::TimedOut, why).into());
        }
        tokio::time::sleep_until(until).await;
    }
}

async fn send(
    writer: &mut (impl AsyncWrite + Unpin),
    commands: &mut mpsc::Receiver<Command>,
    pictures: &mut mpsc::UnboundedReceiver<()>,
    routes: &Routes,
    pulse: Option<Duration>,
) -> Result<()> {
    let mut beat = pulse.map(tokio::time::interval);
    if let Some(beat) = &mut beat {
        beat.set_missed_tick_behavior(MissedTickBehavior::Delay);
    }
    loop {
        let next_beat = async {
            match &mut beat {
                Some(beat) => beat.tick().await,
                None => std::future::pending().await,
            }
        };
        let line = tokio::select! {
            command = commands.recv() => match command {
                Some(Command::Request(line)) => line,
                Some(Command::Cancel(id)) => {
                    json_line(serde_json::to_vec(&ClientMessage::Cancel { id }))?
                }
                None => return Ok(()),
            },
            Some(()) = pictures.recv() => SEEN.to_vec(),
            _ = next_beat => beat_line(routes)?,
        };
        writer.write_all(&line).await?;
        writer.flush().await?;
    }
}

/// The smallest question to an owner's service. Nobody waits for the answer:
/// hearing it is enough.
fn beat_line(routes: &Routes) -> Result<Vec<u8>> {
    let mut routes = routes.lock().unwrap();
    let id = routes.next_id;
    routes.next_id += 1;
    json_line(serde_json::to_vec(&ClientMessage::Request {
        id,
        action: None,
        op: Op::GetBrowserApp,
    }))
}

async fn read_line(
    reader: &mut BufReader<impl AsyncRead + Unpin>,
    line: &mut Vec<u8>,
) -> io::Result<()> {
    const MAX_REPLY_LINE: u64 = 128 << 20;
    line.clear();
    reader.take(MAX_REPLY_LINE).read_until(b'\n', line).await?;
    if line.ends_with(b"\n") {
        return Ok(());
    }
    let kind = if line.len() as u64 == MAX_REPLY_LINE {
        io::ErrorKind::InvalidData
    } else {
        io::ErrorKind::UnexpectedEof
    };
    Err(io::Error::new(
        kind,
        "incomplete or oversized service message",
    ))
}

async fn read_image(
    reader: &mut BufReader<impl AsyncRead + Unpin>,
    kind: ImageKind,
    id: u64,
) -> io::Result<Vec<u8>> {
    let mut header = [0; IMAGE_HEADER_LEN];
    reader.read_exact(&mut header).await?;
    let header = ImageHeader::decode(&header)?;
    if header.kind != kind || header.id != id {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "image does not match its metadata",
        ));
    }
    let mut image = vec![0; header.payload_len()];
    reader.read_exact(&mut image).await?;
    Ok(image)
}

async fn receive(
    reader: &mut BufReader<impl AsyncRead + Unpin>,
    routes: &Routes,
    seen: Option<mpsc::UnboundedSender<()>>,
) -> Result<()> {
    let mut line = Vec::new();
    loop {
        read_line(reader, &mut line).await?;
        match serde_json::from_slice(&line).map_err(|e| Error::Protocol(e.to_string()))? {
            ServerMessage::Response {
                id,
                result,
                identity,
                close_reason,
                notice,
            } => {
                let result = match result {
                    Outcome::Ok(reply) => {
                        reply_result(super::Outcome::Ok(reply)).map(MultiplexReply::Reply)
                    }
                    Outcome::Err(error) => Err(Error::Service(error)),
                    Outcome::Screenshot {
                        revision,
                        element,
                        note_capture,
                    } => {
                        let png = read_image(reader, ImageKind::Screenshot, id).await?;
                        Ok(MultiplexReply::Screenshot(Screenshot {
                            png,
                            revision,
                            element,
                            note_capture,
                        }))
                    }
                };
                let mut routes = routes.lock().unwrap();
                if let Some(entry) = routes.entries.get_mut(&id) {
                    let reply = entry.reply.take();
                    if entry.stream.is_none() || result.is_err() {
                        routes.entries.remove(&id);
                    }
                    if let Some(reply) = reply {
                        let _ = reply.send(MultiplexResponse {
                            result,
                            identity,
                            close_reason,
                            notice,
                        });
                    }
                }
            }
            ServerMessage::Event { stream_id, event } => {
                let mut routes = routes.lock().unwrap();
                if let Some((kind, inbox)) = routes
                    .entries
                    .get(&stream_id)
                    .and_then(|e| e.stream.as_ref())
                {
                    if *kind == StreamKind::Watch {
                        return Err(Error::Protocol("event sent to a watch".into()));
                    }
                    if !inbox.event(event, line.len(), *kind == StreamKind::Subscription) {
                        inbox.end(
                            Some(Error::Protocol("stream event buffer limit exceeded".into())),
                            true,
                        );
                        routes.entries.remove(&stream_id).unwrap().cancel(stream_id);
                    }
                }
            }
            ServerMessage::Frame {
                stream_id,
                revision,
                format,
                css_width,
                css_height,
                url,
                ..
            } => {
                let image = read_image(reader, ImageKind::Watch, stream_id).await?;
                if let Some(seen) = &seen {
                    let _ = seen.send(());
                }
                let routes = routes.lock().unwrap();
                if let Some((kind, inbox)) = routes
                    .entries
                    .get(&stream_id)
                    .and_then(|e| e.stream.as_ref())
                {
                    if *kind != StreamKind::Watch {
                        return Err(Error::Protocol("frame sent to an event stream".into()));
                    }
                    inbox.frame(WatchFrame {
                        image,
                        format,
                        revision,
                        css_size: css_width.zip(css_height).map(|(w, h)| [w, h]),
                        url,
                    });
                }
            }
            ServerMessage::StreamEnd { stream_id, error } => {
                let mut routes = routes.lock().unwrap();
                if let Some((_, inbox)) = routes.entries.remove(&stream_id).and_then(|e| e.stream) {
                    inbox.end(error.map(Error::Service), false);
                }
            }
            ServerMessage::Welcome { .. } => {
                return Err(Error::Protocol("unexpected v4 welcome".into()));
            }
        }
    }
}
