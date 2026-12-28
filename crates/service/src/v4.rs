//! Multiplexed connections. Work is scoped to the connection future, so it
//! drops before the common disconnect cleanup, even on revocation.

use std::collections::VecDeque;
use std::io;
use std::sync::Mutex;

use futures_util::future::{AbortHandle, Abortable, BoxFuture};
use futures_util::stream::{FuturesUnordered, StreamExt};
use tokio::sync::{Notify, watch};

use clast_browser_protocol::CloseReason;
use clast_browser_protocol::v4::{
    ClientMessage, ImageHeader, ImageKind, Outcome as ResultBody, PROTOCOL_VERSION,
    ServerMessage as Message,
};

use super::*;

const MAX_REQUESTS: usize = 32;
const MAX_STREAMS: usize = 16;
const MAX_OUTPUT: usize = 128;
const MAX_OUTPUT_BYTES: usize = 128 << 20;
const WRITE_TIMEOUT: Duration = Duration::from_secs(5);

pub(super) async fn welcome(write: &mut WriteHalf, role: Role) -> io::Result<()> {
    Packet::json(&Message::Welcome {
        protocol: PROTOCOL_VERSION,
        role,
    })?
    .write(write)
    .await
}

impl Service {
    pub(super) async fn requests_v4(
        &self,
        grant: &Grant<Ctx<DynContext>>,
        conn: u64,
        agent: Option<JournalAgent>,
        mut reader: BufReader<ReadHalf>,
        mut write: WriteHalf,
    ) -> io::Result<()> {
        let output = Arc::new(Output::default());
        let clips = Mutex::new(None);
        let app = Mutex::new(std::sync::Weak::new());
        let announce = |event| {
            if let Grant::Workspace(w, _) = grant {
                w.events.send(event);
            }
        };
        let mut connection = Connection {
            service: self,
            grant,
            conn,
            agent: &agent,
            output: &output,
            clips: &clips,
            app: &app,
            announce: &announce,
            active: HashMap::new(),
            jobs: FuturesUnordered::new(),
            turns: HashMap::new(),
        };
        let mut line = Vec::new();
        tokio::select! {
            result = async {
                loop {
                    tokio::select! {
                        message = read(&mut reader, &mut line) => match message? {
                            Some(Ok(ClientMessage::Request { id, action, op })) => connection.request(id, action, Ok(op))?,
                            Some(Ok(ClientMessage::Cancel { id })) => {
                                if let Some(active) = connection.active.get(&id) {
                                    active.abort.abort();
                                }
                            }
                            Some(Err(MalformedMessage { request_id: Some(id), .. })) => {
                                connection.request(id, None, Err(malformed_operation()))?;
                            }
                            Some(Err(e)) => return Err(io::Error::other(e.message)),
                            None => return Ok(()),
                        },
                        Some((id, done)) = connection.jobs.next() => connection.finished(id, done?)?,
                    }
                }
            } => result,
            result = output.write(&mut write) => result,
            () = output.failed.notified() => Err(overloaded()),
        }
    }
}

async fn read(
    reader: &mut BufReader<ReadHalf>,
    line: &mut Vec<u8>,
) -> io::Result<Option<Result<ClientMessage, MalformedMessage>>> {
    // read_until retains a partial line when select polls a completed job first.
    let remaining = MAX_LINE - line.len() as u64;
    (&mut *reader)
        .take(remaining)
        .read_until(b'\n', line)
        .await?;
    if line.is_empty() {
        return Ok(None);
    }
    if !line.ends_with(b"\n") {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "incomplete or oversized request",
        ));
    }
    let message = decode_message(line);
    line.clear();
    Ok(Some(message))
}

type ContextOf = Ctx<DynContext>;
type Jobs<'a, C> = FuturesUnordered<BoxFuture<'a, (u64, io::Result<Finished<C>>)>>;

struct Connection<'a> {
    service: &'a Service,
    grant: &'a Grant<ContextOf>,
    conn: u64,
    agent: &'a Option<JournalAgent>,
    output: &'a Arc<Output>,
    clips: &'a Mutex<Option<Arc<ClipSession>>>,
    app: &'a Mutex<std::sync::Weak<app_requests::Registration>>,
    announce: &'a (dyn Fn(Event) + Sync),
    active: HashMap<u64, Active>,
    jobs: Jobs<'a, ContextOf>,
    turns: HashMap<Lane, watch::Sender<VecDeque<u64>>>,
}

#[derive(Clone, Copy)]
enum Kind {
    Request,
    Stream,
    Claims(u64),
    Profile,
    AppOpening,
    App,
}

struct Active {
    abort: AbortHandle,
    kind: Kind,
}

enum Finished<C> {
    Reply(Packet),
    Watch(Watching<C>),
    App(app_requests::Attached),
    End(Option<ErrorBody>),
    Canceled,
}

impl<'a> Connection<'a> {
    fn start(
        &mut self,
        id: u64,
        kind: Kind,
        task: impl Future<Output = io::Result<Finished<ContextOf>>> + Send + 'a,
    ) {
        let (abort, registration) = AbortHandle::new_pair();
        self.active.insert(id, Active { abort, kind });
        self.jobs.push(Box::pin(async move {
            let done = Abortable::new(task, registration).await;
            (id, done.unwrap_or(Ok(Finished::Canceled)))
        }));
    }

    fn stream_room(&self) -> bool {
        self.active
            .values()
            .filter(|a| !matches!(a.kind, Kind::Request))
            .count()
            < MAX_STREAMS
    }

    fn request(
        &mut self,
        id: u64,
        action: Option<String>,
        op: Result<Op, ErrorBody>,
    ) -> io::Result<()> {
        if self.active.contains_key(&id) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "request id already active",
            ));
        }
        let mut op = match op {
            Ok(op) => op,
            Err(e) => return self.refuse(id, e),
        };
        if self
            .active
            .values()
            .filter(|a| matches!(a.kind, Kind::Request))
            .count()
            >= MAX_REQUESTS
        {
            return self.refuse(id, err(ErrorCode::Busy, "too many requests in flight"));
        }
        let service = self.service;
        let grant = self.grant;
        let output = self.output;
        let mut conn = self.conn;
        agent_called(grant);

        if self
            .active
            .values()
            .any(|a| matches!(a.kind, Kind::App | Kind::AppOpening))
        {
            if !matches!(op, Op::AnswerAppRequest { .. } | Op::DetachApp) || action.is_some() {
                return self.refuse(
                    id,
                    forbidden("an attached app connection only answers app requests"),
                );
            }
            let Some(registration) = lock(self.app).upgrade() else {
                return self.refuse(
                    id,
                    err(
                        ErrorCode::UnknownRequest,
                        "no open app request with that id",
                    ),
                );
            };
            self.start(id, Kind::Request, async move {
                let outcome = registration.answer(op).await;
                Ok(Finished::Reply(response(id, outcome, None)?))
            });
            return Ok(());
        }

        match (&op, grant, &action) {
            (Op::AttachApp { session }, _, None) => {
                if !self.active.is_empty() {
                    return self.refuse(
                        id,
                        err(ErrorCode::Busy, "attach the app on its own connection"),
                    );
                }
                let session = session.clone();
                self.start(id, Kind::AppOpening, async move {
                    match service.attach_app(grant, session.as_deref(), conn).await {
                        Ok(attached) => Ok(Finished::App(attached)),
                        Err(error) => Ok(Finished::Reply(response(id, Outcome::Err(error), None)?)),
                    }
                });
                return Ok(());
            }
            (Op::Subscribe | Op::NoteClaims { .. }, Grant::Workspace(w, access), None)
                if service.caps(w).contains(&Capability::Events) =>
            {
                if !self.stream_room() {
                    return self.refuse(id, stream_limit());
                }
                let events = w.events.sender.subscribe();
                let identity = Some(service.workspace_identity(w));
                if let Op::NoteClaims { holder } = op {
                    if let Err(e) = validate_holder(&holder) {
                        return output.reliable(response(id, Outcome::Err(e), identity)?);
                    }
                    if self
                        .active
                        .values()
                        .any(|a| matches!(a.kind, Kind::Claims(_)))
                    {
                        return self.refuse(id, err(ErrorCode::Busy, "note claims already open"));
                    }
                    let scope = service.next_connection.fetch_add(1, Ordering::Relaxed);
                    w.events.claims.register(scope, holder);
                    if !matches!(access, Access::Tab { .. }) {
                        w.events.claims.reads_all(scope);
                    }
                    let claims = ClaimScope {
                        events: &w.events,
                        conn: scope,
                    };
                    output.reliable(response(id, Outcome::Ok(Reply::Done), identity)?)?;
                    self.start(
                        id,
                        Kind::Claims(scope),
                        claims.run(id, grant.event_view(), events, output),
                    );
                } else {
                    let host = *access == Access::Host;
                    let listening = host.then(|| w.pairing.host_subscribed(self.announce));
                    output.reliable(response(id, Outcome::Ok(Reply::Done), identity)?)?;
                    self.start(id, Kind::Stream, async move {
                        let _listening = listening;
                        subscription(id, grant.event_view(), events, output).await?;
                        Ok(Finished::End(None))
                    });
                }
                return Ok(());
            }
            (Op::AttachProfile, Grant::Owner, None) => {
                if !self.stream_room() {
                    return self.refuse(id, stream_limit());
                }
                let (registered, store) = match service.register_profile(conn) {
                    Ok(profile) => profile,
                    Err(e) => return self.refuse(id, e),
                };
                output.reliable(response(id, Outcome::Ok(Reply::Profile { store }), None)?)?;
                let sender = Arc::clone(output);
                let attached = service.signins.attach_events(move |event| {
                    if event_packet(id, event)
                        .and_then(|packet| sender.reliable(packet))
                        .is_err()
                    {
                        sender.failed.notify_one();
                    }
                });
                service.profile_started();
                let profile = ProfileScope {
                    _attached: attached,
                    _registered: registered,
                };
                self.start(id, Kind::Profile, async move {
                    let _profile = profile;
                    std::future::pending().await
                });
                return Ok(());
            }
            (Op::AnswerSiteSignin { .. } | Op::AnswerLoginFill { .. }, Grant::Owner, None)
                if self
                    .active
                    .values()
                    .any(|a| matches!(a.kind, Kind::Profile) && !a.abort.is_aborted()) =>
            {
                return output.reliable(response(id, service.profile_answer(op), None)?);
            }
            (Op::NoteClaim { .. } | Op::NoteRelease { .. }, Grant::Workspace(..), None) => {
                if let Some(scope) = self.active.values().find_map(|a| match a.kind {
                    Kind::Claims(scope) if !a.abort.is_aborted() => Some(scope),
                    _ => None,
                }) {
                    conn = scope;
                }
            }
            _ => {}
        }

        // Before the wait for the calls ahead of it.
        let came = Instant::now();
        let arrived = arrival(grant, conn, &mut op);
        let lane = Lane::for_op(grant, &mut op);
        self.turns.retain(|_, turn| turn.receiver_count() > 0);
        let turn = lane.map(|lane| Turn::new(id, self.turns.entry(lane).or_default().clone()));
        let agent = self.agent;
        let clips = self.clips;
        self.start(id, Kind::Request, async move {
            let arrived = match arrived {
                None => service.replay_arrival(grant, conn, &op).await,
                arrived => arrived,
            };
            let turn = if let Some(mut turn) = turn {
                turn.ready().await;
                Some(turn)
            } else {
                None
            };
            let op = if action.is_none() {
                match op {
                    Op::Watch { session, tab } if grant.can_watch(&session) => {
                        return match service.watch_start(conn, &session, &tab).await {
                            Ok(watching) => Ok(Finished::Watch(watching)),
                            Err(e) => Ok(Finished::Reply(response(id, Outcome::Err(e), None)?)),
                        };
                    }
                    Op::WatchClip {
                        session,
                        tab,
                        reference,
                    } if grant.can_watch(&session) => {
                        let reply =
                            watch_clip(service, clips, conn, &session, tab, reference, turn).await;
                        let outcome = reply.map_or_else(Outcome::Err, Outcome::Ok);
                        return Ok(Finished::Reply(response(id, outcome, None)?));
                    }
                    op => op,
                }
            } else {
                op
            };
            let _turn = turn;
            let Some((
                super::ServerMessage::Response {
                    result,
                    identity,
                    close_reason,
                    notice,
                    ..
                },
                unheard,
            )) = service
                .respond(grant, conn, agent, (id, op, action), (came, arrived), None)
                .await?
            else {
                unreachable!("respond returns a response without v3 socket handling");
            };
            let mut packet = Packet::response(id, result, identity, close_reason, notice)?;
            packet.unheard = unheard;
            Ok(Finished::Reply(packet))
        });
        Ok(())
    }

    fn refuse(&self, id: u64, error: ErrorBody) -> io::Result<()> {
        let identity = match self.grant {
            Grant::Workspace(w, _) => Some(self.service.workspace_identity(w)),
            _ => None,
        };
        self.output
            .reliable(response(id, Outcome::Err(error), identity)?)
    }

    fn finished(&mut self, id: u64, done: Finished<ContextOf>) -> io::Result<()> {
        let active = self.active.remove(&id).expect("job has an active id");
        match done {
            Finished::Reply(packet) => self.output.reliable(packet),
            Finished::Watch(watching) => {
                if !self.stream_room() {
                    return self.refuse(id, stream_limit());
                }
                self.output
                    .reliable(response(id, Outcome::Ok(Reply::Done), None)?)?;
                let (service, conn, output) = (self.service, self.conn, self.output);
                self.start(id, Kind::Stream, async move {
                    service
                        .watch_frames(conn, watching, async |tab, latest| {
                            watch_output(id, tab, latest, output)
                                .await
                                .map(Finished::End)
                        })
                        .await
                });
                Ok(())
            }
            Finished::App(mut attached) => {
                let output = self.output;
                output.reliable(response(id, Outcome::Ok(Reply::Done), None)?)?;
                *lock(self.app) = Arc::downgrade(&attached.registration);
                self.start(id, Kind::App, async move {
                    while let Some(event) = attached.next().await? {
                        output.reliable(event_packet(id, event)?)?;
                    }
                    Ok(Finished::End(None))
                });
                Ok(())
            }
            Finished::Canceled if matches!(active.kind, Kind::Request | Kind::AppOpening) => {
                self.refuse(id, err(ErrorCode::Interrupted, "request canceled"))
            }
            Finished::Canceled => self.output.end(id, None),
            Finished::End(error) => self.output.end(id, error),
        }
    }
}

fn stream_limit() -> ErrorBody {
    err(ErrorCode::Busy, "too many open streams")
}

async fn watch_output(
    id: u64,
    tab: &str,
    mut latest: watch::Receiver<Result<WatchFrame, ErrorBody>>,
    output: &Output,
) -> io::Result<Option<ErrorBody>> {
    let mut space = output.space.subscribe();
    while latest.changed().await.is_ok() {
        let frame = match latest.borrow_and_update().clone() {
            Ok(frame) => frame,
            Err(error) => return Ok(Some(error)),
        };
        if !output.push(Packet::frame(id, tab, frame)?, Some(id), false) {
            // Capture continues to replace the latest slot while the writer
            // frees space. A terminal capture error can still end the watch.
            tokio::select! {
                _ = space.changed() => {},
                changed = latest.changed() => {
                    if changed.is_err() { break; }
                }
            }
            latest.mark_changed();
        }
    }
    Ok(None)
}

#[derive(Hash, PartialEq, Eq)]
enum Lane {
    Tab(Option<String>, String),
    Clip,
}

impl Lane {
    fn for_op<C>(grant: &Grant<C>, op: &mut Op) -> Option<Self> {
        // These requests must run while another call on the tab is pending.
        let session = match op {
            Op::Stop { .. }
            | Op::StopSharing { .. }
            | Op::AnswerDialog { .. }
            | Op::WatchedDialog { .. } => return None,
            Op::WatchClip { session, .. } if grant.can_watch(session) => return Some(Self::Clip),
            Op::Drive { session, .. }
            | Op::DriveEnd { session, .. }
            | Op::RunSaved { session, .. }
                if matches!(grant, Grant::Owner) =>
            {
                Some(session.clone())
            }
            _ => None,
        };
        tab_of(op).map(|tab| Self::Tab(session, canonical_tab(tab)))
    }
}

struct Turn {
    id: u64,
    queue: watch::Sender<VecDeque<u64>>,
    changed: watch::Receiver<VecDeque<u64>>,
}

impl Turn {
    fn new(id: u64, queue: watch::Sender<VecDeque<u64>>) -> Self {
        let changed = queue.subscribe();
        queue.send_modify(|waiting| waiting.push_back(id));
        Self { id, queue, changed }
    }

    async fn ready(&mut self) {
        let _ = self.changed.wait_for(|q| q.front() == Some(&self.id)).await;
    }
}

impl Drop for Turn {
    fn drop(&mut self) {
        self.queue.send_modify(|q| q.retain(|id| *id != self.id));
    }
}

struct ClaimScope<'a> {
    events: &'a Stream,
    conn: u64,
}

// Clear the sign-in link before another connection can register as host.
struct ProfileScope<'a> {
    _attached: signin::Attached<'a>,
    _registered: profile::Registered<'a>,
}

impl ClaimScope<'_> {
    async fn run<C>(
        self,
        id: u64,
        view: EventView<'_>,
        mut events: broadcast::Receiver<Recorded>,
        output: &Output,
    ) -> io::Result<Finished<C>> {
        loop {
            let record = match events.recv().await {
                Ok(record) => record,
                Err(broadcast::error::RecvError::Closed) => return Ok(Finished::End(None)),
                Err(broadcast::error::RecvError::Lagged(_)) => return Err(overloaded()),
            };
            for event in claim_events(&self.events.claims, self.conn, &view, record) {
                output.reliable(event_packet(id, event)?)?;
            }
        }
    }
}

impl Drop for ClaimScope<'_> {
    fn drop(&mut self) {
        self.events
            .claims
            .release_all(self.conn, |event| self.events.send(event));
    }
}

async fn subscription(
    id: u64,
    view: EventView<'_>,
    mut events: broadcast::Receiver<Recorded>,
    output: &Output,
) -> io::Result<()> {
    let mut space = output.space.subscribe();
    loop {
        let missed = match events.recv().await {
            Ok(record) => {
                let Some(event) = view.filter(record) else {
                    continue;
                };
                if output.subscription(event_packet(id, event)?) {
                    continue;
                }
                1
            }
            Err(broadcast::error::RecvError::Lagged(n)) => n,
            Err(broadcast::error::RecvError::Closed) => return Ok(()),
        };
        // While output is full the bounded broadcast cursor tracks any
        // further drops. The marker must go before this stream's next event.
        loop {
            if output.subscription(event_packet(id, view.lagged(missed))?) {
                break;
            }
            let _ = space.changed().await;
        }
    }
}

async fn watch_clip(
    service: &Service,
    clips: &Mutex<Option<Arc<ClipSession>>>,
    conn: u64,
    session: &str,
    tab: String,
    reference: Option<String>,
    turn: Option<Turn>,
) -> Result<Reply, ErrorBody> {
    let entry = service.find_session(session).await?;
    if entry.hosted.is_some() {
        return Err(forbidden("use the local picker for hosted tabs"));
    }
    let clip = {
        let mut clip = lock(clips);
        if clip
            .as_ref()
            .is_none_or(|clip| !Arc::ptr_eq(&clip.events, &entry.events))
        {
            *clip = Some(Arc::new(ClipSession {
                events: entry.events.clone(),
                conn,
            }));
        }
        clip.as_ref().expect("clip workspace selected").clone()
    };
    if let Some(reference) = reference {
        // A crop already sent to Chromium must hold the capture lock until
        // the viewport is restored, even if its client cancels or hangs up.
        // Hold the lane so repeated cancellation cannot pile up captures.
        let service = service.me.upgrade().expect("connection owns the service");
        return tokio::spawn(async move {
            let (_turn, _clip) = (turn, clip);
            Box::pin(service.watch_clip(&entry, conn, &tab, Some(&reference))).await
        })
        .await
        .map_err(|e| err(ErrorCode::Engine, &format!("watch clip: {e}")))?;
    }
    let mut cleanup = PickCleanup {
        service: service.me.upgrade(),
        entry: entry.clone(),
        conn,
        turn,
    };
    let result = Box::pin(service.watch_clip(&entry, conn, &tab, None)).await;
    service.release_pickers(&entry, conn).await;
    cleanup.service = None;
    result
}

struct PickCleanup {
    service: Option<Arc<Service>>,
    entry: Arc<WorkspaceEntry<ContextOf>>,
    conn: u64,
    turn: Option<Turn>,
}

impl Drop for PickCleanup {
    fn drop(&mut self) {
        if let Some(service) = self.service.take() {
            let (entry, conn) = (self.entry.clone(), self.conn);
            let turn = self.turn.take();
            tokio::spawn(async move {
                let _turn = turn;
                service.release_pickers(&entry, conn).await;
            });
        }
    }
}

struct Packet {
    line: Vec<u8>,
    image: Option<(ImageHeader, Arc<Vec<u8>>)>,
    /// The new workspace this reply names, which ends if it is not written.
    unheard: Option<Unstarted>,
}

impl Packet {
    fn json(message: &Message) -> io::Result<Self> {
        let mut line = serde_json::to_vec(message).map_err(io::Error::other)?;
        line.push(b'\n');
        Ok(Self {
            line,
            image: None,
            unheard: None,
        })
    }

    fn response(
        id: u64,
        outcome: Outcome,
        identity: Option<ReplyIdentity>,
        close_reason: Option<CloseReason>,
        notice: Option<Notice>,
    ) -> io::Result<Self> {
        let (result, pixels) = match outcome {
            Outcome::Ok(Reply::Screenshot {
                png_base64,
                revision,
                element,
                note_capture,
            }) => (
                ResultBody::Screenshot {
                    revision,
                    element,
                    note_capture,
                },
                Some(png_base64),
            ),
            Outcome::Ok(reply) => (ResultBody::Ok(reply), None),
            Outcome::Err(error) => (ResultBody::Err(error), None),
        };
        let mut packet = Self::json(&Message::Response {
            id,
            result,
            identity,
            close_reason,
            notice,
        })?;
        if let Some(image) = pixels {
            let bytes = base64::engine::general_purpose::STANDARD
                .decode(image)
                .map_err(io::Error::other)?;
            packet.set_image(ImageKind::Screenshot, id, Arc::new(bytes))?;
        }
        Ok(packet)
    }

    fn frame(id: u64, tab: &str, frame: WatchFrame) -> io::Result<Self> {
        let mut packet = Self::json(&Message::Frame {
            stream_id: id,
            tab: tab.to_owned(),
            revision: frame.revision,
            format: frame.format,
            css_width: frame.css_size.map(|size| size[0]),
            css_height: frame.css_size.map(|size| size[1]),
            url: frame.url,
        })?;
        packet.set_image(ImageKind::Watch, id, frame.image.bytes()?)?;
        Ok(packet)
    }

    fn set_image(&mut self, kind: ImageKind, id: u64, bytes: Arc<Vec<u8>>) -> io::Result<()> {
        self.image = Some((ImageHeader::new(kind, id, bytes.len())?, bytes));
        Ok(())
    }

    fn len(&self) -> usize {
        self.line.len()
            + self.image.as_ref().map_or(0, |(header, _)| {
                clast_browser_protocol::v4::IMAGE_HEADER_LEN + header.payload_len()
            })
    }

    async fn write(self, socket: &mut WriteHalf) -> io::Result<()> {
        tokio::time::timeout(WRITE_TIMEOUT, async {
            if self.unheard.is_some() {
                local::write_taken(socket, &self.line).await?;
            } else {
                socket.write_all(&self.line).await?;
            }
            if let Some((header, bytes)) = self.image {
                socket.write_all(&header.encode()).await?;
                socket.write_all(&bytes).await?;
            }
            if let Some(unheard) = self.unheard {
                unheard.disarm();
            }
            Ok(())
        })
        .await?
    }
}

fn response(id: u64, outcome: Outcome, identity: Option<ReplyIdentity>) -> io::Result<Packet> {
    Packet::response(id, outcome, identity, None, None)
}

fn event_packet(stream_id: u64, event: Event) -> io::Result<Packet> {
    Packet::json(&Message::Event { stream_id, event })
}

#[derive(Default)]
struct Output {
    queue: Mutex<Queue>,
    ready: Notify,
    space: watch::Sender<()>,
    failed: Notify,
}

#[derive(Default)]
struct Queue {
    packets: VecDeque<(Option<u64>, Packet)>,
    bytes: usize,
}

impl Queue {
    fn remove_frame(&mut self, id: u64) {
        if let Some(index) = self
            .packets
            .iter()
            .position(|(watch, _)| *watch == Some(id))
        {
            let (_, packet) = self.packets.remove(index).expect("located frame");
            self.bytes -= packet.len();
        }
    }
}

impl Output {
    fn push(&self, packet: Packet, watch: Option<u64>, lossy: bool) -> bool {
        let mut queue = lock(&self.queue);
        if let Some(id) = watch {
            queue.remove_frame(id);
        }
        // Keep room for replies and stream ends during an event burst.
        let (count, bytes) = if lossy {
            (MAX_OUTPUT / 2, MAX_OUTPUT_BYTES / 4)
        } else {
            (MAX_OUTPUT, MAX_OUTPUT_BYTES)
        };
        if queue.packets.len() >= count || packet.len() > bytes.saturating_sub(queue.bytes) {
            return false;
        }
        queue.bytes += packet.len();
        queue.packets.push_back((watch, packet));
        self.ready.notify_one();
        true
    }

    fn reliable(&self, packet: Packet) -> io::Result<()> {
        self.push(packet, None, false)
            .then_some(())
            .ok_or_else(overloaded)
    }

    fn subscription(&self, packet: Packet) -> bool {
        self.push(packet, None, true)
    }

    fn end(&self, id: u64, error: Option<ErrorBody>) -> io::Result<()> {
        lock(&self.queue).remove_frame(id);
        self.reliable(Packet::json(&Message::StreamEnd {
            stream_id: id,
            error,
        })?)?;
        self.space.send_replace(());
        Ok(())
    }

    fn pop(&self) -> Option<Packet> {
        let mut queue = lock(&self.queue);
        let (_, packet) = queue.packets.pop_front()?;
        queue.bytes -= packet.len();
        self.space.send_replace(());
        Some(packet)
    }

    async fn write(&self, socket: &mut WriteHalf) -> io::Result<()> {
        loop {
            match self.pop() {
                Some(packet) => packet.write(socket).await?,
                None => self.ready.notified().await,
            }
        }
    }
}

fn overloaded() -> io::Error {
    io::Error::other("connection output limit exceeded")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_tab_grants_claims_report_loss_without_a_count() {
        let tabs = Mutex::new(tab_lifecycle::Tabs::default());
        let share = lock(&tabs).share_scope("shared");
        let notes = Mutex::default();
        let heard = |tab| {
            let view = EventView {
                host: false,
                person: false,
                tab,
            };
            claim_events(&Default::default(), 1, &view, Recorded::lagged(3))
        };
        let scope = TabScope {
            share: &share,
            tabs: &tabs,
            notes: &notes,
        };
        assert_eq!(heard(Some(scope)), [Event::Lagged { missed: None }]);
        assert_eq!(heard(None), [Event::Lagged { missed: Some(3) }]);
    }

    /// The service forgets a closed tab's ancestry after a while, maybe before
    /// the claims connection reads that it closed.
    #[test]
    fn a_tab_grants_claim_hears_of_a_close_the_view_forgot() {
        let tabs = Mutex::new(tab_lifecycle::Tabs::default());
        let share = lock(&tabs).share_scope("shared");
        let notes = Mutex::default();
        let view = EventView {
            host: false,
            person: false,
            tab: Some(TabScope {
                share: &share,
                tabs: &tabs,
                notes: &notes,
            }),
        };
        let claims = super::super::claims::Claims::default();
        claims.register(1, "agent".into());
        claims.claim(1, "child").unwrap();
        claims.close_tab("child");
        let closed = || Event::TabClosed {
            tab: "child".into(),
        };
        let record = Recorded {
            event: closed(),
            exit: None,
            group: None,
        };
        assert_eq!(claim_events(&claims, 1, &view, record), [closed()]);
    }

    #[tokio::test]
    async fn a_lagging_tab_subscription_reports_loss_without_a_count() {
        let tabs = Mutex::new(tab_lifecycle::Tabs::default());
        let share = lock(&tabs).share_scope("shared");
        let notes = Mutex::default();
        let view = EventView {
            host: false,
            person: false,
            tab: Some(TabScope {
                share: &share,
                tabs: &tabs,
                notes: &notes,
            }),
        };
        let (sender, events) = broadcast::channel(1);
        let event = Recorded {
            event: Event::TabClosed {
                tab: "other".into(),
            },
            exit: None,
            group: None,
        };
        assert!(sender.send(event.clone()).is_ok());
        assert!(sender.send(event).is_ok());
        drop(sender);

        let output = Output::default();
        subscription(1, view, events, &output).await.unwrap();
        let message: Message = serde_json::from_slice(&output.pop().unwrap().line).unwrap();
        assert_eq!(
            message,
            Message::Event {
                stream_id: 1,
                event: Event::Lagged { missed: None },
            }
        );
        assert!(output.pop().is_none());
    }

    #[test]
    fn reliable_queue_bounds_count_and_bytes() {
        let output = Output::default();
        for id in 0..MAX_OUTPUT as u64 {
            output
                .reliable(response(id, Outcome::Ok(Reply::Done), None).unwrap())
                .unwrap();
        }
        assert!(
            output
                .reliable(response(0, Outcome::Ok(Reply::Done), None).unwrap())
                .is_err()
        );
        while output.pop().is_some() {}

        let bytes = Arc::new(vec![0; MAX_OUTPUT_BYTES / 4]);
        let packet = |id| {
            let mut packet = response(id, Outcome::Ok(Reply::Done), None).unwrap();
            packet
                .set_image(ImageKind::Screenshot, id, bytes.clone())
                .unwrap();
            packet
        };
        for id in 0..3 {
            output.reliable(packet(id)).unwrap();
        }
        assert!(output.reliable(packet(3)).is_err());
        output.pop().unwrap();
        output.reliable(packet(4)).unwrap();
    }

    #[test]
    fn watch_replaces_its_unsent_frame_and_stream_end_discards_it() {
        let output = Output::default();
        let frame = |id, revision| {
            Packet::frame(
                id,
                "t1",
                WatchFrame {
                    image: WatchImage::Raw(Arc::new(vec![revision as u8])),
                    revision,
                    format: FrameFormat::Png,
                    css_size: None,
                    url: None,
                },
            )
            .unwrap()
        };
        assert!(output.push(frame(1, 1), Some(1), false));
        assert!(output.push(frame(2, 1), Some(2), false));
        assert!(output.push(frame(1, 2), Some(1), false));
        output.end(2, None).unwrap();
        let (header, bytes) = output.pop().unwrap().image.unwrap();
        assert_eq!((header.id, bytes.as_slice()), (1, &[2][..]));
        let end: Message = serde_json::from_slice(&output.pop().unwrap().line).unwrap();
        assert_eq!(
            end,
            Message::StreamEnd {
                stream_id: 2,
                error: None
            }
        );
        assert!(output.pop().is_none());
    }
}
