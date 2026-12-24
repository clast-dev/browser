//! Serves one of the person's Chromium tabs to the service while it is
//! shared (#566). The window keeps the browser and passes the service's
//! calls on, so the page never moves or reloads, and the service knows of no
//! tab but this one and those its pages open from now on.

use std::collections::{HashMap, HashSet, VecDeque};
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, Weak};
use std::time::Duration;

use base64::{Engine as _, engine::general_purpose::STANDARD};
use clast_browser_engine::{
    Area as EngineArea, Capability, Context, EngineError, HeldKey, InspectOptions, InspectTarget,
    LoadState as EngineLoad, PointFrame, Result as EngineResult, TabEvent, TabEventKind, TabId,
    TabInfo, UploadFile, checking_start,
};
use clast_browser_engine_chromium::Mouse;
use clast_browser_sdk::host::{
    Host, HostCall, HostCalls, HostElementShot, HostEvent, HostFile, HostOp, HostResult,
    HostSender, MouseEvent,
};
use clast_browser_sdk::{Area, Initiator, LoadState, Result, Tab, Target};
use tokio::sync::{Mutex as AsyncMutex, broadcast};
use tokio::task::JoinSet;

use super::PersonalContext;
use crate::wire::{
    brief_traffic, console_message, engine_traffic_point, error_body, host_dialog, network_request,
    publish, request_details, response_body, traffic_point,
};

/// What a shared tab can do. Not in it: the viewport, which is the window's.
/// `open` is for listing and closing tabs; the host opens none in the
/// person's profile.
const CAPABILITIES: &[Capability] = &[
    Capability::Open,
    Capability::Navigate,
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
    Capability::Pointer,
    Capability::Dialogs,
    Capability::Screenshot,
    Capability::Console,
    Capability::Network,
    Capability::RequestDetails,
    Capability::ResponseBody,
    Capability::Traffic,
    Capability::Locate,
    Capability::Describe,
    Capability::Inspect,
];

/// How long before a call's deadline the host stops waiting for Chromium, so
/// its reply still reaches the service in time.
const REPLY_MARGIN: Duration = Duration::from_millis(500);

/// How long one read of a tab's address and title may take. The browser
/// answers it, not the page.
const READ_WITHIN: Duration = Duration::from_secs(2);

/// The host of one shared tab's workspace.
pub struct TabHost {
    calls: HostCalls,
    shared: Arc<Shared>,
}

struct Shared {
    context: Arc<PersonalContext>,
    sender: HostSender,
    root: TabId,
    /// Out of the share's reach: open before it, or given up since.
    others: Mutex<HashSet<TabId>>,
    pages: Mutex<HashMap<TabId, Page>>,
    /// Names this share among those of the window.
    id: u64,
    /// An agent has the tabs, and so answers their dialogs.
    claimed: Mutex<bool>,
    /// The engine's events not yet told. Everything the service hears of a
    /// tab, replies included, goes out under this lock, in one order.
    delivery: AsyncMutex<broadcast::Receiver<TabEvent>>,
}

/// What the service was last told of a tab.
#[derive(Default)]
struct Page {
    /// Opened before the current code was made, or from such a tab: the
    /// agent that claims it does not reach the tab.
    beyond: bool,
    /// The person took it over.
    held: bool,
    info: Option<TabInfo>,
    dialog: Option<u64>,
    /// How many dialogs it was told of.
    dialogs: u64,
    upload: Option<Upload>,
}

struct Upload {
    id: u64,
    /// The bytes received of each file.
    files: Vec<Vec<u8>>,
}

fn locked<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|e| e.into_inner())
}

/// The service's id of `page`.
fn name(page: &TabId) -> String {
    format!("p-{}", page.0)
}

/// Whether the window's own address field would open `url` too. Not among
/// those: files, and pages of Chromium itself, whose settings are those of
/// the person's whole profile.
fn is_web(url: &str) -> bool {
    let scheme = url.split_once(':').map(|(scheme, _)| scheme);
    let web = |s: &str| s.eq_ignore_ascii_case("http") || s.eq_ignore_ascii_case("https");
    scheme.is_some_and(web) || url == "about:blank"
}

fn unknown(tab: &str) -> EngineError {
    EngineError::UnknownTab(tab.to_owned())
}

impl TabHost {
    /// Attaches as the host of the workspace `token` reaches and tells it of
    /// `page`.
    pub async fn connect(
        context: Arc<PersonalContext>,
        page: &TabId,
        socket: &Path,
        token: &str,
    ) -> Result<Self> {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        // Before the tabs are listed, so none opens unseen in between.
        let events = context.0.events().map_err(engine_error)?;
        let listed = context.0.list_tabs().await.map_err(engine_error)?;
        let open = listed.iter().any(|(id, _)| id == page);
        let others = listed
            .into_iter()
            .map(|(id, _)| id)
            .filter(|id| id != page)
            .collect();
        let capabilities: Vec<&str> = CAPABILITIES
            .iter()
            .map(|c| c.name())
            .chain(["pointer_hold"])
            .collect();
        let (calls, sender) = Host::connect(socket, token, "chromium", &capabilities).await?;
        // Only now: the workspace ends with its host's connection.
        if !open {
            return Err(engine_error(unknown(&page.0)));
        }
        let shared = Arc::new(Shared {
            context,
            sender,
            root: page.clone(),
            others: Mutex::new(others),
            pages: Mutex::default(),
            id: NEXT.fetch_add(1, Ordering::Relaxed),
            claimed: Mutex::new(false),
            delivery: AsyncMutex::new(events),
        });
        shared.announce(page, None).await?;
        Ok(Self { calls, shared })
    }

    /// The shared tab, as the service names it.
    pub fn tab(&self) -> Tab {
        Tab(name(&self.shared.root))
    }

    /// The view on what is served, for while [`TabHost::serve`] runs.
    pub fn pages(&self) -> Pages {
        Pages(self.shared.clone())
    }

    /// Answers the service's calls until the shared tab closes or the
    /// service hangs up. Dropping it stops what runs; [`Pages::release`]
    /// lets go of what an agent held.
    pub async fn serve(&mut self) -> Result<()> {
        let shared = self.shared.clone();
        let mut wake = shared.delivery.lock().await.resubscribe();
        // A tab's calls run in the order they came.
        let mut queues = HashMap::<String, VecDeque<HostCall>>::new();
        let mut running = JoinSet::new();
        let start = |running: &mut JoinSet<_>, call: HostCall, queued: bool| {
            let shared = shared.clone();
            running.spawn(async move {
                let tab = queued.then(|| call.tab.clone());
                (tab, shared.answer(call).await)
            });
        };
        shared.flush().await?;
        while shared.serves(&shared.root) {
            tokio::select! {
                call = self.calls.next_call() => {
                    let Some(call) = call? else { return Ok(()) };
                    // A stop, and the traffic read that goes with it, must
                    // not wait for the load they are about.
                    if matches!(call.call, HostOp::Stop | HostOp::TrafficPoint) {
                        start(&mut running, call, false);
                    } else if let Some(queue) = queues.get_mut(&call.tab) {
                        queue.push_back(call);
                    } else {
                        queues.insert(call.tab.clone(), VecDeque::new());
                        start(&mut running, call, true);
                    }
                }
                heard = wake.recv() => match heard {
                    Err(broadcast::error::RecvError::Closed) => return Ok(()),
                    _ => shared.flush().await?,
                },
                Some(done) = running.join_next() => {
                    let (tab, answered) = done
                        .map_err(|e| clast_browser_sdk::Error::Protocol(e.to_string()))?;
                    answered?;
                    let Some(tab) = tab else { continue };
                    match queues.get_mut(&tab).and_then(VecDeque::pop_front) {
                        Some(next) => start(&mut running, next, true),
                        None => drop(queues.remove(&tab)),
                    }
                }
            }
        }
        Ok(())
    }
}

/// The tabs a [`TabHost`] serves.
#[derive(Clone)]
pub struct Pages(Arc<Shared>);

/// Tells whether a share has a page, and keeps nothing of the share alive:
/// the workspace ends once the last [`Pages`] is gone.
pub struct Served(Weak<Shared>);

impl Served {
    pub fn has(&self, page: &TabId) -> bool {
        (self.0.upgrade()).is_some_and(|shared| shared.serves(page))
    }
}

impl Pages {
    pub fn served(&self) -> Served {
        Served(Arc::downgrade(&self.0))
    }

    /// The service's id of `page`, if it is served.
    pub fn tab(&self, page: &TabId) -> Option<Tab> {
        self.0.serves(page).then(|| Tab(name(page)))
    }

    /// The page the service calls `tab`.
    pub fn page(&self, tab: &Tab) -> Option<TabId> {
        self.0.page(&tab.0)
    }

    /// Tells the service of every tab opened so far and holds back what
    /// follows, for a new code to be made meanwhile.
    pub async fn settled(&self) -> Result<Settled<'_>> {
        let mut events = self.0.delivery.lock().await;
        self.0.drain(&mut events).await?;
        Ok(Settled {
            shared: &self.0,
            _events: events,
        })
    }

    /// Takes `page` out of this share for good, so that another can have it.
    /// The shared tab itself stays.
    pub async fn give_up(&self, page: &TabId) -> Result<()> {
        let mut events = self.0.delivery.lock().await;
        self.0.drain(&mut events).await?;
        if *page == self.0.root || !self.0.serves(page) {
            return Ok(());
        }
        locked(&self.0.others).insert(page.clone());
        self.0.let_go(page).await
    }

    /// The pages in reach of an agent that claims the code.
    pub fn list(&self) -> Vec<TabId> {
        let pages = locked(&self.0.pages);
        let reached = pages.iter().filter(|(_, known)| !known.beyond);
        reached.map(|(page, _)| page.clone()).collect()
    }

    /// The person takes `page`, or has given it back: from now on no agent's
    /// load starts in it, also one that waits for its turn.
    pub fn hold(&self, page: &TabId, held: bool) {
        self.0.with(page, |known| known.held = held);
    }

    /// Says whether an agent `claimed` the code and which pages the person
    /// `held` back. The agent answers the dialogs of the others; those of a
    /// page it no longer has the window dismisses, an open one now.
    pub async fn agent_has(&self, claimed: bool, held: &HashSet<TabId>) {
        *locked(&self.0.claimed) = claimed;
        for page in &self.list() {
            let leave = claimed && !held.contains(page);
            if (self.0.context).leave_dialogs(page, self.0.id, leave) {
                let _ = self.0.context.dismiss_dialog(page).await;
            }
        }
    }

    /// Ends the share once nothing runs: the service forgets the tabs, and
    /// what an agent held in them is let go of.
    pub async fn release(&self) {
        self.agent_has(false, &HashSet::new()).await;
        let served: Vec<TabId> = locked(&self.0.pages).keys().cloned().collect();
        for page in &served {
            let _ = self.0.let_go(page).await;
        }
    }
}

/// The moment a code is made for, from [`Pages::settled`].
pub struct Settled<'a> {
    shared: &'a Shared,
    _events: tokio::sync::MutexGuard<'a, broadcast::Receiver<TabEvent>>,
}

impl Settled<'_> {
    /// The tabs the service was told of, by its names.
    pub fn told(&self) -> Vec<Tab> {
        let pages = locked(&self.shared.pages);
        pages.keys().map(|page| Tab(name(page))).collect()
    }

    /// The code was made: whoever claims it reaches the shared tab and what
    /// its pages open from now on.
    pub fn copied(self) {
        for (page, known) in locked(&self.shared.pages).iter_mut() {
            known.beyond = *page != self.shared.root;
        }
    }
}

fn engine_error(error: EngineError) -> clast_browser_sdk::Error {
    clast_browser_sdk::Error::Service(error_body(error))
}

impl Shared {
    fn serves(&self, page: &TabId) -> bool {
        locked(&self.pages).contains_key(page)
    }

    fn page(&self, tab: &str) -> Option<TabId> {
        let page = TabId(tab.strip_prefix("p-")?.to_owned());
        self.serves(&page).then_some(page)
    }

    /// Runs `with` on what the service knows of `page`, unless it closed.
    fn with<T>(&self, page: &TabId, with: impl FnOnce(&mut Page) -> T) -> Option<T> {
        locked(&self.pages).get_mut(page).map(with)
    }

    async fn announce(&self, page: &TabId, opener: Option<&TabId>) -> Result<()> {
        let beyond = opener.is_some_and(|opener| {
            let known = self.with(opener, |known| known.beyond);
            known.unwrap_or_default()
        });
        let known = Page {
            beyond,
            ..Page::default()
        };
        locked(&self.pages).insert(page.clone(), known);
        if !beyond && *locked(&self.claimed) {
            self.context.leave_dialogs(page, self.id, true);
        }
        let opened = HostEvent::Opened {
            opener: opener.map(name),
        };
        self.sender.event(&name(page), opened).await?;
        self.tell(page).await?;
        let state = match self.context.0.loading(page).await {
            Ok(true) => LoadState::Loading,
            _ => LoadState::Complete,
        };
        let loaded = HostEvent::LoadState { state };
        self.sender.event(&name(page), loaded).await
    }

    async fn flush(&self) -> Result<()> {
        let mut events = self.delivery.lock().await;
        self.drain(&mut events).await
    }

    /// Tells the service of the events that came so far.
    async fn drain(&self, events: &mut broadcast::Receiver<TabEvent>) -> Result<()> {
        use broadcast::error::TryRecvError;
        // Bounded by what is queued now: a page that changes all the time
        // must not hold up a reply.
        for _ in 0..events.len() {
            match events.try_recv() {
                Ok(event) => self.relay(event).await?,
                Err(TryRecvError::Lagged(_)) => self.catch_up().await?,
                Err(_) => break,
            }
        }
        Ok(())
    }

    async fn relay(&self, TabEvent { tab: page, kind }: TabEvent) -> Result<()> {
        if !self.serves(&page) {
            if matches!(kind, TabEventKind::Opened) {
                self.adopt(&page).await?;
            }
            return Ok(());
        }
        let tab = name(&page);
        match kind {
            TabEventKind::Closed => self.closed(&page).await,
            // One that committed or failed already is past; the service
            // would wait for it for ever.
            TabEventKind::NavigationStarted { url } => {
                if matches!(self.context.0.opening(&page).await, Ok(true)) {
                    let started = HostEvent::NavigationStarted { url };
                    self.sender.event(&tab, started).await?;
                }
                Ok(())
            }
            TabEventKind::NavigationFailed { url } => {
                let failed = HostEvent::NavigationFailed { url };
                self.sender.event(&tab, failed).await
            }
            TabEventKind::Load(state) => {
                self.tell(&page).await?;
                let state = match state {
                    EngineLoad::Loading => LoadState::Loading,
                    EngineLoad::Interactive => LoadState::Interactive,
                    EngineLoad::Complete => LoadState::Complete,
                };
                let loaded = HostEvent::LoadState { state };
                self.sender.event(&tab, loaded).await
            }
            TabEventKind::NavigationCommitted { .. }
            | TabEventKind::UrlChanged { .. }
            | TabEventKind::TitleChanged { .. }
            | TabEventKind::Missed
            | TabEventKind::DialogOpened(_)
            | TabEventKind::DialogClosed => self.tell(&page).await,
            _ => Ok(()),
        }
    }

    /// Serves `page` too if a served one opened it since the share.
    async fn adopt(&self, page: &TabId) -> Result<()> {
        if locked(&self.others).contains(page) {
            return Ok(());
        }
        let opener = self.read(page).await.and_then(|info| info.opener);
        match opener {
            Some(opener) if self.serves(&opener) => self.announce(page, Some(&opener)).await,
            _ => Ok(()),
        }
    }

    /// Reads every tab again after events were lost.
    async fn catch_up(&self) -> Result<()> {
        let Ok(listed) = self.context.0.list_tabs().await else {
            return Ok(());
        };
        let open: HashSet<TabId> = listed.into_iter().map(|(page, _)| page).collect();
        let served: Vec<TabId> = locked(&self.pages).keys().cloned().collect();
        for page in &served {
            if open.contains(page) {
                self.tell(page).await?;
            } else {
                self.closed(page).await?;
            }
        }
        let mut new: Vec<_> = open.iter().filter(|page| !served.contains(page)).collect();
        // A tab's opener is adopted before the tab.
        loop {
            let left = new.len();
            for page in &new {
                self.adopt(page).await?;
            }
            new.retain(|page| !self.serves(page));
            if new.is_empty() || new.len() == left {
                return Ok(());
            }
        }
    }

    /// The service forgets `page`, and what an agent held in it is released.
    async fn let_go(&self, page: &TabId) -> Result<()> {
        let _ = self.release_pointer(page).await;
        let _ = self.context.0.release_keys(page).await;
        self.closed(page).await
    }

    async fn closed(&self, page: &TabId) -> Result<()> {
        self.context.leave_dialogs(page, self.id, false);
        if locked(&self.pages).remove(page).is_none() {
            return Ok(());
        }
        self.sender.event(&name(page), HostEvent::Closed).await
    }

    async fn read(&self, page: &TabId) -> Option<TabInfo> {
        let read = tokio::time::timeout(READ_WITHIN, self.context.0.tab_info(page)).await;
        read.ok()?.ok()
    }

    /// Tells the service what changed in `page` since it last heard: its
    /// document, address, title and dialog.
    async fn tell(&self, page: &TabId) -> Result<()> {
        let tab = name(page);
        // A document's commit goes before a dialog it opened, and ends the
        // dialog of the document before.
        if let Some(info) = self.read(page).await {
            let Some(previous) = self.with(page, |known| known.info.clone()) else {
                return Ok(());
            };
            // The person opened what the tab shows when they share it.
            let shared = previous.is_none() && *page == self.root;
            let initiator = shared.then_some(Initiator::Person);
            publish(&self.sender, &tab, &info, previous.as_ref(), initiator).await?;
            self.with(page, |known| known.info = Some(info));
        }
        let Ok(dialog) = self.context.0.identified_dialog(page).await else {
            return Ok(());
        };
        let open = dialog.as_ref().map(|(id, _)| *id);
        let told = self.with(page, |known| known.dialog).flatten();
        if open == told {
            return Ok(());
        }
        if told.is_some() {
            self.sender.event(&tab, HostEvent::DialogClosed).await?;
        }
        if let Some((_, dialog)) = dialog {
            let dialog = host_dialog(dialog);
            let opened = HostEvent::DialogOpened { dialog };
            self.sender.event(&tab, opened).await?;
        }
        self.with(page, |known| {
            known.dialog = open;
            known.dialogs += u64::from(open.is_some());
        });
        Ok(())
    }

    async fn answer(self: Arc<Self>, call: HostCall) -> Result<()> {
        // The service forgot the call; it hears of what follows by event.
        if call.expired() {
            return Ok(());
        }
        let page = self.page(&call.tab);
        let dialogs = |page: &TabId| self.with(page, |known| known.dialogs);
        let before = page.as_ref().and_then(dialogs);
        // Answered within the call's own deadline, even when Chromium takes
        // longer: a host that stays silent past it is dropped.
        let left = call.left().saturating_sub(REPLY_MARGIN);
        // The service lets no load start once the person has the page. One
        // that waited its turn meanwhile, here or in Chromium, must not
        // start either.
        let (shared, tab) = (self.clone(), page.clone());
        let free = move || {
            let held = tab.as_ref().and_then(|page| shared.with(page, |p| p.held));
            if held.unwrap_or_default() {
                let refused = "a person took over this tab";
                return Err(EngineError::UnderHumanControl(refused.into()));
            }
            Ok(())
        };
        let ran = checking_start(free, self.run(&call, page.as_ref()));
        let ran = tokio::time::timeout(left, ran).await;
        let result = ran.unwrap_or_else(|_| {
            let late = "Chromium did not finish within the call's time";
            Err(EngineError::Timeout(late.into()))
        });
        let mut events = self.delivery.lock().await;
        self.drain(&mut events).await?;
        let mut revision = 0;
        if let Some(page) = &page {
            if matches!((&call.call, &result), (HostOp::CloseTab, Ok(_))) {
                // The service closes the tab with this reply.
                self.context.leave_dialogs(page, self.id, false);
                locked(&self.pages).remove(page);
            } else {
                self.tell(page).await?;
            }
            let known = |known: &mut Page| known.info.as_ref().map(|info| info.revision);
            revision = self.with(page, known).flatten().unwrap_or(0);
            // The service takes the answer for this call's dialog only if it
            // heard of one meanwhile, even one that is gone already.
            if let Err(EngineError::DialogOpened(dialog)) = &result
                && dialogs(page) == before
            {
                let dialog = host_dialog(dialog.clone());
                for event in [HostEvent::DialogOpened { dialog }, HostEvent::DialogClosed] {
                    self.sender.event(&call.tab, event).await?;
                }
            }
        }
        match result {
            Ok((outcome, captured)) => {
                let revision = captured.unwrap_or(revision);
                self.sender.reply(call.id, revision, Ok(outcome)).await
            }
            Err(error @ EngineError::DialogOpen(_)) => {
                let error = error_body(error);
                self.sender.refuse(call.id, revision, error).await
            }
            Err(error) => {
                let error = error_body(error);
                self.sender.reply(call.id, revision, Err(error)).await
            }
        }
    }

    /// Runs `call`; the revision is that of the document a read captured.
    async fn run(
        &self,
        call: &HostCall,
        page: Option<&TabId>,
    ) -> EngineResult<(HostResult, Option<u64>)> {
        let done = Ok((HostResult::Done, None));
        let page = match (&call.call, page) {
            // Safe to repeat, also for a tab that is gone.
            (HostOp::ReleaseKeys | HostOp::ReleasePointer, None) => return done,
            (HostOp::OpenTab { .. }, _) => {
                return Err(EngineError::Unsupported(Capability::Open));
            }
            (_, page) => page.ok_or_else(|| unknown(&call.tab))?,
        };
        let ctx = &self.context.0;
        if let Some(expected) = call.revision
            && ctx.tab_info(page).await?.revision != expected
        {
            return Err(EngineError::StaleRevision("the page changed".into()));
        }
        let mut captured = None;
        let outcome = match &call.call {
            HostOp::Navigate { url } if !is_web(url) => {
                let refused = "a shared tab opens only http and https addresses";
                return Err(EngineError::Engine(refused.into()));
            }
            HostOp::Navigate { url } => ctx.navigate(page, url).await.map(|()| HostResult::Done)?,
            HostOp::Back => ctx.back(page).await.map(|()| HostResult::Done)?,
            HostOp::Forward => ctx.forward(page).await.map(|()| HostResult::Done)?,
            HostOp::Reload => ctx.reload(page).await.map(|()| HostResult::Done)?,
            HostOp::Stop => ctx.stop(page).await.map(|()| HostResult::Done)?,
            HostOp::CloseTab => ctx.close_tab(page).await.map(|()| HostResult::Done)?,
            HostOp::Snapshot {
                root,
                show_revealed_passwords,
            } => {
                let revealed = show_revealed_passwords.unwrap_or_default();
                let snapshot = match (revealed, root.as_deref()) {
                    (true, root) => ctx.snapshot_with_revealed_passwords(page, root).await?,
                    (false, Some(root)) => ctx.snapshot_root(page, root).await?,
                    (false, None) => ctx.snapshot(page).await?,
                };
                captured = Some(snapshot.revision);
                HostResult::Snapshot {
                    url: snapshot.url,
                    content: snapshot.text,
                }
            }
            HostOp::Click { r#ref } => ctx.click(page, r#ref).await.map(|()| HostResult::Done)?,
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
            HostOp::ReleaseKeys => ctx.release_keys(page).await.map(|()| HostResult::Done)?,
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
                upload,
                count,
                file,
                data,
                ..
            } => {
                self.keep_chunk(page, *upload, *count, *file, data)?;
                HostResult::Done
            }
            HostOp::Upload {
                r#ref,
                upload,
                files,
            } => {
                let files = self.uploaded(page, *upload, files)?;
                ctx.upload(page, r#ref, &files).await?;
                HostResult::Done
            }
            HostOp::UploadDiscard { upload } => {
                self.with(page, |known| {
                    known.upload.take_if(|kept| kept.id == *upload);
                });
                HostResult::Done
            }
            HostOp::AnswerDialog { accept, text } => {
                // Meant for the dialog the service was told of, not for one
                // that replaced it since.
                let told = self.with(page, |known| known.dialog).flatten();
                let told = told.ok_or_else(|| EngineError::NoDialog(call.tab.clone()))?;
                ctx.answer_identified_dialog(page, told, *accept, text.as_deref())
                    .await?;
                HostResult::Done
            }
            HostOp::Screenshot { area } => {
                let area = match area {
                    Area::Viewport => EngineArea::Viewport,
                    Area::FullPage => EngineArea::FullPage,
                    Area::Element(r) => EngineArea::Element(r.clone()),
                    Area::Recording(r) => EngineArea::Recording(r.clone()),
                };
                let (shot, frame) = ctx.screenshot_with_frame(page, &area).await?;
                captured = Some(shot.revision);
                HostResult::Screenshot {
                    png_base64: STANDARD.encode(shot.png),
                    element: shot
                        .element
                        .zip(frame)
                        .map(|(element, frame)| HostElementShot {
                            pointer: element.pointer,
                            rect: frame.rect,
                            style: frame.style,
                            content: element.content,
                        }),
                    geometry: shot.geometry.map(|g| clast_browser_sdk::CaptureGeometry {
                        viewport: g.viewport,
                        crop: g.crop,
                        scale: g.scale,
                    }),
                }
            }
            HostOp::Console => {
                let log = ctx.console(page).await?;
                HostResult::Console {
                    messages: log.entries.into_iter().map(console_message).collect(),
                    missed_events: log.missed_events,
                }
            }
            HostOp::Network => {
                let log = ctx.network(page).await?;
                HostResult::Network {
                    requests: log.entries.into_iter().map(network_request).collect(),
                    missed_events: log.missed_events,
                }
            }
            HostOp::RequestDetails { request } => HostResult::RequestDetails {
                details: Box::new(request_details(ctx.request_details(page, request).await?)),
            },
            HostOp::ResponseBody { request, max_bytes } => {
                let max = usize::try_from(*max_bytes).unwrap_or(usize::MAX);
                HostResult::ResponseBody {
                    body: Box::new(response_body(ctx.response_body(page, request, max).await?)),
                }
            }
            HostOp::TrafficPoint => HostResult::TrafficPoint {
                point: traffic_point(ctx.traffic_point(page).await?),
            },
            HostOp::TrafficSince { since } => {
                let since = since.map(engine_traffic_point);
                let traffic = ctx.network_since(page, since).await?;
                let now = traffic
                    .now
                    .ok_or(EngineError::Unsupported(Capability::Traffic))?;
                let requests = traffic.recorded.entries.into_iter();
                HostResult::TrafficSince {
                    requests: requests.map(network_request).collect(),
                    now: traffic_point(now),
                    dropped: traffic.dropped,
                    navigated: traffic.navigated,
                    missed_events: traffic.recorded.missed_events,
                }
            }
            // The service applies its credential header predicate itself.
            HostOp::BriefTraffic => brief_traffic(ctx.brief_traffic(page, |_| true).await?, 0),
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
            HostOp::Place {
                r#ref,
                points,
                border,
                frac,
                scroll,
            } => {
                let frame = PointFrame {
                    border: *border,
                    frac: *frac,
                    ..PointFrame::default()
                };
                let placed = ctx.place(page, r#ref, points, frame, *scroll).await?;
                captured = Some(placed.revision);
                HostResult::Placed {
                    points: placed.points,
                    rect: placed.frame.rect,
                    style: placed.frame.style,
                }
            }
            HostOp::Mouse { event } => {
                self.mouse(page, *event).await?;
                HostResult::Done
            }
            HostOp::ReleasePointer => {
                self.release_pointer(page).await?;
                HostResult::Done
            }
            HostOp::Wake => HostResult::Done,
            other => return Err(EngineError::Unsupported(missing(other))),
        };
        Ok((outcome, captured))
    }

    async fn mouse(&self, page: &TabId, event: MouseEvent) -> EngineResult<()> {
        let event = match event {
            MouseEvent::Move { x, y, .. } => Mouse::Move([x, y]),
            MouseEvent::Down { x, y } => Mouse::Down([x, y]),
            MouseEvent::Up { x, y } => Mouse::Up([x, y]),
            MouseEvent::Wheel {
                x,
                y,
                delta_x,
                delta_y,
            } => Mouse::Wheel([x, y], [delta_x, delta_y]),
        };
        self.context.0.mouse(page, event).await
    }

    /// Releases a button an agent left down, outside the page, so that a drag
    /// ends without a drop.
    async fn release_pointer(&self, page: &TabId) -> EngineResult<()> {
        if !self.context.0.button_held(page).await? {
            return Ok(());
        }
        let out = [-1.0, -1.0];
        let _ = self.context.0.mouse(page, Mouse::Move(out)).await;
        self.context.0.mouse(page, Mouse::Up(out)).await
    }

    fn keep_chunk(
        &self,
        page: &TabId,
        id: u64,
        count: usize,
        file: usize,
        data: &str,
    ) -> EngineResult<()> {
        let refused = |why: &str| EngineError::Engine(format!("upload: {why}"));
        let bytes = STANDARD
            .decode(data)
            .map_err(|_| refused("a chunk is not base64"))?;
        let kept = self.with(page, |known| {
            // What an earlier upload left is dropped.
            if known.upload.as_ref().is_none_or(|kept| kept.id != id) {
                known.upload = Some(Upload {
                    id,
                    files: Vec::new(),
                });
            }
            let files = &mut known.upload.as_mut()?.files;
            if file >= count {
                return None;
            }
            // An empty file before this one has no chunk.
            files.resize(files.len().max(file + 1), Vec::new());
            files[file].extend(bytes);
            Some(())
        });
        kept.ok_or_else(|| unknown(&page.0))?
            .ok_or_else(|| refused("a chunk names a file past the last"))
    }

    fn uploaded(&self, page: &TabId, id: u64, files: &[HostFile]) -> EngineResult<Vec<UploadFile>> {
        let kept = self.with(page, |known| known.upload.take_if(|kept| kept.id == id));
        let mut kept = kept.flatten().map(|kept| kept.files).unwrap_or_default();
        // Nor have empty files at the end.
        kept.resize(files.len().max(kept.len()), Vec::new());
        let whole = kept.len() == files.len()
            && (kept.iter().zip(files)).all(|(bytes, file)| bytes.len() as u64 == file.size);
        if !whole {
            let short = "upload: the bytes received do not add up to the files";
            return Err(EngineError::Engine(short.into()));
        }
        Ok(kept
            .into_iter()
            .zip(files)
            .map(|(bytes, file)| UploadFile {
                name: file.name.clone(),
                mime: file.mime.clone(),
                bytes: bytes.into(),
            })
            .collect())
    }
}

/// The capability an operation this host does not run belongs to.
fn missing(op: &HostOp) -> Capability {
    match op {
        HostOp::SetViewport { .. } => Capability::SetViewport,
        HostOp::BindLogin { .. } | HostOp::FillLogin { .. } => Capability::FillLogin,
        HostOp::PickStart | HostOp::PickCancel => Capability::Pick,
        HostOp::SetMarkers { .. } => Capability::Markers,
        HostOp::FindAnchor { .. } => Capability::Anchor,
        HostOp::LookupAnchor { .. } => Capability::AnchorLookup,
        HostOp::SetOverlay { .. } | HostOp::ClearOverlay { .. } => Capability::Overlay,
        HostOp::SelectTab => Capability::SelectTab,
        HostOp::CopyCookies { .. } | HostOp::DeleteCookies { .. } => Capability::SiteCookies,
        _ => Capability::Drive,
    }
}
