//! A workspace's pending downloads and file pickers, independent of its engine.

use std::collections::{HashMap, HashSet, VecDeque};
use std::io;
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use clast_browser_engine::{AppDecision, AppRequests, AppState, Moment, TabId, download_name};
use clast_browser_protocol::{
    AppAnswer, AppRequestEnd, AppWant, Download, DownloadState, FileActivity, FileOutcome,
};
use tokio::io::AsyncReadExt;
use tokio::sync::{broadcast, oneshot, watch};
use tokio::time::Instant;

use super::{
    Access, BufReader, Capability, ErrorBody, ErrorCode, Event, Grant, Granted, Notice, Op,
    Outcome, ReadHalf, Reply, ServerMessage, Service, Stream, WriteHalf, client_tab, err,
    forbidden, lease::Leases, lock, read_message, redact, secrets::Redactor,
};

const ANSWER_WITHIN: Duration = Duration::from_secs(120);
const MAX_PENDING: usize = 16;
const EVENT_BUFFER: usize = 64;

pub(super) struct Broker {
    attached: watch::Sender<AppState>,
    state: Mutex<State>,
}

struct State {
    stream: Option<broadcast::Sender<Event>>,
    apps: HashMap<u64, Option<String>>,
    context: Option<Arc<()>>,
    pending: HashMap<u64, Pending>,
    /// Downloads with a yes whose end no app has heard of.
    saving: HashSet<u64>,
    /// How often an agent put files in an input of the page, by tab.
    uploads: HashMap<String, u64>,
    notices: VecDeque<(String, FileActivity, FileOutcome)>,
    /// The latest downloads, oldest first.
    downloads: VecDeque<Listed>,
    /// The id of the last download.
    last_download: u64,
}

/// A download for the workspace's agents.
struct Listed {
    /// The question about it, if an app was asked.
    request: Option<u64>,
    /// Its path is where the app wants it, until it is there.
    download: Download,
}

// Unique across workspaces, including when two apps answer on the same host.
static NEXT_REQUEST: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);

struct Pending {
    tab: String,
    origin: String,
    want: AppWant,
    by_person: bool,
    deadline: Instant,
    answer: oneshot::Sender<AppAnswer>,
    timer: tokio::task::AbortHandle,
    /// Before the engine withdraws it.
    page_went: bool,
}

impl Pending {
    fn event(&self, request: u64) -> Event {
        Event::AppRequested {
            request,
            tab: self.tab.clone(),
            origin: self.origin.clone(),
            want: self.want.clone(),
            expires_in_ms: self
                .deadline
                .saturating_duration_since(Instant::now())
                .as_millis() as u64,
            by_person: Some(self.by_person),
        }
    }
}

impl Default for Broker {
    fn default() -> Self {
        Self {
            attached: watch::channel(AppState::Detached).0,
            state: Mutex::new(State {
                stream: Some(broadcast::channel(EVENT_BUFFER).0),
                apps: HashMap::new(),
                context: None,
                pending: HashMap::new(),
                saving: HashSet::new(),
                uploads: HashMap::new(),
                notices: VecDeque::new(),
                downloads: VecDeque::new(),
                last_download: 0,
            }),
        }
    }
}

impl State {
    fn send(&self, event: Event) {
        if let Some(stream) = &self.stream {
            let _ = stream.send(event);
        }
    }

    fn cancel(&mut self, tab: Option<&str>) -> Vec<Pending> {
        self.cancel_matching(|pending| tab.is_none_or(|tab| tab == pending.tab))
    }

    fn cancel_matching(&mut self, matches: impl Fn(&Pending) -> bool) -> Vec<Pending> {
        let cancelled: Vec<_> = self
            .pending
            .extract_if(|_, pending| matches(pending))
            .collect();
        for (request, pending) in &cancelled {
            pending.timer.abort();
            self.send(Event::AppRequestEnded {
                request: *request,
                reason: AppRequestEnd::Cancelled,
            });
            self.becomes(*request, DownloadState::Cancelled);
        }
        cancelled.into_iter().map(|(_, p)| p).collect()
    }

    fn list(&mut self, request: Option<u64>, tab: &str, state: DownloadState) {
        if self.downloads.len() == EVENT_BUFFER {
            self.downloads.pop_front();
        }
        self.last_download += 1;
        let download = Download {
            id: self.last_download,
            tab: tab.to_owned(),
            state,
            path: None,
        };
        self.downloads.push_back(Listed { request, download });
    }

    /// The download that `request` was about, if the list still has it.
    fn listed(&mut self, request: u64) -> Option<&mut Download> {
        let mut listed = self.downloads.iter_mut();
        let listed = listed.find(|listed| listed.request == Some(request));
        listed.map(|listed| &mut listed.download)
    }

    fn becomes(&mut self, request: u64, state: DownloadState) {
        if let Some(download) = self.listed(request) {
            download.state = state;
        }
    }

    /// The browser context went, and its approved downloads with it.
    fn end_context(&mut self) {
        self.context = None;
        self.uploads.clear();
        self.cancel(None);
        for request in std::mem::take(&mut self.saving) {
            let saved = false;
            self.send(Event::AppDownloadEnded { request, saved });
            self.becomes(request, DownloadState::Failed);
        }
    }
}

impl Broker {
    pub(super) fn bind(
        events: &Arc<Stream>,
        leases: &Arc<Leases>,
        epoch: u32,
    ) -> Arc<dyn AppRequests> {
        let mut state = lock(&events.apps.state);
        state.end_context();
        let context = Arc::new(());
        state.context = Some(context.clone());
        Arc::new(Sink {
            events: events.clone(),
            leases: leases.clone(),
            epoch,
            context,
        })
    }

    pub(super) fn context_ended(&self) {
        lock(&self.state).end_context();
    }

    /// An agent put files in an input of `tab`: its file pickers need no
    /// answer any more.
    pub(super) fn uploaded(&self, tab: &str) {
        let mut state = lock(&self.state);
        *state.uploads.entry(tab.to_owned()).or_default() += 1;
        state.cancel_matching(|pending| {
            pending.tab == tab && pending.want.activity() == FileActivity::FilePicker
        });
    }

    pub(super) fn close(&self) {
        let mut state = lock(&self.state);
        state.end_context();
        state.apps.clear();
        state.stream = None;
        self.attached.send_replace(AppState::Closed);
    }

    pub(super) fn revoke(events: &Stream, grant: &str) {
        Self::detach_matching(events, |_, id| id == Some(grant));
    }

    fn detach_matching(events: &Stream, remove: impl Fn(u64, Option<&str>) -> bool) {
        let broker = &events.apps;
        let mut state = lock(&broker.state);
        let before = state.apps.len();
        state.apps.retain(|conn, id| !remove(*conn, id.as_deref()));
        if before == 0 || !state.apps.is_empty() {
            return;
        }
        broker.attached.send_replace(AppState::Detached);
        let open: Vec<u64> = state.pending.keys().copied().collect();
        let cancelled = state.cancel(None);
        for request in open {
            state.becomes(request, DownloadState::Refused);
        }
        drop(state);
        for pending in cancelled {
            let activity = pending.want.activity();
            drop(pending.answer);
            Self::publish(events, pending.tab, activity, FileOutcome::Refused);
        }
    }

    /// `to_agent` says whether the reader may see the paths that apps share.
    pub(super) fn downloads(&self, to_agent: bool) -> Vec<Download> {
        let state = lock(&self.state);
        let downloads = state.downloads.iter().map(|listed| {
            let mut download = listed.download.clone();
            if !to_agent || download.state != DownloadState::Finished {
                download.path = None;
            }
            download
        });
        downloads.collect()
    }

    pub(super) fn notice(&self, tab: &str) -> Option<Notice> {
        let mut state = lock(&self.state);
        let at = state.notices.iter().position(|(id, _, _)| id == tab)?;
        let (tab, activity, outcome) = state.notices.remove(at)?;
        Some(Notice::FileActivity {
            tab,
            activity,
            outcome,
        })
    }

    fn publish(events: &Stream, tab: String, activity: FileActivity, outcome: FileOutcome) {
        let mut state = lock(&events.apps.state);
        if state.stream.is_none() {
            return;
        }
        let notice = (tab.clone(), activity, outcome);
        // A page can try again and again: one notice waits for the agent.
        let repeated = matches!(outcome, FileOutcome::NoApp | FileOutcome::Refused)
            && state.notices.contains(&notice);
        if !repeated {
            if state.notices.len() == EVENT_BUFFER {
                state.notices.pop_front();
            }
            state.notices.push_back(notice);
        }
        drop(state);
        events.send(Event::FileActivity {
            tab,
            activity,
            outcome,
        });
    }

    fn attach(
        events: &Arc<Stream>,
        conn: u64,
        grant: Option<String>,
    ) -> Result<Attached, ErrorBody> {
        let broker = &events.apps;
        let mut state = lock(&broker.state);
        let stream = state
            .stream
            .as_ref()
            .ok_or_else(|| err(ErrorCode::UnknownSession, "unknown session"))?;
        let receiver = stream.subscribe();
        let mut open: Vec<_> = (state.pending.iter())
            .filter(|(_, pending)| pending.deadline > Instant::now())
            .collect();
        // Oldest first, as they came.
        open.sort_unstable_by_key(|(id, _)| **id);
        let replay = (open.into_iter())
            .map(|(id, pending)| pending.event(*id))
            .collect();
        state.apps.insert(conn, grant);
        if state.apps.len() == 1 {
            broker.attached.send_replace(AppState::Attached);
        }
        let registration = Arc::new(Registration {
            events: events.clone(),
            conn,
        });
        Ok(Attached {
            registration,
            replay,
            events: receiver,
        })
    }
}

struct Sink {
    events: Arc<Stream>,
    leases: Arc<Leases>,
    epoch: u32,
    context: Arc<()>,
}

impl Sink {
    fn current(&self, state: &State) -> bool {
        state
            .context
            .as_ref()
            .is_some_and(|context| Arc::ptr_eq(context, &self.context))
    }
}

impl AppRequests for Sink {
    fn attached(&self) -> watch::Receiver<AppState> {
        self.events.apps.attached.subscribe()
    }

    fn request(
        &self,
        tab: &TabId,
        origin: String,
        want: AppWant,
        passwords: &[String],
    ) -> Option<AppDecision> {
        self.request_since(self.moment(tab), tab, origin, want, passwords)
    }

    fn moment(&self, tab: &TabId) -> Moment {
        let tab = client_tab(tab.0.clone(), self.epoch);
        // A person takes the tab only after an agent's call in it is over.
        let by_person = self.leases.holder(&tab).is_some();
        let state = lock(&self.events.apps.state);
        let uploads = state.uploads.get(&tab).copied().unwrap_or_default();
        Moment { by_person, uploads }
    }

    fn request_since(
        &self,
        moment: Moment,
        tab: &TabId,
        mut origin: String,
        mut want: AppWant,
        passwords: &[String],
    ) -> Option<AppDecision> {
        let tab = client_tab(tab.0.clone(), self.epoch);
        let activity = want.activity();
        let broker = &self.events.apps;
        let mut state = lock(&broker.state);
        if !self.current(&state) {
            return None;
        }
        // The agent answered the picker itself meanwhile.
        let uploads = state.uploads.get(&tab).copied().unwrap_or_default();
        if activity == FileActivity::FilePicker && uploads != moment.uploads {
            return None;
        }
        let refused = if state.apps.is_empty() {
            Some(FileOutcome::NoApp)
        } else if state.pending.len() >= MAX_PENDING {
            Some(FileOutcome::Refused)
        } else {
            None
        };
        if let Some(outcome) = refused {
            if activity == FileActivity::Download {
                state.list(None, &tab, ended_as(outcome));
            }
            drop(state);
            Broker::publish(&self.events, tab, activity, outcome);
            return None;
        }
        let known = self.events.tab_secrets.known(&tab, passwords);
        hide(known, &mut origin, &mut want);
        if let AppWant::Download { url, filename } = &mut want {
            redact::text(url);
            limit(url, 2048);
            *filename = download_name(filename);
        }
        limit(&mut origin, 1024);
        let request = NEXT_REQUEST.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let deadline = Instant::now() + ANSWER_WITHIN;
        let (answer, receiver) = oneshot::channel();
        let events = Arc::downgrade(&self.events);
        let expired = events.clone();
        // The timer is aborted on every other terminal path.
        let timer = tokio::spawn(async move {
            tokio::time::sleep_until(deadline).await;
            if let Some(events) = expired.upgrade() {
                expire(&events, request);
            }
        })
        .abort_handle();
        let pending = Pending {
            tab,
            origin,
            want,
            by_person: moment.by_person,
            deadline,
            answer,
            timer,
            page_went: false,
        };
        state.send(pending.event(request));
        if activity == FileActivity::Download {
            state.list(Some(request), &pending.tab, DownloadState::Asked);
        }
        state.pending.insert(request, pending);
        Some(AppDecision::new(request, receiver, move || {
            let Some(events) = events.upgrade() else {
                return false;
            };
            let mut state = lock(&events.apps.state);
            let Some(pending) = state.pending.remove(&request) else {
                return false;
            };
            pending.timer.abort();
            state.send(Event::AppRequestEnded {
                request,
                reason: AppRequestEnd::Cancelled,
            });
            state.becomes(
                request,
                match pending.page_went {
                    true => DownloadState::Cancelled,
                    false => DownloadState::Failed,
                },
            );
            true
        }))
    }

    fn page_went(&self, request: u64) {
        if let Some(pending) = lock(&self.events.apps.state).pending.get_mut(&request) {
            pending.page_went = true;
        }
    }

    fn cancel(&self, tab: Option<&TabId>) {
        let mut state = lock(&self.events.apps.state);
        if self.current(&state) {
            let tab = tab.map(|tab| client_tab(tab.0.clone(), self.epoch));
            if let Some(tab) = &tab {
                // Its next page has inputs of its own.
                state.uploads.remove(tab);
            }
            state.cancel(tab.as_deref());
        }
    }

    fn report(
        &self,
        tab: &TabId,
        activity: FileActivity,
        outcome: FileOutcome,
        request: Option<u64>,
    ) {
        let mut state = lock(&self.events.apps.state);
        if !self.current(&state) {
            return;
        }
        if let Some(request) = request.filter(|request| state.saving.remove(request)) {
            let saved = outcome == FileOutcome::Finished;
            state.send(Event::AppDownloadEnded { request, saved });
        }
        let tab = client_tab(tab.0.clone(), self.epoch);
        if activity == FileActivity::Download {
            match request {
                Some(request) => state.becomes(request, ended_as(outcome)),
                None => state.list(None, &tab, ended_as(outcome)),
            }
        }
        drop(state);
        Broker::publish(&self.events, tab, activity, outcome);
    }
}

fn ended_as(outcome: FileOutcome) -> DownloadState {
    match outcome {
        FileOutcome::NoApp => DownloadState::NoApp,
        FileOutcome::Refused => DownloadState::Refused,
        FileOutcome::Timeout => DownloadState::Timeout,
        FileOutcome::Finished => DownloadState::Finished,
        FileOutcome::Failed => DownloadState::Failed,
        FileOutcome::Unknown => DownloadState::Unknown,
    }
}

fn expire(events: &Stream, request: u64) {
    let mut state = lock(&events.apps.state);
    let Some(pending) = state.pending.remove(&request) else {
        return;
    };
    state.send(Event::AppRequestEnded {
        request,
        reason: AppRequestEnd::Timeout,
    });
    state.becomes(request, DownloadState::Timeout);
    drop(state);
    let activity = pending.want.activity();
    drop(pending.answer);
    Broker::publish(events, pending.tab, activity, FileOutcome::Timeout);
}

pub(super) struct Registration {
    events: Arc<Stream>,
    conn: u64,
}

pub(super) struct Attached {
    pub(super) registration: Arc<Registration>,
    replay: VecDeque<Event>,
    events: broadcast::Receiver<Event>,
}

impl Attached {
    pub(super) async fn next(&mut self) -> io::Result<Option<Event>> {
        if let Some(event) = self.replay.pop_front() {
            return Ok(Some(event));
        }
        match self.events.recv().await {
            Ok(event) => Ok(Some(event)),
            Err(broadcast::error::RecvError::Closed) => Ok(None),
            Err(broadcast::error::RecvError::Lagged(_)) => {
                Err(io::Error::other("app fell behind its requests"))
            }
        }
    }
}

impl Drop for Attached {
    fn drop(&mut self) {
        self.registration.detach();
    }
}

impl Registration {
    fn detach(&self) {
        Broker::detach_matching(&self.events, |conn, _| conn == self.conn);
    }

    pub(super) async fn answer(&self, op: Op) -> Outcome {
        let answered = match op {
            Op::AnswerAppRequest {
                request,
                answer,
                share_path,
            } => self.resolve(request, answer, share_path).await,
            Op::DetachApp => {
                self.detach();
                Ok(())
            }
            _ => Err(forbidden(
                "an attached app connection only answers app requests",
            )),
        };
        answered.map_or_else(Outcome::Err, |()| Outcome::Ok(Reply::Done))
    }

    async fn resolve(
        &self,
        request: u64,
        answer: AppAnswer,
        share_path: bool,
    ) -> Result<(), ErrorBody> {
        let broker = &self.events.apps;
        let unknown = || {
            err(
                ErrorCode::UnknownRequest,
                "no open app request with that id",
            )
        };
        let (want, deadline) = {
            let state = lock(&broker.state);
            if !state.apps.contains_key(&self.conn) {
                return Err(unknown());
            }
            state
                .pending
                .get(&request)
                .filter(|p| p.deadline > Instant::now() && !p.answer.is_closed())
                .map(|p| (p.want.clone(), p.deadline))
                .ok_or_else(unknown)?
        };
        let valid = tokio::time::timeout_at(deadline, validate(&want, &answer))
            .await
            .map_err(|_| unknown())?;
        let valid = match (&answer, share_path) {
            (AppAnswer::Save { .. }, _) | (_, false) => valid,
            _ => Err(err(
                ErrorCode::BadRequest,
                "only a saved download has a path to share",
            )),
        };
        let mut state = lock(&broker.state);
        if !state.apps.contains_key(&self.conn)
            || !state
                .pending
                .get(&request)
                .is_some_and(|p| p.deadline > Instant::now() && !p.answer.is_closed())
        {
            return Err(unknown());
        }
        valid?;
        let pending = state
            .pending
            .remove(&request)
            .expect("still open under the lock");
        pending.timer.abort();
        let refused = answer == AppAnswer::Refuse;
        let path = match &answer {
            AppAnswer::Save { path, .. } => Some(path.0.clone()),
            _ => None,
        };
        let delivered = pending.answer.send(answer).is_ok();
        if delivered && path.is_some() {
            state.saving.insert(request);
        }
        if let Some(download) = state.listed(request) {
            download.state = match (delivered, refused) {
                (false, _) => DownloadState::Cancelled,
                (true, true) => DownloadState::Refused,
                (true, false) => DownloadState::Saving,
            };
            download.path = path.filter(|_| share_path);
        }
        let reason = match (delivered, refused) {
            (false, _) => AppRequestEnd::Cancelled,
            (true, true) => AppRequestEnd::Refused,
            (true, false) => AppRequestEnd::Answered,
        };
        state.send(Event::AppRequestEnded { request, reason });
        drop(state);
        if !delivered {
            return Err(unknown());
        }
        if refused {
            Broker::publish(
                &self.events,
                pending.tab,
                want.activity(),
                FileOutcome::Refused,
            );
        }
        Ok(())
    }
}

async fn validate(want: &AppWant, answer: &AppAnswer) -> Result<(), ErrorBody> {
    let bad = |message| err(ErrorCode::BadRequest, message);
    let absolute = |raw: &str| Path::new(raw).is_absolute() && !raw.contains('\0');
    match (want, answer) {
        (_, AppAnswer::Refuse) => Ok(()),
        (AppWant::Download { .. }, AppAnswer::Save { path, .. }) if absolute(&path.0) => Ok(()),
        (AppWant::Download { .. }, AppAnswer::Save { .. }) => {
            Err(bad("the save path must be absolute"))
        }
        (AppWant::Files { multiple }, AppAnswer::Files { paths }) => {
            if paths.is_empty() || (!multiple && paths.len() != 1) {
                return Err(bad("the answer must select files allowed by the input"));
            }
            for path in paths {
                if !absolute(&path.0)
                    || !tokio::fs::metadata(&path.0)
                        .await
                        .is_ok_and(|info| info.is_file())
                {
                    return Err(bad(
                        "each selected path must be an absolute path to a regular file",
                    ));
                }
            }
            Ok(())
        }
        _ => Err(bad("the answer does not match the app request")),
    }
}

fn limit(s: &mut String, length: usize) {
    let mut end = length.min(s.len());
    while !s.is_char_boundary(end) {
        end -= 1;
    }
    s.truncate(end);
}

/// Hides what is `known` of a tab in the texts of a question from its page.
pub(super) fn hide(known: Option<Arc<Redactor>>, origin: &mut String, want: &mut AppWant) {
    if let Some(redactor) = &known {
        redactor.str(origin);
    }
    if let AppWant::Download { url, filename } = want {
        *url = download_url(url);
        if let Some(redactor) = &known {
            redactor.str(url);
        }
        if let Some(redactor) = known.and_then(|known| known.and_file_names()) {
            redactor.str(filename);
        }
    }
}

fn download_url(raw: &str) -> String {
    // Omit inline data and local paths, even when the browser supplied them.
    let Some((scheme, _)) = raw.split_once(':') else {
        return String::new();
    };
    match (scheme, raw.len()) {
        ("http" | "https", 0..=8192) => {}
        ("http" | "https" | "data" | "blob" | "file", _) => return format!("{scheme}:"),
        _ => return String::new(),
    }
    let Ok(mut url) = url::Url::parse(raw) else {
        return String::new();
    };
    let _ = url.set_username("");
    let _ = url.set_password(None);
    url.into()
}

impl Service {
    pub(super) async fn attach_app(
        &self,
        grant: &Granted,
        session: Option<&str>,
        conn: u64,
    ) -> Result<Attached, ErrorBody> {
        let (workspace, grant_id) = match (grant, session) {
            (Grant::Owner, Some(session)) => (self.find_session(session).await?, None),
            (Grant::Workspace(w, access @ (Access::Host | Access::App(_))), session)
                if session.is_none_or(|session| session == w.id) =>
            {
                let id = match access {
                    Access::App(id) => Some(id.clone()),
                    _ => None,
                };
                (w.clone(), id)
            }
            _ => {
                return Err(forbidden(
                    "only an owner naming a session or its host or app grant can attach",
                ));
            }
        };
        let caps = self.caps(&workspace);
        if !caps.contains(&Capability::Downloads) && !caps.contains(&Capability::FilePicker) {
            return Err(err(
                ErrorCode::Unsupported,
                "this engine does not support downloads or file pickers",
            ));
        }
        Broker::attach(&workspace.events, conn, grant_id)
    }
}

pub(super) async fn serve_v3(
    mut attached: Attached,
    reader: &mut BufReader<ReadHalf>,
    ahead: &mut Vec<u8>,
    write: &mut WriteHalf,
) -> io::Result<()> {
    use clast_browser_protocol::ClientMessage;
    loop {
        while ahead.contains(&b'\n') {
            let Some(message) = read_message(reader, ahead, super::MAX_LINE).await? else {
                return Ok(());
            };
            let (id, result) = match message {
                Ok(ClientMessage::Request {
                    id,
                    op,
                    action: None,
                }) => {
                    let answer = attached.registration.answer(op);
                    tokio::pin!(answer);
                    let result = loop {
                        tokio::select! {
                            result = &mut answer => break result,
                            read = reader.read_buf(ahead) => {
                                if read? == 0 || ahead.len() as u64 >= super::MAX_LINE {
                                    return Ok(());
                                }
                            }
                        }
                    };
                    (id, result)
                }
                Ok(ClientMessage::Request { id, .. }) => (
                    id,
                    Outcome::Err(forbidden("an app answer takes no action id")),
                ),
                Err(e) => {
                    if super::reply_malformed_request(write, e).await? {
                        continue;
                    }
                    return Ok(());
                }
                _ => return Ok(()),
            };
            if !super::send_watching(
                write,
                reader,
                ahead,
                &ServerMessage::Response {
                    id,
                    result,
                    notice: None,
                    identity: None,
                    close_reason: None,
                },
            )
            .await?
            {
                return Ok(());
            }
        }
        if ahead.len() as u64 >= super::MAX_LINE {
            return super::reject(write, ErrorCode::BadRequest, "app request is too long").await;
        }
        tokio::select! {
            event = attached.next() => {
                let Some(event) = event? else { return Ok(()) };
                if !super::send_watching(write, reader, ahead, &ServerMessage::Event { event }).await? {
                    return Ok(());
                }
            }
            read = reader.read_buf(ahead) => {
                if read? == 0 {
                    return Ok(());
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn revoking_an_app_leaves_requests_for_others_and_the_last_revocation_reports_refused() {
        let events = Stream::new();
        let sink = Broker::bind(&events, &Default::default(), 0);
        let first = Broker::attach(&events, 1, Some("first".into())).unwrap();
        let mut second = Broker::attach(&events, 2, Some("second".into())).unwrap();
        let tab = TabId("t1".into());
        let want = AppWant::Files { multiple: false };
        let mut answer = sink
            .request(&tab, "null".into(), want.clone(), &[])
            .unwrap();
        let Event::AppRequested { request, .. } = second.next().await.unwrap().unwrap() else {
            panic!("missing app request");
        };
        Broker::revoke(&events, "first");
        let error = first
            .registration
            .resolve(request, AppAnswer::Refuse, false)
            .await
            .unwrap_err();
        assert_eq!(error.code, ErrorCode::UnknownRequest);
        second
            .registration
            .resolve(request, AppAnswer::Refuse, false)
            .await
            .unwrap();
        assert_eq!(answer.wait().await, Some(AppAnswer::Refuse));
        assert!(!answer.withdraw(), "an answered request ended again");
        events.apps.notice("t1").unwrap();

        assert_eq!(
            second.next().await.unwrap(),
            Some(Event::AppRequestEnded {
                request,
                reason: AppRequestEnd::Refused,
            })
        );
        let mut answer = sink.request(&tab, "null".into(), want, &[]).unwrap();
        let Event::AppRequested { request, .. } = second.next().await.unwrap().unwrap() else {
            panic!("missing app request");
        };
        Broker::revoke(&events, "second");
        assert_eq!(
            second.next().await.unwrap(),
            Some(Event::AppRequestEnded {
                request,
                reason: AppRequestEnd::Cancelled,
            })
        );
        assert!(answer.wait().await.is_none());
        assert!(matches!(
            events.apps.notice("t1"),
            Some(Notice::FileActivity {
                activity: FileActivity::FilePicker,
                outcome: FileOutcome::Refused,
                ..
            })
        ));
        // Dropping a registration removed by revoke must not publish twice.
        drop(first);
        drop(second);
        assert!(events.apps.notice("t1").is_none());
    }

    fn download() -> AppWant {
        AppWant::Download {
            url: "https://one.test/a".into(),
            filename: "a".into(),
        }
    }

    fn save() -> AppAnswer {
        let path = std::env::temp_dir().join("a").display().to_string();
        AppAnswer::Save {
            path: clast_browser_protocol::SecretValue(path),
            replace: false,
        }
    }

    #[tokio::test]
    async fn an_approved_download_ends_once_also_with_its_browser() {
        let events = Stream::new();
        let tab = TabId("t1".into());
        for finishes in [true, false] {
            let sink = Broker::bind(&events, &Default::default(), 0);
            let mut app = Broker::attach(&events, 1, None).unwrap();
            let answer = sink.request(&tab, "null".into(), download(), &[]).unwrap();
            let request = answer.request();
            app.registration
                .resolve(request, save(), false)
                .await
                .unwrap();
            let done = || {
                let (kind, outcome) = (FileActivity::Download, FileOutcome::Finished);
                sink.report(&tab, kind, outcome, Some(request));
            };
            if finishes {
                done();
            }
            events.apps.context_ended();
            // Too late, and no second word.
            done();
            lock(&events.apps.state).stream = None;
            let mut heard = Vec::new();
            while let Some(event) = app.next().await.unwrap() {
                heard.push(event);
            }
            let reason = AppRequestEnd::Answered;
            assert!(matches!(heard.remove(0), Event::AppRequested { .. }));
            assert_eq!(
                heard,
                [
                    Event::AppRequestEnded { request, reason },
                    Event::AppDownloadEnded {
                        request,
                        saved: finishes
                    },
                ]
            );
            lock(&events.apps.state).stream = Some(broadcast::channel(EVENT_BUFFER).0);
        }
    }

    /// The path is shown only of a file that is there, and only when its app
    /// shares it.
    #[tokio::test]
    async fn the_downloads_of_a_workspace_say_what_became_of_each() {
        let events = Stream::new();
        let sink = Broker::bind(&events, &Default::default(), 0);
        let app = Broker::attach(&events, 1, None).unwrap();
        let tab = TabId("t1".into());
        let ask = || sink.request(&tab, "null".into(), download(), &[]).unwrap();
        let last = || {
            let last = events.apps.downloads(true).pop().unwrap();
            (last.state, last.path)
        };
        let report = |outcome, request| {
            sink.report(&tab, FileActivity::Download, outcome, request);
        };
        let AppAnswer::Save { path, .. } = save() else {
            unreachable!()
        };
        for shares in [true, false] {
            let answer = ask();
            let request = answer.request();
            assert_eq!(last(), (DownloadState::Asked, None));
            let resolved = app.registration.resolve(request, save(), shares).await;
            resolved.unwrap();
            assert_eq!(last(), (DownloadState::Saving, None));
            report(FileOutcome::Finished, Some(request));
            let shown = shares.then(|| path.0.clone());
            assert_eq!(last(), (DownloadState::Finished, shown));
        }
        // It can end with its browser.
        let answer = ask();
        let resolved = app.registration.resolve(answer.request(), save(), true);
        resolved.await.unwrap();
        events.apps.context_ended();
        assert_eq!(last(), (DownloadState::Failed, None));

        let sink = Broker::bind(&events, &Default::default(), 0);
        let ask = || sink.request(&tab, "null".into(), download(), &[]).unwrap();
        // Only a save has a path.
        let refuses = ask();
        let refuse = |shares| {
            let request = refuses.request();
            app.registration.resolve(request, AppAnswer::Refuse, shares)
        };
        let bad = refuse(true).await.unwrap_err();
        assert_eq!(bad.code, ErrorCode::BadRequest);
        refuse(false).await.unwrap();
        assert_eq!(last(), (DownloadState::Refused, None));
        let expires = ask();
        expire(&events, expires.request());
        assert_eq!(last(), (DownloadState::Timeout, None));
        // The first word on one that ends by itself is the last.
        let mut broken = ask();
        assert!(broken.withdraw());
        assert_eq!(last(), (DownloadState::Failed, None));
        let mut left = ask();
        sink.page_went(left.request());
        assert!(left.withdraw());
        assert_eq!(last(), (DownloadState::Cancelled, None));
        let _open = ask();
        drop(app);
        assert_eq!(last(), (DownloadState::Refused, None));
        let refused = sink.request(&tab, "null".into(), download(), &[]);
        assert!(refused.is_none());
        assert_eq!(last(), (DownloadState::NoApp, None));

        // The latest stay.
        for _ in 0..EVENT_BUFFER {
            sink.request(&tab, "null".into(), download(), &[]);
        }
        let ids: Vec<u64> = events.apps.downloads(true).iter().map(|d| d.id).collect();
        let first = 10;
        let latest: Vec<u64> = (first..first + EVENT_BUFFER as u64).collect();
        assert_eq!(ids, latest);
    }

    #[tokio::test]
    async fn a_request_stands_as_the_tab_did_when_its_page_asked() {
        let events = Stream::new();
        let leases = Arc::<Leases>::default();
        let sink = Broker::bind(&events, &leases, 0);
        let mut app = Broker::attach(&events, 1, None).unwrap();
        let tab = TabId("t1".into());
        let ask = |moment| {
            let want = AppWant::Files { multiple: false };
            sink.request_since(moment, &tab, "null".into(), want, &[])
        };
        // An agent's click, and the person takes the tab right after it.
        let agents = sink.moment(&tab);
        leases.take(7, "t1", || ()).unwrap();
        let persons = sink.moment(&tab);
        for (moment, expected) in [(agents, false), (persons, true)] {
            let _open = ask(moment).unwrap();
            let event = app.next().await.unwrap().unwrap();
            assert!(
                matches!(event, Event::AppRequested { by_person: Some(said), .. }
                    if said == expected)
            );
            drop(_open);
            app.next().await.unwrap();
        }
        // The agent's upload came first: nobody is asked or told.
        events.apps.uploaded("t1");
        assert!(ask(persons).is_none());
        assert!(events.apps.notice("t1").is_none());
        assert!(ask(sink.moment(&tab)).is_some());
    }

    #[tokio::test]
    async fn an_app_that_stopped_answering_leaves_requests_to_another_and_hears_of_its_download() {
        let events = Stream::new();
        let sink = Broker::bind(&events, &Default::default(), 0);
        let mut first = Broker::attach(&events, 1, None).unwrap();
        let second = Broker::attach(&events, 2, None).unwrap();
        let tab = TabId("t1".into());
        let saving = sink.request(&tab, "null".into(), download(), &[]).unwrap();
        let request = saving.request();
        first
            .registration
            .resolve(request, save(), false)
            .await
            .unwrap();
        let mut waits = sink.request(&tab, "null".into(), download(), &[]).unwrap();

        assert!(matches!(
            first.registration.answer(Op::DetachApp).await,
            Outcome::Ok(Reply::Done)
        ));
        let late = first
            .registration
            .resolve(waits.request(), save(), false)
            .await;
        assert_eq!(late.unwrap_err().code, ErrorCode::UnknownRequest);
        let refuse = AppAnswer::Refuse;
        let answered = second
            .registration
            .resolve(waits.request(), refuse, false)
            .await;
        answered.unwrap();
        assert_eq!(waits.wait().await, Some(AppAnswer::Refuse));

        // The last one leaves: what is open now gets a no.
        let mut open = sink.request(&tab, "null".into(), download(), &[]).unwrap();
        second.registration.answer(Op::DetachApp).await;
        assert!(open.wait().await.is_none());
        assert!(sink.request(&tab, "null".into(), download(), &[]).is_none());
        let (kind, outcome) = (FileActivity::Download, FileOutcome::Finished);
        sink.report(&tab, kind, outcome, Some(request));
        loop {
            let event = first.next().await.unwrap().expect("the stream goes on");
            if let Event::AppDownloadEnded { request: of, saved } = event {
                assert_eq!((of, saved), (request, true));
                break;
            }
        }
    }

    #[tokio::test]
    async fn a_page_that_keeps_trying_leaves_the_agent_one_notice() {
        let events = Stream::new();
        let sink = Broker::bind(&events, &Default::default(), 0);
        let tab = TabId("t1".into());
        for _ in 0..3 {
            let want = AppWant::Files { multiple: false };
            assert!(sink.request(&tab, "null".into(), want, &[]).is_none());
        }
        assert!(events.apps.notice("t1").is_some());
        assert!(events.apps.notice("t1").is_none());
        for _ in 0..2 {
            sink.report(&tab, FileActivity::Download, FileOutcome::Finished, None);
        }
        assert!(events.apps.notice("t1").is_some());
        assert!(events.apps.notice("t1").is_some());
    }

    #[tokio::test(start_paused = true)]
    async fn capacity_and_deadline_refuse_without_blocking_the_engine() {
        let events = Stream::new();
        let sink = Broker::bind(&events, &Default::default(), 0);
        let mut attached = Broker::attach(&events, 1, None).unwrap();
        let tab = TabId("t1".into());
        let mut decisions = Vec::new();
        for _ in 0..MAX_PENDING {
            decisions.push(
                sink.request(&tab, "null".into(), AppWant::Files { multiple: false }, &[])
                    .unwrap(),
            );
        }
        assert!(
            sink.request(&tab, "null".into(), AppWant::Files { multiple: false }, &[])
                .is_none()
        );
        assert!(matches!(
            events.apps.notice("t1"),
            Some(Notice::FileActivity {
                outcome: FileOutcome::Refused,
                ..
            })
        ));
        let Event::AppRequested {
            request,
            expires_in_ms,
            ..
        } = attached.next().await.unwrap().unwrap()
        else {
            panic!("missing app request");
        };
        assert_eq!(expires_in_ms, 120_000);
        tokio::time::advance(ANSWER_WITHIN).await;
        assert!(decisions.remove(0).wait().await.is_none());
        let late = attached
            .registration
            .resolve(request, AppAnswer::Refuse, false)
            .await
            .unwrap_err();
        assert_eq!(late.code, ErrorCode::UnknownRequest);
        assert!(matches!(
            events.apps.notice("t1"),
            Some(Notice::FileActivity {
                outcome: FileOutcome::Timeout,
                ..
            })
        ));
        assert!(
            sink.request(&tab, "null".into(), AppWant::Files { multiple: false }, &[])
                .is_some()
        );
    }

    #[tokio::test]
    async fn a_replaced_context_cannot_cancel_its_successors_requests() {
        let events = Stream::new();
        let old = Broker::bind(&events, &Default::default(), 0);
        let sink = Broker::bind(&events, &Default::default(), 0);
        let mut app = Broker::attach(&events, 1, None).unwrap();
        let tab = TabId("t1".into());
        let mut answer = sink
            .request(&tab, "null".into(), AppWant::Files { multiple: false }, &[])
            .unwrap();
        old.cancel(None);
        let Event::AppRequested { request, .. } = app.next().await.unwrap().unwrap() else {
            panic!("missing app request");
        };
        app.registration
            .resolve(request, AppAnswer::Refuse, false)
            .await
            .unwrap();
        assert_eq!(answer.wait().await, Some(AppAnswer::Refuse));
    }
}
