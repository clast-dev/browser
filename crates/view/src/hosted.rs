use std::collections::{
    HashMap, HashSet, VecDeque,
    hash_map::{Entry, RandomState},
};
use std::future::Future;
use std::hash::BuildHasher;
use std::path::PathBuf;
use std::sync::{Arc, Mutex, OnceLock, Weak};
use std::task::Poll;
use std::time::Duration;

use base64::{Engine as _, engine::general_purpose::STANDARD};
use clast_browser_engine::passwords::Passwords;
use clast_browser_engine::shown::hide_shown;
use clast_browser_engine::{
    Capability, ConsoleMessage, Context, Cookie, CookieKey, DOWNLOAD_STARTED, EngineError, HeldKey,
    InspectOptions, InspectTarget, LoginField as EngineField, MarkerPlacement,
    NetworkRequest as Request, SameSite, TabEvent, TabEventKind, TabId, TabInfo, Viewport,
};
use clast_browser_engine_webkit::{
    LoadPhase, LoadStatus, Mouse, RECORDS_KEPT, StoreId, TabMetadata, UploadMeta, WebKitContext,
    copy_cookies, delete_cookies,
};
use clast_browser_sdk::host::{
    HostCall, HostCalls, HostElementShot, HostEvent, HostHeld, HostOp, HostResult, HostSender,
    HostTrafficPoint, LoginField, MarkerTarget, MouseEvent, SiteCookieKey, ViewState,
};
use clast_browser_sdk::settings::{File, Key};
use clast_browser_sdk::{
    Area, Bounds, CookieSameSite, ErrorBody, Initiator, LoadState, SiteCookie, Tab, Target,
};
use tokio::sync::{Mutex as AsyncMutex, Notify, broadcast, mpsc, oneshot};
use tokio::task::JoinSet;

use crate::actions::ActionLog;
use crate::cursor::{AgentCursor, Mark, Pointer};
use crate::personal::files::Desk;
use crate::relay::{self, Relay, Sending};
use crate::wire::{
    self, console_message, engine_markers, engine_traffic_point, error_body, host_dialog,
    network_request, publish, request_details, traffic_point,
};
use crate::{Error, Result, ViewEvent, ViewNavigation, engine_error};

pub(super) struct SleepRequest {
    pub(super) tab: String,
    pub(super) eligible: Option<SleepGuard>,
    pub(super) reply: oneshot::Sender<Result<Option<Arc<[u8]>>>>,
}

pub(super) type SleepGuard = Box<dyn FnOnce(&str) -> bool + Send>;

pub(super) struct NavigateRequest {
    pub(super) tab: String,
    pub(super) action: ViewNavigation,
    pub(super) reply: oneshot::Sender<Result<()>>,
}

pub(super) enum ViewWork {
    Call(HostCall),
    Sleep(SleepRequest),
    Navigate(NavigateRequest),
}

impl ViewWork {
    fn tab(&self) -> &str {
        match self {
            Self::Call(call) => &call.tab,
            Self::Sleep(request) => &request.tab,
            Self::Navigate(request) => &request.tab,
        }
    }
}

#[derive(Default)]
struct TabQueue {
    pending: VecDeque<ViewWork>,
    /// Stop and its traffic point can run while a load is held.
    during_load: Option<mpsc::UnboundedSender<HostCall>>,
    /// The tab's close ends a load or open under way ([`Close`]).
    close: Option<oneshot::Sender<HostCall>>,
}

impl TabQueue {
    fn push(&mut self, work: ViewWork) {
        let work = match work {
            ViewWork::Call(call)
                if matches!(call.call, HostOp::CloseTab)
                    && !call.expired()
                    && !self.pending.iter().any(opens) =>
            {
                if let Some(close) = self.close.take() {
                    match close.send(call) {
                        Ok(()) => return,
                        Err(call) => ViewWork::Call(call),
                    }
                } else {
                    ViewWork::Call(call)
                }
            }
            ViewWork::Call(call) if matches!(call.call, HostOp::Stop | HostOp::TrafficPoint) => {
                if let Some(during_load) = &self.during_load {
                    match during_load.send(call) {
                        Ok(()) => return,
                        Err(error) => ViewWork::Call(error.0),
                    }
                } else {
                    ViewWork::Call(call)
                }
            }
            work => work,
        };
        self.pending.push_back(work);
    }

    /// Takes out the close that waits, for the load or open that starts now.
    /// One behind an open is for the view that the open makes.
    fn waiting_close(&mut self) -> Option<HostCall> {
        let closes = |work: &ViewWork| match work {
            ViewWork::Call(call) => matches!(call.call, HostOp::CloseTab) && !call.expired(),
            _ => false,
        };
        let mut waiting = self.pending.iter();
        let at = waiting.position(|work| closes(work) || opens(work))?;
        if opens(&self.pending[at]) {
            return None;
        }
        match self.pending.remove(at)? {
            ViewWork::Call(call) => Some(call),
            _ => None,
        }
    }
}

fn opens(work: &ViewWork) -> bool {
    matches!(work, ViewWork::Call(call) if matches!(call.call, HostOp::OpenTab { .. }))
}

/// The close of a tab, for a call that can take as long as a page loads. It
/// ends that call: a server that never answers would hold it up otherwise.
#[derive(Default)]
struct Close {
    comes: Option<oneshot::Receiver<HostCall>>,
    /// The close that ended the call, still to be answered.
    came: Option<HostCall>,
}

impl Close {
    /// Runs `load` until the close comes.
    async fn ends<T>(
        &mut self,
        load: impl Future<Output = clast_browser_engine::Result<T>>,
    ) -> clast_browser_engine::Result<T> {
        tokio::select! {
            biased;
            () = self.comes() => Err(EngineError::NavigationFailed("load stopped".into())),
            loaded = load => loaded,
        }
    }

    async fn comes(&mut self) {
        if let Some(comes) = &mut self.comes {
            let call = comes.await;
            self.comes = None;
            if let Ok(call) = call {
                self.came = Some(call);
                return;
            }
        }
        std::future::pending().await
    }

    /// The close that nothing answered yet. None can come after this.
    fn unanswered(mut self) -> Option<HostCall> {
        let comes = self.comes.as_mut();
        self.came.take().or_else(|| {
            let comes = comes?;
            comes.close();
            comes.try_recv().ok()
        })
    }
}

pub(super) struct HostedViews {
    pub(super) context: WebKitContext,
    tabs: Mutex<HashMap<String, HostedTab>>,
    events: broadcast::Sender<ViewEvent>,
    delivery: AsyncMutex<Delivery>,
    /// Tabs whose open dialog the service has heard of, so each dialog is
    /// reported once whether its event or the open that found it comes first.
    dialogs: Mutex<HashSet<String>>,
    /// Tabs on which the app started a navigation ([`ViewNavigation`]) that
    /// has not committed yet, with the native revision before it: the first
    /// commit past it is the person's.
    person_navigations: Mutex<HashMap<String, Option<u64>>>,
    /// Woken whenever the app mounts a view, for `select_tab`.
    pub(super) mounted: Notify,
    /// Where the agents' pointer is, for the app's overlay.
    pub(super) cursor: AgentCursor,
    /// The agents' recent actions per tab, for the app's action log.
    pub(super) actions: ActionLog,
    state_dir: Option<PathBuf>,
    /// The workspace's own store, for a site sign-in's cookies.
    own_store: Option<StoreId>,
    /// Random per host, in the ids of the tabs its pages open.
    popup_prefix: u32,
    /// Asks the app about downloads and file pickers, under the context's
    /// number there. Its tabs are the engine's pages.
    files: OnceLock<(Arc<Desk>, u64)>,
    /// Asks the apps of the workspace instead, through the service.
    relay: OnceLock<(Arc<Relay>, Sending)>,
}

/// How long a page that asks for a file may take to become a service tab: a
/// new one can ask as soon as it has loaded.
pub(super) const EARLY_FILE_WAIT: Duration = Duration::from_secs(5);

/// How long `select_tab` waits for the app to mount the tab's view.
const SELECT_WAIT: Duration = Duration::from_secs(5);
/// Bound the extra WebKit round trip even if the page is busy.
const CURSOR_LOOKUP_WAIT: Duration = Duration::from_millis(75);

/// How many refused popups wait for their page to become a tab: of one page,
/// and of all. Past the second, those of pages that never became one go.
const REFUSED_OF_A_PAGE: usize = 8;
const REFUSED_WAITING: usize = 64 * REFUSED_OF_A_PAGE;

struct Delivery {
    updates: broadcast::Receiver<(TabId, TabMetadata)>,
    picks: broadcast::Receiver<TabEvent>,
    /// The pages that were refused a popup before they were a tab of the
    /// service, one entry for each, the oldest first: a page can try while
    /// its first load still runs.
    refused: VecDeque<TabId>,
}

#[derive(Clone)]
struct HostedTab {
    page: Option<TabId>,
    /// An explicit size belongs to the service tab across native view sleep.
    viewport: Option<Viewport>,
    still: Option<Arc<[u8]>>,
    /// What the tab logged in views that went to sleep.
    logged: Arc<[ConsoleMessage]>,
    /// What its password fields held in them, which the next view hides too.
    passwords: Arc<Passwords>,
    /// The requests it made in them.
    requested: Arc<[Request]>,
    /// Sleeping retires the native view's cursor.
    asleep_log: u32,
    info: TabInfo,
    load: LoadStatus,
    sequence: u64,
    /// Offset from this view's native revision to the host's tab revision.
    base: u64,
}

impl HostedTab {
    fn asleep_point(&self) -> HostTrafficPoint {
        HostTrafficPoint {
            log: self.asleep_log,
            documents: self.info.revision,
            requests: 0,
            messages: 0,
        }
    }

    /// This tab as its native view's `metadata` describes it.
    fn with(&self, metadata: TabMetadata) -> Self {
        let TabMetadata {
            sequence,
            mut info,
            load,
        } = metadata;
        info.revision += self.base;
        Self {
            info,
            load,
            sequence,
            ..self.clone()
        }
    }

    async fn set_markers<'a, F>(
        &'a self,
        call: &HostCall,
        markers: &[MarkerTarget],
        place: impl FnOnce(&'a TabId, Option<u64>, Vec<clast_browser_engine::MarkerTarget>) -> F,
    ) -> clast_browser_engine::Result<HostResult>
    where
        F: Future<Output = clast_browser_engine::Result<MarkerPlacement>>,
    {
        let Some(page) = &self.page else {
            return if markers.is_empty() {
                Ok(HostResult::Markers {
                    drawn: Vec::new(),
                    hidden: Vec::new(),
                })
            } else {
                Err(EngineError::HostUnavailable(
                    "view went to sleep before the call ran".into(),
                ))
            };
        };
        if call.expired() {
            return Err(EngineError::HostUnavailable(
                "the call expired before it ran".into(),
            ));
        }
        let revision = call
            .revision
            .map(|revision| {
                revision
                    .checked_sub(self.base)
                    .ok_or_else(|| EngineError::StaleRevision("the page changed".into()))
            })
            .transpose()?;
        let markers = engine_markers(markers);
        let MarkerPlacement { drawn, hidden } = place(page, revision, markers).await?;
        Ok(HostResult::Markers { drawn, hidden })
    }
}

/// What a tab recorded in `earlier` views and has `now`, as much as one
/// view keeps.
fn newest<T: Clone>(earlier: &[T], now: Vec<T>) -> Vec<T> {
    let dropped = (earlier.len() + now.len()).saturating_sub(RECORDS_KEPT);
    let all = earlier.iter().cloned().chain(now);
    all.skip(dropped).collect()
}

struct Answer {
    state: Option<HostedTab>,
    outcome: HostResult,
    revision: u64,
}

impl Answer {
    fn live(tab: HostedTab, outcome: HostResult) -> Self {
        Self {
            revision: tab.info.revision,
            state: Some(tab),
            outcome,
        }
    }

    fn after_page_call(
        tab: &HostedTab,
        outcome: HostResult,
        captured: Option<u64>,
        metadata: clast_browser_engine::Result<TabMetadata>,
    ) -> clast_browser_engine::Result<Self> {
        let state = match metadata {
            // Navigation and input already succeeded. Refresh metadata on a
            // later call if this lookup failed.
            Err(_) if matches!(outcome, HostResult::Done) => {
                return Ok(Self::live(tab.clone(), outcome));
            }
            result => tab.with(result?),
        };
        Ok(Self {
            revision: captured.map_or(state.info.revision, |revision| revision + tab.base),
            state: Some(state),
            outcome,
        })
    }
}

impl HostedViews {
    pub(super) fn new(
        context: WebKitContext,
        events: broadcast::Sender<ViewEvent>,
        state_dir: Option<PathBuf>,
        own_store: Option<StoreId>,
    ) -> Self {
        let delivery = AsyncMutex::new(Delivery {
            updates: context.tab_updates(),
            picks: context
                .events()
                .expect("WebKit always provides a picker stream"),
            refused: VecDeque::new(),
        });
        Self {
            context,
            tabs: Mutex::default(),
            events,
            delivery,
            dialogs: Mutex::default(),
            person_navigations: Mutex::default(),
            mounted: Notify::new(),
            cursor: AgentCursor::new(),
            actions: ActionLog::default(),
            state_dir,
            own_store,
            popup_prefix: RandomState::new().hash_one(0) as u32,
            files: OnceLock::new(),
            relay: OnceLock::new(),
        }
    }

    pub(super) fn ask_about_files(&self, desk: &Arc<Desk>) {
        let (sink, number) = desk.sink();
        if self.files.set((desk.clone(), number)).is_ok() {
            self.context.set_app_requests(sink);
        }
    }

    /// Has the workspace's apps answer the files of the tabs.
    pub(super) fn relay_files(self: &Arc<Self>, sender: &HostSender) {
        let (relay, asked) = Relay::new();
        (self.context).set_app_requests(Arc::new(relay::Sink(relay.clone())));
        let send = relay::send(asked, relay.clone(), Arc::downgrade(self), sender.clone());
        let sending = Sending(tokio::spawn(send).abort_handle());
        let _ = self.relay.set((relay, sending));
    }

    /// The service tab of `page`, once it is one.
    pub(super) async fn named(
        views: &Weak<Self>,
        page: &TabId,
        within: Duration,
    ) -> Option<String> {
        let named = async {
            loop {
                let tab = views.upgrade()?.service_tab(page);
                if tab.is_some() {
                    return tab;
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        };
        let named = tokio::time::timeout(within, named).await;
        named.ok().flatten()
    }

    /// Answers a call about the files of the tabs, which waits for no tab.
    async fn answer_files(
        &self,
        call: HostCall,
        sender: &HostSender,
    ) -> clast_browser_sdk::Result<()> {
        let outcome = match (self.relay.get(), call.call) {
            (Some((relay, _)), HostOp::AppsAttached { attached }) => {
                relay.set_attached(attached);
                Ok(HostResult::Done)
            }
            (Some((relay, _)), HostOp::AnswerAppRequest { request, answer }) => {
                relay.answer(request, answer);
                Ok(HostResult::Done)
            }
            _ => Err(error_body(EngineError::Unsupported(Capability::Downloads))),
        };
        sender.reply(call.id, 0, outcome).await
    }

    /// Answers [`HostOp::HideHeld`].
    async fn answer_hidden(
        &self,
        call: HostCall,
        sender: &HostSender,
    ) -> clast_browser_sdk::Result<()> {
        let outcome = self.hidden(&call).await.map_err(error_body);
        sender.reply(call.id, 0, outcome).await
    }

    async fn hidden(&self, call: &HostCall) -> clast_browser_engine::Result<HostResult> {
        let HostOp::HideHeld { texts } = &call.call else {
            unreachable!("only calls that hide come here");
        };
        // A tab that is still opening has held nothing. The call must not say
        // that it is unknown, which would close it.
        let tab = self.tab(&call.tab);
        let page = tab.as_ref().and_then(|tab| tab.page.as_ref());
        let awake = match page {
            Some(page) => self.context.hidden_by_app(page, texts).await,
            None => Ok(None),
        };
        let gone = |_| EngineError::HostUnavailable("the view closed meanwhile".into());
        let hidden = awake.map_err(gone)?.unwrap_or_else(|| {
            let held = tab.map(|tab| tab.passwords.values()).unwrap_or_default();
            texts.iter().map(|text| hide_shown(text, &held)).collect()
        });
        Ok(HostResult::Hidden { texts: hidden })
    }

    fn page_closed(&self, page: &TabId) {
        if let Some((desk, number)) = self.files.get() {
            desk.closed(*number, page);
        }
        if let Some((relay, _)) = self.relay.get() {
            relay.closed(page);
        }
    }

    /// Sends what a page of `tab` asks, unless it is over: after the commit of
    /// its document, and before that of the next one.
    pub(super) async fn send_question(
        &self,
        tab: &str,
        event: HostEvent,
        sender: &HostSender,
        open: impl Fn() -> bool,
    ) -> clast_browser_sdk::Result<()> {
        let mut delivery = self.delivery.lock().await;
        self.drain_updates(&mut delivery.updates, sender).await?;
        match open() {
            true => sender.event(tab, event).await,
            false => Ok(()),
        }
    }

    /// The tab of `page` closed without the service asking for it.
    async fn page_gone(
        &self,
        tab: String,
        page: &TabId,
        sender: &HostSender,
    ) -> clast_browser_sdk::Result<()> {
        self.page_closed(page);
        self.forget(&tab);
        sender.event(&tab, HostEvent::Closed).await
    }

    fn forget(&self, tab: &str) {
        self.tabs.lock().unwrap().remove(tab);
        self.dialogs.lock().unwrap().remove(tab);
        self.cursor.clear(tab);
        self.actions.forget(tab);
    }

    /// Asks the app to show the tab and waits until its view is in a
    /// window. Only the app decides: it may be showing the person
    /// something it keeps, so no answer in time is `ViewNotMounted`.
    async fn select(
        &self,
        tab: &str,
        page: &TabId,
        call: &HostCall,
    ) -> clast_browser_engine::Result<()> {
        // The call may have waited in the tab's queue since it arrived.
        let left = Duration::from_millis(call.remaining_ms).saturating_sub(call.received.elapsed());
        let wait = SELECT_WAIT.min(left);
        let until = std::time::Instant::now() + wait;
        let mounted = async {
            let mut asked = false;
            loop {
                let notified = self.mounted.notified();
                tokio::pin!(notified);
                notified.as_mut().enable();
                if self.context.in_window(page).await? {
                    return Ok(());
                }
                if !asked {
                    // No app listening leaves the wait to time out.
                    let _ = self
                        .events
                        .send(ViewEvent::Select(Tab(tab.to_owned()), until));
                    asked = true;
                }
                notified.await;
            }
        };
        tokio::time::timeout(wait, mounted)
            .await
            .unwrap_or_else(|_| Err(EngineError::ViewNotMounted(tab.to_owned())))
    }

    pub(super) fn page(&self, tab: &str) -> Result<TabId> {
        self.tab(tab)
            .and_then(|tab| tab.page)
            .ok_or_else(|| Error::NoView(tab.to_owned()))
    }

    /// The service tab whose live native view is `page`.
    pub(super) fn service_tab(&self, page: &TabId) -> Option<String> {
        self.tabs
            .lock()
            .unwrap()
            .iter()
            .find_map(|(id, tab)| (tab.page.as_ref() == Some(page)).then(|| id.clone()))
    }

    pub(super) fn last_look(&self, tab: &str) -> Option<Arc<[u8]>> {
        self.tabs.lock().unwrap().get(tab)?.still.clone()
    }

    fn tab(&self, id: &str) -> Option<HostedTab> {
        self.tabs.lock().unwrap().get(id).cloned()
    }

    /// The tabs that have a live native view.
    pub(super) fn with_views(&self) -> Vec<String> {
        let tabs = self.tabs.lock().unwrap();
        tabs.iter()
            .filter(|(_, tab)| tab.page.is_some())
            .map(|(id, _)| id.clone())
            .collect()
    }

    /// Answers a cookie call while the service still waits for it. False
    /// after a delete that was not done: the views must go, or their pages
    /// would keep using a sign-in that ended. The lost connection is the
    /// service's answer then.
    async fn answer_cookies(
        &self,
        call: &HostCall,
        sender: &HostSender,
    ) -> clast_browser_sdk::Result<bool> {
        let timed_out = || Err(EngineError::Timeout("change cookies".into()));
        let outcome = if call.expired() {
            timed_out()
        } else {
            // Short of the deadline, so the views are gone when it passes.
            tokio::time::timeout(call.left().mul_f32(0.9), self.change_cookies(&call.call))
                .await
                .unwrap_or_else(|_| timed_out())
        };
        if outcome.is_err() && matches!(call.call, HostOp::DeleteCookies { .. }) {
            return Ok(false);
        }
        sender
            .reply(call.id, 0, outcome.map_err(error_body))
            .await?;
        Ok(true)
    }

    /// Runs a [`HostOp::CopyCookies`] or [`HostOp::DeleteCookies`] on the
    /// workspace's own store.
    async fn change_cookies(&self, op: &HostOp) -> clast_browser_engine::Result<HostResult> {
        let store = self
            .own_store
            .ok_or(EngineError::Unsupported(Capability::SiteCookies))?;
        match op {
            HostOp::CopyCookies { cookies } => {
                let cookies: Vec<Cookie> = cookies.iter().map(engine_cookie).collect();
                let copy = copy_cookies(store, &cookies).await?;
                let copied = copy.copied.iter().map(|key| SiteCookieKey {
                    name: key.name.clone(),
                    domain: key.cookie_domain(),
                    path: key.path.clone(),
                });
                Ok(HostResult::CookiesCopied {
                    copied: copied.collect(),
                    refused: copy.refused,
                })
            }
            HostOp::DeleteCookies { keys } => {
                let keys: Vec<CookieKey> = keys
                    .iter()
                    .map(|key| CookieKey::new(&key.name, &key.domain, &key.path))
                    .collect();
                delete_cookies(store, &keys).await?;
                Ok(HostResult::Done)
            }
            _ => unreachable!("only cookie calls come here"),
        }
    }

    pub(super) async fn serve(
        self: Arc<Self>,
        mut calls: HostCalls,
        sender: HostSender,
        mut local: mpsc::Receiver<ViewWork>,
    ) -> clast_browser_sdk::Result<()> {
        let mut running = JoinSet::new();
        let mut hiding = JoinSet::new();
        // A queue exists only while its tab has work in flight. Local
        // navigation, sleep and forwarded calls share the same view.
        let mut queues = HashMap::<String, TabQueue>::new();
        // These subscriptions only wake the loop. The shared cursors let
        // calls drain updates and pick results before changing a tab.
        let (mut update_ready, mut pick_ready) = {
            let delivery = self.delivery.lock().await;
            (delivery.updates.resubscribe(), delivery.picks.resubscribe())
        };
        self.flush_events(&sender).await?;
        loop {
            let work = tokio::select! {
                call = calls.next_call() => {
                    let Some(call) = call? else { return Ok(()) };
                    // Finished before any later call starts: the service
                    // deletes a revoked sign-in ahead of the tabs it reopens.
                    if matches!(call.call, HostOp::CopyCookies { .. } | HostOp::DeleteCookies { .. }) {
                        if !self.answer_cookies(&call, &sender).await? {
                            return Ok(());
                        }
                        continue;
                    }
                    if matches!(call.call, HostOp::AppsAttached { .. } | HostOp::AnswerAppRequest { .. }) {
                        self.answer_files(call, &sender).await?;
                        continue;
                    }
                    // Goes before calls of that grant that still wait here.
                    if let HostOp::GrantEnded { grant } = &call.call {
                        self.cursor.end_grant(grant);
                        sender.reply(call.id, 0, Ok(HostResult::Done)).await?;
                        continue;
                    }
                    // Asks no page, so it waits for nothing that does.
                    if matches!(call.call, HostOp::HideHeld { .. }) {
                        let (views, sender) = (self.clone(), sender.clone());
                        hiding.spawn(async move { views.answer_hidden(call, &sender).await });
                        continue;
                    }
                    ViewWork::Call(call)
                }
                Some(hidden) = hiding.join_next() => {
                    hidden.map_err(|error| clast_browser_sdk::Error::Protocol(error.to_string()))??;
                    continue;
                }
                request = local.recv() => {
                    let Some(request) = request else { return Ok(()) };
                    request
                }
                ready = pick_ready.recv() => {
                    if matches!(ready, Err(broadcast::error::RecvError::Closed)) {
                        return Ok(());
                    }
                    self.flush_events(&sender).await?;
                    continue;
                }
                ready = update_ready.recv() => {
                    if matches!(ready, Err(broadcast::error::RecvError::Closed)) {
                        return Ok(());
                    }
                    self.flush_updates(&sender).await?;
                    continue;
                }
                finished = running.join_next(), if !running.is_empty() => {
                    let (tab, result) = finished.unwrap()
                        .map_err(|error| clast_browser_sdk::Error::Protocol(error.to_string()))?;
                    result?;
                    let queue = queues.get_mut(&tab).unwrap();
                    if let Some(work) = queue.pending.pop_front() {
                        self.start(&mut running, &sender, queue, work);
                    } else {
                        queues.remove(&tab);
                    }
                    continue;
                }
            };
            match queues.entry(work.tab().to_owned()) {
                Entry::Occupied(mut queue) => queue.get_mut().push(work),
                Entry::Vacant(queue) => {
                    let queue = queue.insert(TabQueue::default());
                    self.start(&mut running, &sender, queue, work);
                }
            }
        }
    }

    fn start(
        self: &Arc<Self>,
        running: &mut JoinSet<(String, clast_browser_sdk::Result<()>)>,
        sender: &HostSender,
        queue: &mut TabQueue,
        work: ViewWork,
    ) {
        let (is_loading, opens) = match &work {
            ViewWork::Call(call) => (
                is_load(&call.call),
                matches!(call.call, HostOp::OpenTab { .. } | HostOp::Wake),
            ),
            ViewWork::Navigate(_) => (true, false),
            ViewWork::Sleep(_) => (false, false),
        };
        let (during_load, requests) = if is_loading {
            let (calls, requests) = mpsc::unbounded_channel();
            (Some(calls), Some(requests))
        } else {
            (None, None)
        };
        queue.during_load = during_load;
        queue.close = None;
        let mut close = Close::default();
        if is_loading || opens {
            let (ends, comes) = oneshot::channel();
            close.comes = Some(comes);
            match queue.waiting_close() {
                Some(call) => drop(ends.send(call)),
                None => queue.close = Some(ends),
            }
        }
        let tab = work.tab().to_owned();
        let views = self.clone();
        let sender = sender.clone();
        running.spawn(async move {
            let run = async {
                match work {
                    ViewWork::Call(call) => views.answer_due(call, &sender, &mut close).await,
                    ViewWork::Sleep(request) => views.sleep(request, &sender).await,
                    ViewWork::Navigate(request) => {
                        views.navigate(request, &mut close).await;
                        Ok(())
                    }
                }
            };
            let beside = |call: HostCall| {
                let (views, sender) = (&views, &sender);
                async move { (views.answer_due(call, sender, &mut Close::default())).await }
            };
            let result = match requests {
                Some(requests) => finish_load(run, requests, beside).await,
                None => run.await,
            };
            let result = match (result, close.unanswered()) {
                (Ok(()), Some(call)) => beside(call).await,
                (result, _) => result,
            };
            (tab, result)
        });
    }

    /// Answers `call`, unless the service stopped waiting for it.
    async fn answer_due(
        &self,
        call: HostCall,
        sender: &HostSender,
        close: &mut Close,
    ) -> clast_browser_sdk::Result<()> {
        match call.call {
            // Cleanup can outlive the service's wait. The tab queue keeps it
            // ahead of any later set on this layer.
            HostOp::ClearOverlay { .. } => self.answer(call, sender, close).await,
            // The service keeps a close that it sent until this answer.
            HostOp::CloseTab if call.expired() => {
                let late = EngineError::HostUnavailable("the call expired before it ran".into());
                sender.reply(call.id, 0, Err(error_body(late))).await
            }
            _ if call.expired() => Ok(()),
            HostOp::Stop => self.answer_stop(call, sender).await,
            HostOp::CloseTab => self.answer_close(call, sender).await,
            _ => self.answer(call, sender, close).await,
        }
    }

    async fn navigate(
        &self,
        NavigateRequest {
            tab,
            action,
            mut reply,
        }: NavigateRequest,
        close: &mut Close,
    ) {
        // Unarmed until its baseline is known: no commit takes it yet.
        self.person_navigations
            .lock()
            .unwrap()
            .insert(tab.clone(), None);
        let navigate = async {
            let page = self.page(&tab)?;
            let navigation = async {
                match action {
                    ViewNavigation::Address(url) => self.context.navigate(&page, &url).await,
                    ViewNavigation::Back => self.context.back(&page).await,
                    ViewNavigation::Forward => self.context.forward(&page).await,
                    ViewNavigation::Reload => self.context.reload(&page).await,
                }
                .or_else(|error| match error {
                    // The page stays, and the app asks about the file.
                    EngineError::NavigationFailed(why) if why == DOWNLOAD_STARTED => Ok(()),
                    error => Err(engine_error(error)),
                })
            };
            let mut navigation = std::pin::pin!(navigation);
            // The first poll queues the load on AppKit, ahead of any Stop
            // `finish_load` accepts and of the read below, which therefore
            // sees every commit that came before this navigation.
            let polled = std::future::poll_fn(|cx| Poll::Ready(navigation.as_mut().poll(cx))).await;
            let metadata = self.context.tab_metadata(&page).await;
            let baseline = metadata.map_err(engine_error)?.info.revision;
            {
                // Under the marks lock, which `publish_tab` takes after it
                // stores a tab: a commit past the baseline that was already
                // published went out unmarked, so the mark must not outlive
                // it; a later one sees the armed mark.
                let mut marks = self.person_navigations.lock().unwrap();
                let published = self
                    .tab(&tab)
                    .is_some_and(|t| t.info.revision.saturating_sub(t.base) > baseline);
                if published {
                    marks.remove(&tab);
                } else if let Some(mark) = marks.get_mut(&tab) {
                    *mark = Some(baseline);
                }
            }
            match polled {
                Poll::Ready(result) => result?,
                Poll::Pending => navigation.await?,
            }
            // WebKit answers once the load settles, so an unchanged revision
            // means no document committed: a same-document traversal, even
            // between entries with the same URL.
            let metadata = self.context.tab_metadata(&page).await;
            Ok(metadata.map_err(engine_error)?.info.revision != baseline)
        };
        let result = tokio::select! {
            biased;
            _ = reply.closed() => Err(Error::Disconnected),
            () = close.comes() => Err(Error::NoView(tab.clone())),
            result = navigate => result,
        };
        if !matches!(result, Ok(true)) {
            // Nothing the app started commits now; a later commit is not it.
            self.person_navigations.lock().unwrap().remove(&tab);
        }
        let _ = reply.send(result.map(|_| ()));
    }

    async fn answer_stop(
        &self,
        call: HostCall,
        sender: &HostSender,
    ) -> clast_browser_sdk::Result<()> {
        if call.expired() {
            return Ok(());
        }
        let result = async {
            let tab = self
                .tab(&call.tab)
                .ok_or_else(|| EngineError::UnknownTab(call.tab.clone()))?;
            if let Some(page) = tab.page {
                self.context.stop(&page).await?;
            }
            // A stopped navigation commits nothing; the next commit is not
            // the one the app started.
            self.person_navigations.lock().unwrap().remove(&call.tab);
            Ok(HostResult::Done)
        }
        .await;
        self.flush_updates(sender).await?;
        sender.reply(call.id, 0, result.map_err(error_body)).await
    }

    /// A tab without a view, as one whose open its close ended, has nothing
    /// to close.
    async fn answer_close(
        &self,
        call: HostCall,
        sender: &HostSender,
    ) -> clast_browser_sdk::Result<()> {
        let tab = self.tab(&call.tab);
        let closed = match tab.as_ref().and_then(|tab| tab.page.as_ref()) {
            Some(page) => {
                let closed = self.context.close_tab(page).await;
                closed.map(|()| self.page_closed(page))
            }
            None => Ok(()),
        };
        let mut delivery = self.delivery.lock().await;
        self.drain_updates(&mut delivery.updates, sender).await?;
        // What the closed page told last still names its tab.
        self.drain_picks(&mut delivery, sender).await?;
        let (revision, outcome) = match closed {
            Ok(()) => {
                self.forget(&call.tab);
                let revision = tab.map_or(0, |tab| tab.info.revision);
                (revision, Ok(HostResult::Done))
            }
            Err(error) => {
                let error = error_body(error);
                self.actions.record(&call.tab, &call.call, Some(error.code));
                (0, Err(error))
            }
        };
        drop(delivery);
        sender.reply(call.id, revision, outcome).await
    }

    async fn relay_picker_event(
        &self,
        event: TabEvent,
        sender: &HostSender,
    ) -> clast_browser_sdk::Result<()> {
        let tab = self.tabs.lock().unwrap().iter().find_map(|(id, tab)| {
            (tab.page.as_ref() == Some(&event.tab)).then(|| (id.clone(), tab.base))
        });
        let Some((tab, base)) = tab else {
            return Ok(());
        };
        let event = match event.kind {
            TabEventKind::Picked {
                r#ref,
                bounds,
                revision,
                anchor,
                extend,
                in_row,
            } => HostEvent::Picked {
                r#ref,
                bounds: Bounds {
                    x: bounds.x,
                    y: bounds.y,
                    width: bounds.width,
                    height: bounds.height,
                },
                revision: revision + base,
                anchor,
                extend,
                in_row,
            },
            TabEventKind::PickCancelled => HostEvent::PickCancelled,
            TabEventKind::NoteAnchorLost => HostEvent::NoteAnchorLost,
            TabEventKind::PopupRefused => HostEvent::PopupRefused,
            TabEventKind::DialogOpened(dialog, id) => {
                if !self.dialogs.lock().unwrap().insert(tab.clone()) {
                    return Ok(());
                }
                HostEvent::DialogOpened {
                    dialog: host_dialog(dialog, id),
                }
            }
            TabEventKind::DialogClosed => {
                if !self.dialogs.lock().unwrap().remove(&tab) {
                    return Ok(());
                }
                HostEvent::DialogClosed
            }
            TabEventKind::Closed => return self.page_gone(tab, &event.tab, sender).await,
            _ => return Ok(()),
        };
        sender.event(&tab, event).await
    }

    /// A new page that opened onto a dialog: its event may have come before
    /// the page was mapped and been dropped. The service hears of the
    /// dialog once. An open answers `dialog_open`, which keeps the tab;
    /// a wake succeeds, and the call it woke for is then refused.
    async fn opened_onto_dialog(
        &self,
        sender: &HostSender,
        call: &HostCall,
        page: &TabId,
    ) -> clast_browser_sdk::Result<Option<ErrorBody>> {
        let Ok(Some((id, dialog))) = self.context.identified_dialog(page).await else {
            return Ok(None);
        };
        if self.dialogs.lock().unwrap().insert(call.tab.clone()) {
            let event = HostEvent::DialogOpened {
                dialog: host_dialog(dialog.clone(), Some(id)),
            };
            sender.event(&call.tab, event).await?;
        }
        Ok(matches!(call.call, HostOp::OpenTab { .. })
            .then(|| error_body(EngineError::DialogOpened(dialog))))
    }

    async fn answer(
        &self,
        call: HostCall,
        sender: &HostSender,
        close: &mut Close,
    ) -> clast_browser_sdk::Result<()> {
        let previous = self.tab(&call.tab);
        let mut result = self.run(&call, previous.as_ref(), close).await;
        if let Some(close) = close.came.take() {
            // Answered first: the service takes why the tab closed from the
            // first answer that says so.
            self.answer_close(close, sender).await?;
            if self.tab(&call.tab).is_none() {
                result = Err(EngineError::UnknownTab(call.tab.clone()));
            }
        }
        let mut ready = None;
        if let Ok(answer) = &mut result
            && let Some(state) = &mut answer.state
            && let Some(page) = &state.page
            && previous.as_ref().and_then(|tab| tab.page.as_ref()) != Some(page)
        {
            ready = Some(page.clone());
            {
                let _delivery = self.delivery.lock().await;
                self.publish_tab(sender, &call.tab, state.clone(), previous.as_ref())
                    .await?;
            }
            // Catch up on updates that arrived before the page was mapped.
            // Newer updates can now be published while AppKit reads metadata.
            if let Ok(latest) = self.context.tab_metadata(page).await {
                *state = state.with(latest);
            }
        }
        let mut delivery = self.delivery.lock().await;
        self.drain_updates(&mut delivery.updates, sender).await?;
        let refused = matches!(result, Err(EngineError::DialogOpen(_)));
        let (revision, outcome) = match result {
            Ok(answer) => {
                let mut revision = answer.revision;
                if let Some(state) = answer.state {
                    let current = self.tab(&call.tab);
                    if current
                        .as_ref()
                        .is_some_and(|tab| state.sequence > tab.sequence)
                    {
                        self.publish_tab(sender, &call.tab, state, current.as_ref())
                            .await?;
                    }
                    if ready.is_some() {
                        revision = self.tab(&call.tab).unwrap().info.revision;
                        let _ = self.events.send(ViewEvent::Ready(Tab(call.tab.clone())));
                    }
                    if let HostOp::SetViewport { viewport } = call.call
                        && let Some(tab) = self.tabs.lock().unwrap().get_mut(&call.tab)
                    {
                        tab.viewport = viewport;
                    }
                } else {
                    // What the closed page told last still names its tab.
                    self.drain_picks(&mut delivery, sender).await?;
                    self.forget(&call.tab);
                }
                (revision, Ok(answer.outcome))
            }
            Err(error) => (0, Err(error_body(error))),
        };
        self.drain_picks(&mut delivery, sender).await?;
        let outcome = match (&ready, outcome) {
            (Some(page), Ok(done)) => {
                // The page's commit goes before its dialog.
                self.drain_updates(&mut delivery.updates, sender).await?;
                match self.opened_onto_dialog(sender, &call, page).await? {
                    Some(open) => Err(open),
                    None => Ok(done),
                }
            }
            (_, outcome) => outcome,
        };
        let failure = outcome.as_ref().err().map(|error| error.code);
        if self.tabs.lock().unwrap().contains_key(&call.tab) {
            self.actions.record(&call.tab, &call.call, failure);
        }
        drop(delivery);
        match outcome {
            Err(error) if refused => sender.refuse(call.id, revision, error).await,
            outcome => sender.reply(call.id, revision, outcome).await,
        }
    }

    async fn flush_updates(&self, sender: &HostSender) -> clast_browser_sdk::Result<()> {
        let mut delivery = self.delivery.lock().await;
        self.drain_updates(&mut delivery.updates, sender).await
    }

    async fn flush_events(&self, sender: &HostSender) -> clast_browser_sdk::Result<()> {
        let mut delivery = self.delivery.lock().await;
        self.drain_updates(&mut delivery.updates, sender).await?;
        self.drain_picks(&mut delivery, sender).await
    }

    /// Reports the refused popups of pages that are tabs of the service by
    /// now, before anything that came after them.
    async fn send_refused(
        &self,
        refused: &mut VecDeque<TabId>,
        sender: &HostSender,
    ) -> clast_browser_sdk::Result<()> {
        for page in std::mem::take(refused) {
            match self.service_tab(&page) {
                Some(tab) => sender.event(&tab, HostEvent::PopupRefused).await?,
                None => refused.push_back(page),
            }
        }
        Ok(())
    }

    async fn drain_picks(
        &self,
        delivery: &mut Delivery,
        sender: &HostSender,
    ) -> clast_browser_sdk::Result<()> {
        self.send_refused(&mut delivery.refused, sender).await?;
        for _ in 0..delivery.picks.len() {
            match delivery.picks.try_recv() {
                Ok(event)
                    if event.kind == TabEventKind::PopupRefused
                        && self.service_tab(&event.tab).is_none() =>
                {
                    let waiting = &mut delivery.refused;
                    let of_page = waiting.iter().filter(|page| **page == event.tab).count();
                    if of_page < REFUSED_OF_A_PAGE {
                        waiting.push_back(event.tab);
                    }
                    if waiting.len() > REFUSED_WAITING {
                        waiting.pop_front();
                    }
                }
                Ok(event) => {
                    // WebKit reports a document's commit before any dialog
                    // it opens: send the commit first, or the service drops
                    // the dialog as belonging to the document before.
                    // A tab that closes itself was opened the same way.
                    if matches!(
                        event.kind,
                        TabEventKind::DialogOpened(..) | TabEventKind::Closed
                    ) {
                        self.drain_updates(&mut delivery.updates, sender).await?;
                        self.send_refused(&mut delivery.refused, sender).await?;
                    }
                    self.relay_picker_event(event, sender).await?
                }
                Err(broadcast::error::TryRecvError::Lagged(missed)) => {
                    // The cursor cannot tell which tabs lost their result.
                    // Disconnect so the service settles outstanding picks.
                    return Err(clast_browser_sdk::Error::Protocol(format!(
                        "native picker stream lost {missed} results"
                    )));
                }
                Err(_) => break,
            }
        }
        Ok(())
    }

    async fn drain_updates(
        &self,
        updates: &mut broadcast::Receiver<(TabId, TabMetadata)>,
        sender: &HostSender,
    ) -> clast_browser_sdk::Result<()> {
        // Bound one drain by the events already queued. A page that
        // continuously changes its state cannot starve a caller's reply.
        let mut lagged = false;
        for _ in 0..updates.len() {
            let (page, update) = match updates.try_recv() {
                Ok(update) => update,
                // A tab that went idle after its lost update would never be
                // repaired by a later one: catch up below.
                Err(broadcast::error::TryRecvError::Lagged(_)) => {
                    lagged = true;
                    continue;
                }
                Err(_) => break,
            };
            self.adopt(&page, update, sender).await?;
        }
        if lagged {
            let mut awake: Vec<_> = self
                .tabs
                .lock()
                .unwrap()
                .values()
                .filter_map(|tab| tab.page.clone())
                .collect();
            // A popup whose first update was lost is in no mapping yet.
            if let Ok(listed) = self.context.list_tabs().await {
                for (page, _) in listed {
                    if !awake.contains(&page) {
                        awake.push(page);
                    }
                }
            }
            for page in awake {
                if let Ok(latest) = self.context.tab_metadata(&page).await {
                    self.adopt(&page, latest, sender).await?;
                }
            }
        }
        Ok(())
    }

    /// Publishes `update` for the service tab `page` is mapped to, unless
    /// that tab already reflects it.
    async fn adopt(
        &self,
        page: &TabId,
        update: TabMetadata,
        sender: &HostSender,
    ) -> clast_browser_sdk::Result<()> {
        let mapped = self.tabs.lock().unwrap().iter().find_map(|(id, tab)| {
            (tab.page.as_ref() == Some(page) && tab.sequence < update.sequence)
                .then(|| (id.clone(), tab.clone()))
        });
        if let Some((id, previous)) = mapped {
            self.publish_tab(sender, &id, previous.with(update), Some(&previous))
                .await?;
        } else if update.info.opener.is_some() && self.service_tab(page).is_none() {
            // A window a page opened: a tab of its own, under an id the
            // service never gives. Native ids restart with each host, and
            // the service keeps an earlier host's popups, so the id also
            // names this host.
            let id = format!("p{:08x}-{}", self.popup_prefix, page.0);
            // The opener under the id the service knows it by.
            let opener = update
                .info
                .opener
                .as_ref()
                .and_then(|opener| self.service_tab(opener));
            let TabMetadata {
                sequence,
                info,
                load,
            } = update;
            let tab = HostedTab {
                page: Some(page.clone()),
                viewport: None,
                still: None,
                logged: Arc::default(),
                passwords: Arc::default(),
                requested: Arc::default(),
                asleep_log: 0,
                base: 0,
                info,
                load,
                sequence,
            };
            sender.event(&id, HostEvent::Opened { opener }).await?;
            self.publish_tab(sender, &id, tab, None).await?;
            // As for a tab the service opened: the app parks the view, so
            // its page draws frames.
            let _ = self.events.send(ViewEvent::Ready(Tab(id)));
        }
        Ok(())
    }

    async fn run(
        &self,
        call: &HostCall,
        tab: Option<&HostedTab>,
        close: &mut Close,
    ) -> clast_browser_engine::Result<Answer> {
        let ctx = &self.context;
        // Before the call first waits: a cursor cleared while it runs, at
        // whichever step, is not shown again by it.
        let mark = self.cursor.mark(&call.tab).of(call.grant.as_deref());
        if let HostOp::OpenTab { url } = &call.call {
            return Ok(Answer::live(
                self.open(url.as_deref(), 0, close).await?,
                HostResult::Done,
            ));
        }
        if matches!(&call.call, HostOp::ReleasePointer) {
            if let Some(tab) = tab {
                if let Some(page) = &tab.page {
                    ctx.release_pointer(page).await?;
                    self.cursor.show(mark, &call.tab, page, Pointer::Lift);
                }
                return Ok(Answer::live(tab.clone(), HostResult::Done));
            }
            return Ok(Answer {
                state: None,
                outcome: HostResult::Done,
                revision: 0,
            });
        }
        if matches!(&call.call, HostOp::ReleaseKeys) {
            if let Some(tab) = tab {
                if let Some(page) = &tab.page {
                    ctx.release_keys(page).await?;
                }
                return Ok(Answer::live(tab.clone(), HostResult::Done));
            }
            return Ok(Answer {
                state: None,
                outcome: HostResult::Done,
                revision: 0,
            });
        }
        let tab = tab.ok_or_else(|| EngineError::UnknownTab(call.tab.clone()))?;
        if matches!(&call.call, HostOp::Wake) {
            if tab.page.is_some() {
                return Ok(Answer::live(tab.clone(), HostResult::Done));
            }
            let (url, base) = (Some(&*tab.info.url), tab.info.revision);
            let mut awake = self.open(url, base, close).await?;
            awake.logged = tab.logged.clone();
            awake.passwords = tab.passwords.clone();
            if let Some(page) = &awake.page {
                if let Some(viewport) = tab.viewport {
                    if let Err(error) = ctx.set_viewport(page, Some(viewport)).await {
                        let _ = ctx.close_tab(page).await;
                        return Err(error);
                    }
                    awake.viewport = Some(viewport);
                }
                let earlier = Passwords::clone(&tab.passwords);
                ctx.restore_passwords(page, earlier).await?;
            }
            awake.requested = tab.requested.clone();
            let url = awake.info.url.clone();
            return Ok(Answer::live(awake, HostResult::Reloaded { url }));
        }
        if matches!(&call.call, HostOp::Console) {
            let messages = self.console(tab).await?;
            let outcome = HostResult::Console {
                messages: messages.into_iter().map(console_message).collect(),
                missed_events: false,
            };
            return Ok(Answer::live(tab.clone(), outcome));
        }
        if matches!(&call.call, HostOp::Network) {
            let requests = self.network(tab).await?;
            let outcome = HostResult::Network {
                requests: requests.into_iter().map(network_request).collect(),
                missed_events: false,
            };
            return Ok(Answer::live(tab.clone(), outcome));
        }
        let traffic = match &call.call {
            HostOp::RequestDetails { request } => {
                let page = tab
                    .page
                    .as_ref()
                    .ok_or_else(|| EngineError::UnknownRequest(request.clone()))?;
                let details = ctx.request_details(page, request).await?;
                Some(HostResult::RequestDetails {
                    details: Box::new(request_details(details)),
                })
            }
            HostOp::ResponseBody { request, max_bytes } => {
                let page = tab
                    .page
                    .as_ref()
                    .ok_or_else(|| EngineError::UnknownRequest(request.clone()))?;
                let max = usize::try_from(*max_bytes).unwrap_or(usize::MAX);
                let body = ctx.response_body(page, request, max).await?;
                Some(HostResult::ResponseBody {
                    body: Box::new(wire::response_body(body)),
                })
            }
            HostOp::TrafficPoint => {
                let point = match &tab.page {
                    Some(page) => traffic_point(ctx.traffic_point(page).await?),
                    None => tab.asleep_point(),
                };
                Some(HostResult::TrafficPoint { point })
            }
            HostOp::TrafficSince { since } => Some(self.traffic_since(tab, *since).await?),
            HostOp::BriefTraffic => Some(self.brief_traffic(tab).await?),
            _ => None,
        };
        if let Some(outcome) = traffic {
            return Ok(Answer::live(tab.clone(), outcome));
        }
        if let HostOp::SetMarkers { markers } = &call.call {
            let outcome = tab
                .set_markers(call, markers, |page, revision, markers| async move {
                    ctx.set_markers(page, revision, &markers).await
                })
                .await?;
            return match &tab.page {
                // The markers are already drawn; a failed metadata read must
                // not report the placement as failed.
                Some(page) => match ctx.tab_metadata(page).await {
                    Err(_) => Ok(Answer::live(tab.clone(), outcome)),
                    metadata => Answer::after_page_call(tab, outcome, None, metadata),
                },
                None => Ok(Answer::live(tab.clone(), outcome)),
            };
        }
        if let HostOp::ClearOverlay { layer } = &call.call {
            if let Some(page) = &tab.page {
                ctx.clear_overlay(page, layer).await?;
            }
            return Ok(Answer::live(tab.clone(), HostResult::Done));
        }
        let page = tab.page.as_ref().ok_or_else(|| match &call.call {
            // The service never wakes a view for input to this host.
            HostOp::Click { .. }
            | HostOp::Type { .. }
            | HostOp::Press { .. }
            | HostOp::KeyDown { .. }
            | HostOp::KeyUp { .. }
            | HostOp::Fill { .. }
            | HostOp::FillLogin { .. }
            | HostOp::SelectOption { .. }
            | HostOp::Paste { .. }
            | HostOp::UploadChunk { .. }
            | HostOp::Upload { .. }
            | HostOp::Place { .. }
            | HostOp::Mouse { .. } => EngineError::ViewNotMounted(call.tab.clone()),
            _ => EngineError::HostUnavailable("view went to sleep before the call ran".into()),
        })?;
        if let Some(expected) = call.revision
            && ctx.tab_info(page).await?.revision + tab.base != expected
        {
            // A fill's binding belongs to the document it was made in.
            return Err(match &call.call {
                HostOp::FillLogin { binding, .. } => EngineError::StaleRef(binding.clone()),
                _ => EngineError::StaleRevision("the page changed".into()),
            });
        }
        if call.expired() {
            return Err(EngineError::HostUnavailable(
                "the call expired before it ran".into(),
            ));
        }
        let files = self.files.get();
        let files = files.filter(|_| crate::actions::acts(&call.call));
        let _acting = files.map(|(desk, number)| desk.acting(*number, page));
        let relay = self.relay.get().map(|(relay, _)| relay);
        let relay = relay.filter(|_| crate::actions::acts(&call.call));
        let _relayed = relay.map(|relay| relay.acting(page));
        // Agents also act in tabs the app does not show. Those leave the
        // cursor, which the window has one of, to the tab on screen.
        let cursor = matches!(
            &call.call,
            HostOp::Click { .. }
                | HostOp::Type { .. }
                | HostOp::Press { .. }
                | HostOp::Fill { .. }
                | HostOp::SelectOption { .. }
                | HostOp::Paste { .. }
                | HostOp::Upload { .. }
                | HostOp::Place { .. }
                | HostOp::Mouse { .. }
        ) && ctx.in_window(page).await?;
        let aimed = if cursor {
            self.aim_ref_cursor(call, page, mark).await
        } else {
            None
        };
        if call.expired() {
            return Err(EngineError::HostUnavailable(
                "the call expired before it ran".into(),
            ));
        }
        let mut captured = None;
        let outcome = match &call.call {
            HostOp::Navigate { url } => {
                close.ends(ctx.navigate(page, url)).await?;
                HostResult::Done
            }
            HostOp::Back => {
                close.ends(ctx.back(page)).await?;
                HostResult::Done
            }
            HostOp::Forward => {
                close.ends(ctx.forward(page)).await?;
                HostResult::Done
            }
            HostOp::Reload => {
                close.ends(ctx.reload(page)).await?;
                HostResult::Done
            }
            HostOp::Snapshot {
                root,
                show_revealed_passwords,
            } => {
                let snapshot = match (show_revealed_passwords.unwrap_or_default(), root.as_deref())
                {
                    (true, root) => ctx.snapshot_with_revealed_passwords(page, root).await?,
                    (false, Some(r)) => ctx.snapshot_root(page, r).await?,
                    (false, None) => ctx.snapshot(page).await?,
                };
                captured = Some(snapshot.revision);
                HostResult::Snapshot {
                    held: snapshot.held.map(|held| HostHeld {
                        token: held.token,
                        url: held.url,
                    }),
                    url: snapshot.url,
                    content: snapshot.text,
                }
            }
            HostOp::Click { r#ref } => {
                if let Some(at) = aimed {
                    self.cursor
                        .show_ref(mark, &call.tab, page, Pointer::Press(at));
                }
                let clicked = ctx.click(page, r#ref).await;
                if let Some(at) = aimed {
                    self.cursor
                        .show_ref(mark, &call.tab, page, Pointer::Release(at));
                }
                clicked?;
                HostResult::Done
            }
            HostOp::Type { r#ref, text } => {
                ctx.type_text(page, r#ref, text).await?;
                HostResult::Done
            }
            HostOp::Press { r#ref, key } => {
                let key = key.parse().map_err(EngineError::Engine)?;
                ctx.press(page, r#ref.as_deref(), &key).await?;
                HostResult::Done
            }
            HostOp::KeyDown { key } => {
                let key = HeldKey::parse(key, 0).map_err(EngineError::Engine)?;
                ctx.key_down(page, &key).await?;
                HostResult::Done
            }
            HostOp::KeyUp { key } => {
                let key = HeldKey::parse(key, 0).map_err(EngineError::Engine)?;
                ctx.key_up(page, &key).await?;
                HostResult::Done
            }
            HostOp::Fill { r#ref, text } => HostResult::Filled {
                value: ctx.fill(page, r#ref, text).await?,
            },
            HostOp::SelectOption { r#ref, option } => {
                let selected = ctx.select_option(page, r#ref, option).await?;
                HostResult::Selected {
                    value: selected.value,
                    label: selected.label,
                }
            }
            HostOp::Paste { r#ref, text } => {
                ctx.paste(page, r#ref.as_deref(), text).await?;
                HostResult::Done
            }
            HostOp::UploadChunk {
                r#ref,
                upload,
                count,
                file,
                data,
            } => {
                ctx.upload_chunk(page, r#ref, *upload, (*count, *file), data.clone())
                    .await?;
                HostResult::Done
            }
            HostOp::Upload {
                r#ref,
                upload,
                files,
            } => {
                let files = files
                    .iter()
                    .map(|f| UploadMeta {
                        name: f.name.clone(),
                        mime: f.mime.clone(),
                        size: f.size,
                    })
                    .collect();
                ctx.upload_commit(page, r#ref, *upload, files).await?;
                // The files answer what the agent's own click asked.
                if let Some((desk, number)) = self.files.get() {
                    desk.uploaded(*number, page);
                }
                if let Some((relay, _)) = self.relay.get() {
                    relay.uploaded(page);
                }
                HostResult::Done
            }
            HostOp::UploadDiscard { upload } => {
                ctx.upload_discard(page, *upload);
                HostResult::Done
            }
            HostOp::AnswerDialog {
                accept,
                text,
                dialog,
            } => {
                let text = text.as_deref();
                match dialog {
                    Some(id) => {
                        ctx.answer_identified_dialog(page, *id, *accept, text)
                            .await?
                    }
                    // From an older service.
                    None => ctx.answer_dialog(page, *accept, text).await?,
                }
                HostResult::Done
            }
            HostOp::Screenshot { area } => {
                let area = match area {
                    Area::Viewport => clast_browser_engine::Area::Viewport,
                    Area::FullPage => clast_browser_engine::Area::FullPage,
                    Area::Recording(r) => clast_browser_engine::Area::Recording(r.clone()),
                    Area::Element(reference) => {
                        clast_browser_engine::Area::Element(reference.clone())
                    }
                };
                let screenshot = ctx.capture(page, area, true).await?;
                captured = Some(screenshot.revision);
                HostResult::Screenshot {
                    png_base64: STANDARD.encode(screenshot.png),
                    element: screenshot.element.map(|element| HostElementShot {
                        pointer: element.pointer,
                        rect: element.frame.rect,
                        style: element.frame.style,
                        content: element.content,
                    }),
                    geometry: screenshot.geometry.map(|geometry| {
                        clast_browser_sdk::CaptureGeometry {
                            viewport: geometry.viewport,
                            crop: geometry.crop,
                            scale: geometry.scale,
                        }
                    }),
                }
            }
            HostOp::PickStart {
                show_revealed_passwords,
            } => {
                match show_revealed_passwords.unwrap_or_default() {
                    true => ctx.pick_start_with_revealed_passwords(page).await?,
                    false => ctx.pick_start(page).await?,
                }
                HostResult::Done
            }
            HostOp::PickCancel => ctx.pick_cancel(page).await.map(|()| HostResult::Done)?,
            HostOp::FindAnchor { anchor } => HostResult::Found {
                r#ref: ctx.find_anchor(page, anchor).await?,
                more: false,
            },
            HostOp::LookupAnchor { anchor } => HostResult::AnchorMatch {
                outcome: ctx.lookup_anchor(page, anchor).await?,
            },
            HostOp::SetOverlay { layer, items } => {
                let revision = call
                    .revision
                    .and_then(|revision| revision.checked_sub(tab.base))
                    .ok_or_else(|| EngineError::StaleRevision("the page changed".into()))?;
                let placement = ctx.set_overlay(page, layer, revision, items).await?;
                // A failed metadata read does not undo a successful drawing.
                let outcome = HostResult::OverlayPlacement(placement);
                return match ctx.tab_metadata(page).await {
                    Err(_) => Ok(Answer::live(tab.clone(), outcome)),
                    metadata => Answer::after_page_call(tab, outcome, None, metadata),
                };
            }
            HostOp::Locate { selector } => {
                let found = ctx.locate(page, selector).await?;
                HostResult::Found {
                    more: found.as_ref().is_some_and(|found| found.more),
                    r#ref: found.map(|found| found.r#ref),
                }
            }
            HostOp::IsVisible { r#ref } => HostResult::Visible {
                visible: ctx.is_visible(page, r#ref).await?,
            },
            HostOp::Describe { r#ref } => {
                let described = ctx.describe(page, r#ref).await?;
                HostResult::Described {
                    label: described.label,
                    text: described.text,
                    test_id: described.test_id,
                }
            }
            HostOp::Inspect {
                target,
                depth,
                name,
            } => {
                let target = match target {
                    Target::Ref(r) => InspectTarget::Ref(r.clone()),
                    Target::Selector(s) => InspectTarget::Selector(s.clone()),
                };
                let options = InspectOptions {
                    depth: *depth,
                    name: name.clone(),
                };
                let inspected = ctx.inspect(page, &target, &options).await?;
                HostResult::Inspected {
                    inspected: inspected.map(|i| i.to_json()),
                }
            }
            HostOp::SelectTab => {
                self.select(&call.tab, page, call).await?;
                HostResult::Done
            }
            HostOp::Place {
                r#ref,
                points,
                border,
                frac,
                scroll,
            } => {
                let placed = ctx
                    .place(page, r#ref, points.clone(), *border, *frac, *scroll)
                    .await?;
                // The pointer goes to the first point next.
                if let Some(first) = placed.points.first().filter(|_| cursor) {
                    let aim = Pointer::Aim(*first, placed.frame.rect);
                    self.cursor.show(mark, &call.tab, page, aim);
                }
                // Labelled with the document the points came from, not one
                // that committed before the metadata read.
                captured = Some(placed.revision);
                HostResult::Placed {
                    points: placed.points,
                    rect: placed.frame.rect,
                    style: placed.frame.style,
                }
            }
            HostOp::Mouse { event } => {
                // Checked again at dispatch: a navigation may commit after
                // the check above. A release carries no revision and always goes.
                let revision = call.revision.and_then(|r| r.checked_sub(tab.base));
                ctx.mouse_in(page, mouse(*event), revision).await?;
                if cursor {
                    self.cursor.show(mark, &call.tab, page, pointer(*event));
                }
                HostResult::Done
            }
            HostOp::BindLogin { r#ref } => {
                let bound = ctx.bind_login(page, r#ref).await?;
                HostResult::LoginBound {
                    binding: bound.binding,
                    origin: bound.origin,
                    site: bound.site,
                    usernames: bound.usernames,
                    field: match bound.field {
                        EngineField::Password => LoginField::Password,
                        EngineField::Username => LoginField::Username,
                    },
                }
            }
            HostOp::FillLogin { binding, username } => {
                ctx.fill_login(page, binding, username).await?;
                HostResult::Done
            }
            // This host's tabs are on screen: it declares no `drive`.
            HostOp::Drive { .. } | HostOp::Viewport => {
                return Err(EngineError::Unsupported(Capability::Drive));
            }
            HostOp::SetViewport { viewport } => {
                ctx.set_viewport(page, *viewport).await?;
                HostResult::Done
            }
            HostOp::OpenTab { .. }
            | HostOp::CloseTab
            | HostOp::ReleasePointer
            | HostOp::ReleaseKeys
            | HostOp::Wake
            | HostOp::Stop
            | HostOp::Console
            | HostOp::CopyCookies { .. }
            | HostOp::DeleteCookies { .. }
            | HostOp::AppsAttached { .. }
            | HostOp::AnswerAppRequest { .. }
            | HostOp::GrantEnded { .. }
            | HostOp::HideHeld { .. }
            | HostOp::Network
            | HostOp::RequestDetails { .. }
            | HostOp::ResponseBody { .. }
            | HostOp::TrafficPoint
            | HostOp::TrafficSince { .. }
            | HostOp::BriefTraffic
            | HostOp::ClearOverlay { .. }
            | HostOp::SetMarkers { .. } => {
                unreachable!()
            }
        };
        Answer::after_page_call(tab, outcome, captured, ctx.tab_metadata(page).await)
    }

    async fn aim_ref_cursor(
        &self,
        call: &HostCall,
        page: &TabId,
        mark: Mark<'_>,
    ) -> Option<[f64; 2]> {
        let reference = match &call.call {
            HostOp::Click { r#ref }
            | HostOp::Type { r#ref, .. }
            | HostOp::Fill { r#ref, .. }
            | HostOp::SelectOption { r#ref, .. }
            | HostOp::Upload { r#ref, .. } => r#ref,
            HostOp::Press { r#ref: Some(r), .. } | HostOp::Paste { r#ref: Some(r), .. } => r,
            _ => return None,
        };
        let file = self
            .state_dir
            .as_deref()
            .and_then(|dir| File::read(dir).ok());
        if file
            .as_ref()
            .and_then(|file| file.get(Key::CursorRefActions))
            == Some("off")
        {
            self.cursor.hide_ref(&call.tab);
            return None;
        }
        // Reading placement must never scroll or send input. The action
        // itself still handles offscreen targets, refusals, and stale refs.
        let placement = self
            .context
            .place(page, reference, vec![[0.5, 0.5]], true, true, false);
        let placed = tokio::time::timeout(CURSOR_LOOKUP_WAIT, placement)
            .await
            .ok()?
            .ok()?;
        let at = *placed.points.first()?;
        if call.expired() {
            return None;
        }
        let delay =
            self.cursor
                .show_ref(mark, &call.tab, page, Pointer::Aim(at, placed.frame.rect));
        if !delay.is_zero() {
            tokio::time::sleep(delay).await;
        }
        Some(at)
    }

    async fn open(
        &self,
        url: Option<&str>,
        base: u64,
        close: &mut Close,
    ) -> clast_browser_engine::Result<HostedTab> {
        let page = close.ends(self.context.open_tab(url)).await?;
        let TabMetadata {
            sequence,
            mut info,
            load,
        } = match self.context.tab_metadata(&page).await {
            Ok(metadata) => metadata,
            Err(error) => {
                let _ = self.context.close_tab(&page).await;
                return Err(error);
            }
        };
        info.revision += base;
        Ok(HostedTab {
            page: Some(page),
            viewport: None,
            still: None,
            logged: Arc::default(),
            passwords: Arc::default(),
            requested: Arc::default(),
            asleep_log: 0,
            base,
            info,
            load,
            sequence,
        })
    }

    /// What the tab logged since it opened, asleep or not.
    async fn console(&self, tab: &HostedTab) -> clast_browser_engine::Result<Vec<ConsoleMessage>> {
        let now = match &tab.page {
            Some(page) => self.context.console(page).await?.entries,
            None => Vec::new(),
        };
        Ok(newest(&tab.logged, now))
    }

    /// The requests the tab made since it opened, asleep or not.
    async fn network(&self, tab: &HostedTab) -> clast_browser_engine::Result<Vec<Request>> {
        let now = match &tab.page {
            Some(page) => self.context.network(page).await?.entries,
            None => Vec::new(),
        };
        Ok(newest(&tab.requested, now))
    }

    async fn traffic_since(
        &self,
        tab: &HostedTab,
        since: Option<HostTrafficPoint>,
    ) -> clast_browser_engine::Result<HostResult> {
        let (now, mut entries, mut dropped, navigated, missed_events) = match &tab.page {
            Some(page) => {
                let since = since.map(engine_traffic_point);
                let traffic = self.context.network_since(page, since).await?;
                let now = traffic
                    .now
                    .ok_or(EngineError::Unsupported(Capability::Traffic))?;
                (
                    traffic_point(now),
                    traffic.recorded.entries,
                    traffic.dropped,
                    traffic.navigated,
                    traffic.recorded.missed_events,
                )
            }
            None => {
                let now = tab.asleep_point();
                if since.is_some_and(|point| point != now) {
                    return Err(EngineError::UnknownCursor);
                }
                (now, Vec::new(), 0, false, false)
            }
        };
        if since.is_none() {
            dropped += (tab.requested.len() + entries.len()).saturating_sub(RECORDS_KEPT) as u64;
            entries = newest(&tab.requested, entries);
        }
        Ok(HostResult::TrafficSince {
            requests: entries.into_iter().map(network_request).collect(),
            now,
            dropped,
            navigated,
            missed_events,
        })
    }

    async fn brief_traffic(&self, tab: &HostedTab) -> clast_browser_engine::Result<HostResult> {
        let Some(page) = &tab.page else {
            return Ok(HostResult::BriefTraffic {
                entries: Vec::new(),
                credential_headers: Default::default(),
                now: tab.asleep_point(),
                dropped: tab.requested.len() as u64,
                missed_events: false,
            });
        };
        // The service applies its credential header predicate to these values.
        let brief = self.context.brief_traffic(page, |_| true).await?;
        Ok(wire::brief_traffic(brief, tab.requested.len() as u64))
    }

    async fn sleep(
        &self,
        request: SleepRequest,
        sender: &HostSender,
    ) -> clast_browser_sdk::Result<()> {
        if request.reply.is_closed() {
            return Ok(());
        }
        let result = async {
            let previous = self
                .tab(&request.tab)
                .ok_or_else(|| Error::NoView(request.tab.clone()))?;
            let page = previous
                .page
                .as_ref()
                .ok_or_else(|| Error::NoView(request.tab.clone()))?;
            let still = self
                .context
                .screenshot(page, &clast_browser_engine::Area::Viewport)
                .await
                .map_err(engine_error)?;
            if request.reply.is_closed() {
                return Ok(None);
            }
            let (metadata, (records, passwords)) = if let Some(eligible) = request.eligible {
                let Some(closed) = self
                    .context
                    .close_idle_tab(page, still.revision, eligible)
                    .await
                    .map_err(engine_error)?
                else {
                    return Ok(None);
                };
                closed
            } else {
                let metadata = self
                    .context
                    .tab_metadata(page)
                    .await
                    .map_err(engine_error)?;
                if metadata.info.revision != still.revision {
                    return Err(engine_error(EngineError::StaleRevision(
                        "page changed while capturing the still".into(),
                    )));
                }
                let records = self
                    .context
                    .close_tab_for_sleep(page)
                    .await
                    .map_err(engine_error)?;
                (metadata, records)
            };
            let png = Arc::<[u8]>::from(still.png);
            let mut asleep = HostedTab {
                page: None,
                still: Some(png.clone()),
                logged: newest(&previous.logged, records.console).into(),
                passwords: passwords.into(),
                requested: newest(&previous.requested, records.network.unwrap_or_default()).into(),
                asleep_log: RandomState::new().hash_one(0) as u32,
                ..previous.with(metadata)
            };
            // Once the view is unmapped, its final load update cannot be delivered.
            if asleep.load.phase == LoadPhase::Running {
                asleep.load.phase = LoadPhase::Failed;
            }
            Ok(Some((asleep, png)))
        }
        .await;
        match result {
            Ok(Some((asleep, png))) => {
                let mut delivery = self.delivery.lock().await;
                self.drain_updates(&mut delivery.updates, sender).await?;
                // Deliver cancellation while the closed native page still
                // maps to this service tab.
                self.drain_picks(&mut delivery, sender).await?;
                // One that opened after the still went with the page, which
                // reports no end of it.
                if self.dialogs.lock().unwrap().remove(&request.tab) {
                    sender.event(&request.tab, HostEvent::DialogClosed).await?;
                }
                let previous = self.tab(&request.tab);
                self.publish_tab(sender, &request.tab, asleep, previous.as_ref())
                    .await?;
                sender
                    .event(
                        &request.tab,
                        HostEvent::View {
                            state: ViewState::Asleep,
                        },
                    )
                    .await?;
                let _ = self.events.send(ViewEvent::Slept(Tab(request.tab)));
                let _ = request.reply.send(Ok(Some(png)));
            }
            skipped => {
                let _ = request.reply.send(skipped.map(|_| None));
            }
        }
        Ok(())
    }

    async fn publish_tab(
        &self,
        sender: &HostSender,
        id: &str,
        tab: HostedTab,
        previous: Option<&HostedTab>,
    ) -> clast_browser_sdk::Result<()> {
        let info = tab.info.clone();
        let native_revision = info.revision.saturating_sub(tab.base);
        let (started, ended) = load_events(&tab, previous);
        // The agent cursor belongs to the document it acted in: another
        // one committed, or the page went to sleep.
        if tab.page.is_none() || previous.is_some_and(|p| p.info.revision != info.revision) {
            self.cursor.clear(id);
        }
        self.tabs.lock().unwrap().insert(id.to_owned(), tab);
        if let Some(event) = started {
            sender.event(id, event).await?;
        }
        let previous_info = previous.map(|tab| &tab.info);
        // Only a commit past the app navigation's baseline is its own; an
        // earlier commit still queued here is not.
        let initiator = {
            let mut marks = self.person_navigations.lock().unwrap();
            let committed = previous_info.is_none_or(|p| p.revision != info.revision);
            let baseline = marks.get(id).copied().flatten();
            let ours = committed && baseline.is_some_and(|b| native_revision > b);
            if ours {
                marks.remove(id);
            }
            ours.then_some(Initiator::Person)
        };
        publish(sender, id, &info, previous_info, initiator).await?;
        if let Some(event) = ended {
            sender.event(id, event).await?;
        }
        Ok(())
    }
}

/// The load events between what the service last saw and `tab`: a newer
/// load, or one on a page the service has not seen, starts, and a load
/// that has since settled ends. Forwarded calls report no load progress,
/// so these are the only load events a hosted tab produces.
fn load_events(
    tab: &HostedTab,
    previous: Option<&HostedTab>,
) -> (Option<HostEvent>, Option<HostEvent>) {
    let load = &tab.load;
    if load.id == 0 {
        return (None, None);
    }
    let started =
        tab.page.is_some() && previous.is_none_or(|p| p.page != tab.page || p.load.id != load.id);
    let was_running =
        previous.is_some_and(|p| p.load.id == load.id && p.load.phase == LoadPhase::Running);
    let ended = match load.phase {
        LoadPhase::Running => None,
        _ if !started && !was_running => None,
        LoadPhase::Finished => Some(HostEvent::LoadState {
            state: LoadState::Complete,
        }),
        LoadPhase::Failed => Some(HostEvent::NavigationFailed {
            url: load.url.clone(),
        }),
    };
    (
        started.then(|| HostEvent::NavigationStarted {
            url: load.url.clone(),
        }),
        ended,
    )
}

async fn finish_load<T, Reply>(
    answer: impl Future<Output = clast_browser_sdk::Result<()>>,
    mut requests: mpsc::UnboundedReceiver<T>,
    mut reply: impl FnMut(T) -> Reply,
) -> clast_browser_sdk::Result<()>
where
    Reply: Future<Output = clast_browser_sdk::Result<()>>,
{
    tokio::pin!(answer);
    loop {
        tokio::select! {
            // Poll the load first so its AppKit work is queued before a stop.
            biased;
            result = &mut answer => {
                requests.close();
                result?;
                break;
            }
            Some(request) = requests.recv() => {
                let replying = reply(request);
                tokio::pin!(replying);
                tokio::select! {
                    biased;
                    result = &mut answer => {
                        // Both paths publish under the same lock. Keep the
                        // load running even while a reply waits for the lock.
                        requests.close();
                        result?;
                        replying.await?;
                        break;
                    }
                    result = &mut replying => result?,
                }
            }
        }
    }
    // Settle calls already accepted by this load before advancing its queue.
    while let Ok(request) = requests.try_recv() {
        reply(request).await?;
    }
    Ok(())
}

fn is_load(op: &HostOp) -> bool {
    matches!(
        op,
        HostOp::Navigate { .. } | HostOp::Back | HostOp::Forward | HostOp::Reload
    )
}

/// A wire mouse event as the WebKit engine's.
fn mouse(event: MouseEvent) -> Mouse {
    match event {
        MouseEvent::Move { x, y, held } => Mouse::Move { at: [x, y], held },
        MouseEvent::Down { x, y } => Mouse::Down([x, y]),
        MouseEvent::Up { x, y } => Mouse::Up([x, y]),
        MouseEvent::Wheel {
            x,
            y,
            delta_x,
            delta_y,
        } => Mouse::Wheel([x, y], [delta_x, delta_y]),
    }
}

/// A dispatched mouse event as the agent cursor shows it.
fn pointer(event: MouseEvent) -> Pointer {
    match event {
        MouseEvent::Move { x, y, held: true } => Pointer::Drag([x, y]),
        MouseEvent::Move { x, y, held: false } | MouseEvent::Wheel { x, y, .. } => {
            Pointer::Move([x, y])
        }
        MouseEvent::Down { x, y } => Pointer::Press([x, y]),
        MouseEvent::Up { x, y } => Pointer::Release([x, y]),
    }
}

fn engine_cookie(cookie: &SiteCookie) -> Cookie {
    Cookie {
        name: cookie.name.clone(),
        value: cookie.value.clone(),
        domain: cookie.domain.clone(),
        path: cookie.path.clone(),
        expires: cookie.expires,
        secure: cookie.secure,
        http_only: cookie.http_only,
        same_site: cookie.same_site.map(|policy| match policy {
            CookieSameSite::Strict => SameSite::Strict,
            CookieSameSite::Lax => SameSite::Lax,
            CookieSameSite::None => SameSite::None,
        }),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn set_markers_clears_a_sleeping_tab_and_rebases_a_live_revision() {
        let mut tab = hosted(None, 0, LoadPhase::Finished);
        let mut call = HostCall {
            id: 1,
            tab: "t1".into(),
            revision: None,
            deadline_unix_ms: u64::MAX,
            remaining_ms: 60_000,
            received: std::time::Instant::now(),
            deadline_mono_ms: None,
            grant: None,
            call: HostOp::SetMarkers {
                markers: Vec::new(),
            },
        };
        let empty = tab
            .set_markers(&call, &[], |_, _, _| async {
                panic!("clearing a sleeping tab must not call the engine")
            })
            .await
            .unwrap();
        assert_eq!(
            empty,
            HostResult::Markers {
                drawn: vec![],
                hidden: vec![]
            }
        );
        tab.page = Some(TabId("view-1".into()));
        call.revision = Some(7);
        let markers = [MarkerTarget {
            note: "n1".into(),
            r#ref: "e7".into(),
            ..MarkerTarget::default()
        }];
        let outcome = tab
            .set_markers(&call, &markers, |page, revision, targets| async move {
                assert_eq!(page.0, "view-1");
                assert_eq!(revision, Some(3));
                assert_eq!(targets[0].r#ref, "e7");
                Ok(MarkerPlacement {
                    drawn: vec![targets[0].note.clone()],
                    hidden: vec![],
                })
            })
            .await
            .unwrap();
        assert_eq!(
            outcome,
            HostResult::Markers {
                drawn: vec!["n1".into()],
                hidden: vec![]
            }
        );
    }

    #[tokio::test]
    async fn stop_and_completed_load_keep_polling_while_publishing() {
        let updates = AsyncMutex::new(());
        let (stop, stops) = mpsc::unbounded_channel();
        let (stop_entered, publishing) = oneshot::channel();
        let load = async {
            let _publishing = updates.lock().await;
            // The engine has returned. Hold the publication guard until Stop
            // enters, as when a HostSender write has yielded.
            stop.send(stop_entered).unwrap();
            publishing.await.unwrap();
            Ok(())
        };
        let run = finish_load(load, stops, |entered: oneshot::Sender<()>| async {
            entered.send(()).unwrap();
            let _publishing = updates.lock().await;
            Ok(())
        });
        tokio::time::timeout(std::time::Duration::from_secs(1), run)
            .await
            .expect("Stop blocked publication of the completed load")
            .unwrap();
    }

    #[test]
    fn a_close_ends_the_load_that_runs_but_not_ahead_of_an_open() {
        let call = |id, remaining_ms, call| {
            ViewWork::Call(HostCall {
                id,
                tab: "t1".into(),
                revision: None,
                deadline_unix_ms: u64::MAX,
                remaining_ms,
                received: std::time::Instant::now(),
                deadline_mono_ms: None,
                grant: None,
                call,
            })
        };
        let loading = || {
            let (ends, comes) = oneshot::channel();
            let queue = TabQueue {
                close: Some(ends),
                ..TabQueue::default()
            };
            (queue, comes)
        };
        let (mut queue, mut comes) = loading();
        queue.push(call(1, 0, HostOp::CloseTab));
        assert!(comes.try_recv().is_err(), "it came too late");
        queue.push(call(2, 60_000, HostOp::Console));
        queue.push(call(3, 60_000, HostOp::CloseTab));
        assert_eq!(comes.try_recv().unwrap().id, 3);

        // The open would make a view after the tab closed.
        let (mut queue, mut comes) = loading();
        queue.push(call(1, 60_000, HostOp::OpenTab { url: None }));
        queue.push(call(2, 60_000, HostOp::CloseTab));
        assert!(comes.try_recv().is_err(), "it went ahead of the open");
        assert!(queue.waiting_close().is_none());
        queue.pending.pop_front();
        assert_eq!(queue.waiting_close().unwrap().id, 2);
    }

    #[test]
    fn a_woken_tab_keeps_as_much_as_one_view() {
        let earlier: Vec<_> = (0..RECORDS_KEPT).collect();
        assert_eq!(newest(&earlier, Vec::new()), earlier);
        let kept = newest(&earlier, vec![RECORDS_KEPT, RECORDS_KEPT + 1]);
        assert_eq!(kept, (2..RECORDS_KEPT + 2).collect::<Vec<_>>());
    }

    fn hosted(page: Option<&str>, id: u64, phase: LoadPhase) -> HostedTab {
        HostedTab {
            page: page.map(|page| TabId(page.into())),
            viewport: None,
            still: None,
            logged: Arc::default(),
            passwords: Arc::default(),
            requested: Arc::default(),
            asleep_log: 0,
            info: TabInfo {
                url: "about:blank".into(),
                title: "Before navigation".into(),
                revision: 7,
                can_go_back: false,
                can_go_forward: false,
                opener: None,
            },
            load: LoadStatus {
                id,
                url: format!("https://example.test/{id}"),
                phase,
            },
            base: 4,
            sequence: 1,
        }
    }

    fn names(events: (Option<HostEvent>, Option<HostEvent>)) -> Vec<String> {
        [events.0, events.1]
            .into_iter()
            .flatten()
            .map(|event| match event {
                HostEvent::NavigationStarted { url } => format!("started {url}"),
                HostEvent::LoadState { .. } => "complete".into(),
                HostEvent::NavigationFailed { url } => format!("failed {url}"),
                other => format!("{other:?}"),
            })
            .collect()
    }

    #[test]
    fn load_events_follow_the_load_status() {
        use LoadPhase::{Failed, Finished, Running};
        let page = Some("view-1");
        let running = hosted(page, 2, Running);
        // A start, then its end once settled; nothing repeats.
        let previous = hosted(page, 1, Finished);
        assert_eq!(
            names(load_events(&running, Some(&previous))),
            ["started https://example.test/2"]
        );
        assert!(names(load_events(&running, Some(&running))).is_empty());
        let finished = hosted(page, 2, Finished);
        assert_eq!(names(load_events(&finished, Some(&running))), ["complete"]);
        assert!(names(load_events(&finished, Some(&finished))).is_empty());
        assert_eq!(
            names(load_events(&hosted(page, 2, Failed), Some(&running))),
            ["failed https://example.test/2"]
        );
        // Lost updates: a load that started and ended unseen still pairs.
        assert_eq!(
            names(load_events(&hosted(page, 3, Finished), Some(&running))),
            ["started https://example.test/3", "complete"]
        );
        // Sleep settles the running load without a new start; a woken page
        // starts again even when its native load IDs restart.
        let asleep = hosted(None, 2, Failed);
        assert_eq!(
            names(load_events(&asleep, Some(&running))),
            ["failed https://example.test/2"]
        );
        assert_eq!(
            names(load_events(
                &hosted(Some("view-2"), 2, Finished),
                Some(&asleep)
            )),
            ["started https://example.test/2", "complete"]
        );
        assert!(names(load_events(&hosted(page, 0, Finished), None)).is_empty());
    }

    #[test]
    fn successful_mutation_survives_failed_metadata_refresh() {
        let tab = hosted(Some("view-1"), 0, LoadPhase::Finished);
        let answer = Answer::after_page_call(
            &tab,
            HostResult::Done,
            None,
            Err(EngineError::Timeout("read tab info".into())),
        )
        .unwrap();
        assert!(matches!(answer.outcome, HostResult::Done));
        assert_eq!(answer.revision, 7);
        let state = answer.state.unwrap();
        assert_eq!(state.page, tab.page);
        assert_eq!(state.info.title, tab.info.title);
    }
}
