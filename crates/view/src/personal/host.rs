//! Serves the person's Chromium tabs that they shared (#566) or annotated
//! (#352) to the service, in one workspace, as the window's WebKit tabs have
//! one. The window keeps the browser and passes the service's calls on, so a
//! page never moves or reloads. The service knows of no other tab but those
//! that a shared one opens.

use std::collections::{HashMap, HashSet, VecDeque};
use std::path::Path;
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

use base64::{Engine as _, engine::general_purpose::STANDARD};
use clast_browser_engine::passwords::token;
use clast_browser_engine::shown::traffic::{
    hide_body, hide_brief, hide_details, hide_message, hide_request, overlap,
};
use clast_browser_engine::shown::{hide_address, hide_described, hide_inspected, hide_shown};
use clast_browser_engine::{
    Area as EngineArea, Capability, Context, DriveInput, Driven, EngineError, HeldKey,
    InspectOptions, InspectTarget, LoadState as EngineLoad, PointFrame, Result as EngineResult,
    TabEvent, TabEventKind, TabId, TabInfo, UploadFile, checking_start,
};
use clast_browser_engine_chromium::Mouse;
use clast_browser_sdk::host::{
    Host, HostCall, HostCalls, HostElementShot, HostEvent, HostFile, HostHeld, HostOp, HostResult,
    HostSender, MouseEvent,
};
use clast_browser_sdk::{
    Area, Bounds, DriveInput as WireInput, Initiator, LoadState, Result, Tab, Target,
};
use tokio::sync::{Mutex as AsyncMutex, broadcast};
use tokio::task::JoinSet;

use super::PersonalContext;
use crate::wire::{
    brief_traffic, console_message, engine_markers, engine_traffic_point, error_body, host_dialog,
    network_request, publish, request_details, response_body, traffic_point,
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
    // For the person's notes. No agent of a tab may pick or drive.
    Capability::Drive,
    Capability::Pick,
    Capability::PickExtend,
    Capability::Markers,
    Capability::Anchor,
    Capability::AnchorLookup,
];

/// How long before a call's deadline the host stops waiting for Chromium, so
/// its reply still reaches the service in time.
const REPLY_MARGIN: Duration = Duration::from_millis(500);

/// How long one read of a tab's address and title may take. The browser
/// answers it, not the page.
const READ_WITHIN: Duration = Duration::from_secs(2);

/// How long the pages may take to drop the picker and the note markers.
const CLEAR_WITHIN: Duration = Duration::from_secs(2);

/// The host of the workspace of the person's tabs.
pub struct TabHost {
    calls: HostCalls,
    shared: Arc<Shared>,
}

struct Shared {
    context: Arc<PersonalContext>,
    sender: HostSender,
    /// Open and not served when a code was made, or let go of since: no code
    /// reaches them for the tab that opened them.
    others: Mutex<HashSet<TabId>>,
    pages: Mutex<HashMap<TabId, Page>>,
    /// The shared tabs that an agent has.
    claimed: Mutex<HashSet<TabId>>,
    /// The engine's events not yet told. Everything the service hears of a
    /// tab, replies included, goes out under this lock, in one order.
    delivery: AsyncMutex<broadcast::Receiver<TabEvent>>,
}

/// What the service was last told of a tab.
#[derive(Default)]
struct Page {
    /// The shared tabs whose agent reaches this one: itself, or one whose
    /// page opened it since its code was made.
    reach: HashSet<TabId>,
    /// The person annotated it, so it stays served without an agent.
    noted: bool,
    /// The person opened what it showed when it was first served.
    own: bool,
    /// The person took it over, or annotates it.
    held: bool,
    /// They pick an element, as far as the service knows.
    picking: Pick,
    /// How many agents lost it. What one of them asked for does not start.
    lost: u64,
    info: Option<TabInfo>,
    dialog: Option<u64>,
    /// How many dialogs it was told of.
    dialogs: u64,
    upload: Option<Upload>,
}

#[derive(Clone, Copy, Default, PartialEq)]
enum Pick {
    #[default]
    None,
    /// The page has no picker yet.
    Starting,
    Running,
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

/// What the service calls `page` while a [`TabHost`] serves it.
pub fn service_tab(page: &TabId) -> Tab {
    Tab(name(page))
}

/// Whether the window's own address field would open `url` too. Not among
/// those: files, and pages of Chromium itself, whose settings are those of
/// the person's whole profile.
fn is_web(url: &str) -> bool {
    let scheme = url.split_once(':').map(|(scheme, _)| scheme);
    let web = |s: &str| s.eq_ignore_ascii_case("http") || s.eq_ignore_ascii_case("https");
    scheme.is_some_and(web) || url == "about:blank"
}

/// Whether only an agent asks for `call`, and it changes the page. The
/// person's notes run on this host too, and drive the page.
fn acts(call: &HostOp) -> bool {
    call.mutates() && !matches!(call, HostOp::Drive { .. })
}

fn unknown(tab: &str) -> EngineError {
    EngineError::UnknownTab(tab.to_owned())
}

impl TabHost {
    /// Attaches as the host of the workspace `token` reaches. It serves no
    /// tab until [`Pages::serve`].
    pub async fn connect(
        context: Arc<PersonalContext>,
        socket: &Path,
        token: &str,
    ) -> Result<Self> {
        let events = context.0.events().map_err(engine_error)?;
        let capabilities: Vec<&str> = CAPABILITIES
            .iter()
            .map(|c| c.name())
            .chain(["pointer_hold", "hide_held"])
            .collect();
        let (calls, sender) = Host::connect(socket, token, "chromium", &capabilities).await?;
        let shared = Arc::new(Shared {
            context,
            sender,
            others: Mutex::default(),
            pages: Mutex::default(),
            claimed: Mutex::default(),
            delivery: AsyncMutex::new(events),
        });
        Ok(Self { calls, shared })
    }

    /// The view on what is served, for while [`TabHost::serve`] runs.
    pub fn pages(&self) -> Pages {
        Pages(self.shared.clone())
    }

    /// Answers the service's calls until it hangs up. Dropping it stops
    /// what runs; [`Pages::release`] lets go of what an agent held.
    pub async fn serve(&mut self) -> Result<()> {
        let shared = self.shared.clone();
        let mut wake = shared.delivery.lock().await.resubscribe();
        // A tab's calls run in the order they came.
        let mut queues = HashMap::<String, VecDeque<(HostCall, u64)>>::new();
        let mut running = JoinSet::new();
        let start = |running: &mut JoinSet<_>, (call, lost): (HostCall, u64), queued: bool| {
            let shared = shared.clone();
            running.spawn(async move {
                let tab = queued.then(|| call.tab.clone());
                (tab, shared.answer(call, lost).await)
            });
        };
        shared.flush().await?;
        loop {
            tokio::select! {
                call = self.calls.next_call() => {
                    let Some(call) = call? else { return Ok(()) };
                    let page = shared.page(&call.tab);
                    let lost = page.and_then(|page| shared.with(&page, |known| known.lost));
                    let lost = lost.unwrap_or_default();
                    // A stop, and the traffic read that goes with it, must
                    // not wait for the load they are about. What to hide in a
                    // reply asks no page.
                    let waits_for_none = matches!(
                        call.call,
                        HostOp::Stop | HostOp::TrafficPoint | HostOp::HideHeld { .. }
                    );
                    if waits_for_none {
                        start(&mut running, (call, lost), false);
                    } else if let Some(queue) = queues.get_mut(&call.tab) {
                        queue.push_back((call, lost));
                    } else {
                        queues.insert(call.tab.clone(), VecDeque::new());
                        start(&mut running, (call, lost), true);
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
    }
}

/// The tabs a [`TabHost`] serves.
#[derive(Clone)]
pub struct Pages(Arc<Shared>);

impl Pages {
    /// Serves `page` from now on. No code reaches it yet.
    pub async fn serve(&self, page: &TabId) -> Result<()> {
        let mut events = self.0.delivery.lock().await;
        self.0.drain(&mut events).await?;
        if self.0.serves(page) {
            return Ok(());
        }
        let listed = self.0.context.0.list_tabs().await.map_err(engine_error)?;
        if !listed.iter().any(|(id, _)| id == page) {
            return Err(engine_error(unknown(&page.0)));
        }
        let known = Page {
            own: true,
            ..Page::default()
        };
        self.0.announce(page, known, None).await
    }

    /// The person annotates `page`: it stays served until it closes.
    pub fn annotate(&self, page: &TabId) {
        self.0.with(page, |known| known.noted = true);
    }

    pub fn is_empty(&self) -> bool {
        locked(&self.0.pages).is_empty()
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
        let listed = self.0.context.0.list_tabs().await.map_err(engine_error)?;
        self.0
            .leave_out_of(listed.into_iter().map(|(page, _)| page));
        Ok(Settled {
            shared: &self.0,
            _events: events,
        })
    }

    /// Reads every tab again, as after lost events. For tests.
    #[doc(hidden)]
    pub async fn reread(&self) -> Result<()> {
        let _events = self.0.delivery.lock().await;
        self.0.catch_up().await
    }

    /// The pages an agent reaches that claims the code of `shared`.
    pub fn reached(&self, shared: &TabId) -> Vec<TabId> {
        let pages = locked(&self.0.pages);
        let reached = pages
            .iter()
            .filter(|(_, known)| known.reach.contains(shared));
        reached.map(|(page, _)| page.clone()).collect()
    }

    /// Whether an agent has `page`, as [`Pages::agents_have`] last said.
    pub fn has_agent(&self, page: &TabId) -> bool {
        let claimed = locked(&self.0.claimed).clone();
        let has = |known: &mut Page| !known.reach.is_disjoint(&claimed);
        self.0.with(page, has) == Some(true)
    }

    /// The share of `shared` is over.
    pub fn unshare(&self, shared: &TabId) {
        for known in locked(&self.0.pages).values_mut() {
            known.lost += u64::from(known.reach.remove(shared));
        }
    }

    /// Lets go of the tabs that no code reaches and that have no notes: the
    /// service forgets them.
    pub async fn forget_unused(&self) {
        let unused = |known: &Page| known.reach.is_empty() && !known.noted;
        let unused: Vec<TabId> = locked(&self.0.pages)
            .iter()
            .filter(|(_, known)| unused(known))
            .map(|(page, _)| page.clone())
            .collect();
        for page in &unused {
            let _ = self.0.let_go(page).await;
        }
    }

    /// The person takes `page`, or has given it back: from now on no agent's
    /// load starts in it, also one that waits for its turn. Returns whether
    /// they had it before.
    pub fn hold(&self, page: &TabId, held: bool) -> bool {
        let hold = |known: &mut Page| std::mem::replace(&mut known.held, held);
        self.0.with(page, hold) == Some(true)
    }

    /// The tabs the person annotated.
    pub fn noted(&self) -> Vec<TabId> {
        let pages = locked(&self.0.pages);
        let noted = pages.iter().filter(|(_, known)| known.noted);
        noted.map(|(page, _)| page.clone()).collect()
    }

    /// Says which shared tabs an agent has. It answers the dialogs of the
    /// tabs it reaches, unless the person holds them; those of a page that no
    /// agent has any more the window dismisses, an open one now.
    pub async fn agents_have(&self, claimed: HashSet<TabId>) {
        *locked(&self.0.claimed) = claimed;
        let pages: Vec<TabId> = locked(&self.0.pages).keys().cloned().collect();
        for page in &pages {
            let leave = self.0.agent_answers(page);
            if self.0.context.leave_dialogs(page, leave) {
                let _ = self.0.context.dismiss_dialog(page).await;
            }
        }
    }

    /// Lets go of every tab, once nothing runs.
    pub async fn release(&self) {
        self.agents_have(HashSet::new()).await;
        // What the notes put there goes, as the tabs may stay open.
        let mut clearing = JoinSet::new();
        for page in self.noted() {
            let shared = self.0.clone();
            clearing.spawn(async move {
                let context = &shared.context.0;
                let (cancelled, cleared) = tokio::join!(
                    context.pick_cancel(&page),
                    context.set_markers(&page, None, &[])
                );
                drop((cancelled, cleared));
            });
        }
        let cleared = async { while clearing.join_next().await.is_some() {} };
        let _ = tokio::time::timeout(CLEAR_WITHIN, cleared).await;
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

    /// The code of `shared` was made: whoever claims it reaches that tab and
    /// what its pages open from now on.
    pub fn copied(self, shared: &TabId) {
        for (page, known) in locked(&self.shared.pages).iter_mut() {
            known.reach.remove(shared);
            if page == shared {
                known.reach.insert(shared.clone());
            }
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

    /// No code reaches those of the `open` tabs that are not served.
    fn leave_out_of(&self, open: impl Iterator<Item = TabId>) {
        let out = open.filter(|page| !self.serves(page)).collect();
        *locked(&self.others) = out;
    }

    fn page(&self, tab: &str) -> Option<TabId> {
        let page = TabId(tab.strip_prefix("p-")?.to_owned());
        self.serves(&page).then_some(page)
    }

    /// Runs `with` on what the service knows of `page`, unless it closed.
    fn with<T>(&self, page: &TabId, with: impl FnOnce(&mut Page) -> T) -> Option<T> {
        locked(&self.pages).get_mut(page).map(with)
    }

    /// Whether an agent answers `page`'s dialogs.
    fn agent_answers(&self, page: &TabId) -> bool {
        let claimed = locked(&self.claimed).clone();
        let answers = |known: &mut Page| !known.held && !known.reach.is_disjoint(&claimed);
        self.with(page, answers) == Some(true)
    }

    async fn announce(&self, page: &TabId, known: Page, opener: Option<&TabId>) -> Result<()> {
        locked(&self.pages).insert(page.clone(), known);
        if self.agent_answers(page) {
            self.context.leave_dialogs(page, true);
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
        if matches!(kind, TabEventKind::Closed) {
            locked(&self.others).remove(&page);
        }
        if !self.serves(&page) {
            if matches!(kind, TabEventKind::Opened) {
                self.adopt(&page).await?;
                if !self.serves(&page) {
                    locked(&self.others).insert(page);
                }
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
            TabEventKind::Picked {
                r#ref,
                bounds,
                revision,
                anchor,
                extend,
                in_row,
            } => {
                self.tell(&page).await?;
                self.with(&page, |known| known.picking = Pick::None);
                let picked = HostEvent::Picked {
                    r#ref,
                    bounds: Bounds {
                        x: bounds.x,
                        y: bounds.y,
                        width: bounds.width,
                        height: bounds.height,
                    },
                    revision,
                    anchor,
                    extend,
                    in_row,
                };
                self.sender.event(&tab, picked).await
            }
            TabEventKind::PickCancelled => {
                self.with(&page, |known| known.picking = Pick::None);
                self.sender.event(&tab, HostEvent::PickCancelled).await
            }
            TabEventKind::NoteAnchorLost => {
                self.sender.event(&tab, HostEvent::NoteAnchorLost).await
            }
            TabEventKind::NavigationCommitted { .. }
            | TabEventKind::UrlChanged { .. }
            | TabEventKind::TitleChanged { .. }
            | TabEventKind::Missed
            | TabEventKind::DialogOpened(..)
            | TabEventKind::DialogClosed => self.tell(&page).await,
            _ => Ok(()),
        }
    }

    /// Serves `page` too if a tab that a code reaches opened it since.
    async fn adopt(&self, page: &TabId) -> Result<()> {
        if locked(&self.others).contains(page) {
            return Ok(());
        }
        let Some(opener) = self.read(page).await.and_then(|info| info.opener) else {
            return Ok(());
        };
        let reach = self.with(&opener, |known| known.reach.clone());
        let Some(reach) = reach.filter(|reach| !reach.is_empty()) else {
            return Ok(());
        };
        let known = Page {
            reach,
            ..Page::default()
        };
        self.announce(page, known, Some(&opener)).await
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
                // How the pick ended is lost. The person can pick again.
                let picking = self.with(page, |known| known.picking) == Some(Pick::Running);
                if picking && !matches!(self.context.0.picking(page).await, Ok(true)) {
                    self.with(page, |known| known.picking = Pick::None);
                    let cancelled = HostEvent::PickCancelled;
                    self.sender.event(&name(page), cancelled).await?;
                }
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
                break;
            }
        }
        self.leave_out_of(open.into_iter());
        Ok(())
    }

    /// The service forgets `page`. What an agent held in it is released.
    async fn let_go(&self, page: &TabId) -> Result<()> {
        let _ = self.release_pointer(page).await;
        let _ = self.context.0.release_keys(page).await;
        locked(&self.others).insert(page.clone());
        self.closed(page).await
    }

    async fn closed(&self, page: &TabId) -> Result<()> {
        self.context.leave_dialogs(page, false);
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
            let own = previous.is_none() && self.with(page, |known| known.own) == Some(true);
            let initiator = own.then_some(Initiator::Person);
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
        if let Some((id, dialog)) = dialog {
            let dialog = host_dialog(dialog, Some(id));
            let opened = HostEvent::DialogOpened { dialog };
            self.sender.event(&tab, opened).await?;
        }
        self.with(page, |known| {
            known.dialog = open;
            known.dialogs += u64::from(open.is_some());
        });
        Ok(())
    }

    /// `lost` is what [`Page::lost`] was when `call` came.
    async fn answer(self: Arc<Self>, call: HostCall, lost: u64) -> Result<()> {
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
            let Some(page) = &tab else { return Ok(()) };
            // The tab may stay served for its notes or for another agent,
            // whose own call can try again.
            let free = |known: &mut Page| {
                let shared = known.lost == lost && !known.reach.is_empty();
                (known.held, shared)
            };
            match shared.with(page, free) {
                Some((true, _)) => {
                    let refused = "a person took over this tab";
                    Err(EngineError::UnderHumanControl(refused.into()))
                }
                Some((false, true)) => Ok(()),
                _ => {
                    let refused = "an agent lost this tab before the call could start";
                    Err(EngineError::Engine(refused.into()))
                }
            }
        };
        let ran = async {
            if acts(&call.call) {
                free()?;
                if let Some(page) = &page {
                    self.context.acts(page, true);
                }
            }
            checking_start(free.clone(), self.run(&call, page.as_ref())).await
        };
        let ran = tokio::time::timeout(left, ran).await;
        let result = ran.unwrap_or_else(|_| {
            let late = "Chromium did not finish within the call's time";
            Err(EngineError::Timeout(late.into()))
        });
        // It changed nothing, so it waits for no other tab's news.
        if matches!(call.call, HostOp::HideHeld { .. }) {
            let hidden = result.map(|(hidden, _)| hidden).map_err(error_body);
            return self.sender.reply(call.id, 0, hidden).await;
        }
        let mut events = self.delivery.lock().await;
        self.drain(&mut events).await?;
        let mut revision = 0;
        if let Some(page) = &page {
            if matches!((&call.call, &result), (HostOp::CloseTab, Ok(_))) {
                // The service closes the tab with this reply.
                self.context.leave_dialogs(page, false);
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
                // It is gone, so its number is none that a dialog can have: an
                // answer to it reaches no other.
                let dialog = host_dialog(dialog.clone(), Some(0));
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
                let held = match revealed {
                    true => None,
                    false => {
                        let passwords = ctx.typed_passwords(page).await?;
                        Some(HostHeld {
                            token: token(&passwords),
                            url: hide_address(&snapshot.url, &passwords),
                        })
                    }
                };
                HostResult::Snapshot {
                    held,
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
                self.context.uploaded(page);
                HostResult::Done
            }
            HostOp::UploadDiscard { upload } => {
                self.with(page, |known| {
                    known.upload.take_if(|kept| kept.id == *upload);
                });
                HostResult::Done
            }
            HostOp::AnswerDialog {
                accept,
                text,
                dialog,
            } => {
                // An older service names no dialog. Its answer is meant for
                // the one it was told of, not for one that replaced it since.
                let told = || self.with(page, |known| known.dialog).flatten();
                let meant = dialog.or_else(told);
                let meant = meant.ok_or_else(|| EngineError::NoDialog(call.tab.clone()))?;
                ctx.answer_identified_dialog(page, meant, *accept, text.as_deref())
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
                let (shot, frame) = match area {
                    // With the geometry that a note's picture needs.
                    EngineArea::Viewport => (ctx.note_viewport(page).await?, None),
                    area => ctx.screenshot_with_frame(page, &area).await?,
                };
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
                let mut log = ctx.console(page).await?;
                let passwords = ctx.typed_passwords(page).await?;
                for message in &mut log.entries {
                    hide_message(message, &passwords);
                }
                HostResult::Console {
                    messages: log.entries.into_iter().map(console_message).collect(),
                    missed_events: log.missed_events,
                }
            }
            HostOp::Network => {
                let mut log = ctx.network(page).await?;
                let passwords = ctx.typed_passwords(page).await?;
                for request in &mut log.entries {
                    hide_request(request, &passwords);
                }
                HostResult::Network {
                    requests: log.entries.into_iter().map(network_request).collect(),
                    missed_events: log.missed_events,
                }
            }
            HostOp::RequestDetails { request } => {
                let mut details = ctx.request_details(page, request).await?;
                hide_details(&mut details, &ctx.typed_passwords(page).await?);
                HostResult::RequestDetails {
                    details: Box::new(request_details(details)),
                }
            }
            HostOp::ResponseBody { request, max_bytes } => {
                let max = usize::try_from(*max_bytes).unwrap_or(usize::MAX);
                let read = max.saturating_add(overlap(&ctx.typed_passwords(page).await?));
                let body = ctx.response_body(page, request, read).await?;
                let passwords = ctx.typed_passwords(page).await?;
                let body = hide_body(body, max, &passwords).ok_or_else(|| {
                    let why = "it holds a typed password";
                    EngineError::Engine(format!("body of {request} is not available: {why}"))
                })?;
                HostResult::ResponseBody {
                    body: Box::new(response_body(body)),
                }
            }
            HostOp::TrafficPoint => HostResult::TrafficPoint {
                point: traffic_point(ctx.traffic_point(page).await?),
            },
            HostOp::TrafficSince { since } => {
                let since = since.map(engine_traffic_point);
                let mut traffic = ctx.network_since(page, since).await?;
                let passwords = ctx.typed_passwords(page).await?;
                for request in &mut traffic.recorded.entries {
                    hide_request(request, &passwords);
                }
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
            HostOp::BriefTraffic => {
                let mut brief = ctx.brief_traffic(page, |_| true).await?;
                hide_brief(&mut brief, &ctx.typed_passwords(page).await?);
                brief_traffic(brief, 0)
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
                let passwords = ctx.typed_passwords(page).await?;
                let described = hide_described(described, true, &passwords);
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
                let passwords = ctx.typed_passwords(page).await?;
                let inspected = inspected.map(|found| hide_inspected(found, &passwords));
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
            HostOp::PickStart { .. } => {
                // First: the pick may end before this call does.
                self.with(page, |known| known.picking = Pick::Starting);
                let started = ctx.pick_start(page).await;
                self.with(page, |known| match started {
                    Err(_) => known.picking = Pick::None,
                    Ok(()) if known.picking == Pick::Starting => known.picking = Pick::Running,
                    Ok(()) => {}
                });
                started.map(|()| HostResult::Done)?
            }
            HostOp::PickCancel => ctx.pick_cancel(page).await.map(|()| HostResult::Done)?,
            HostOp::SetMarkers { markers } => {
                let markers = engine_markers(markers);
                let placed = ctx.set_markers(page, call.revision, &markers).await?;
                HostResult::Markers {
                    drawn: placed.drawn,
                    hidden: placed.hidden,
                }
            }
            HostOp::FindAnchor { anchor } => HostResult::Found {
                r#ref: ctx.find_anchor(page, anchor).await?,
                more: false,
            },
            HostOp::LookupAnchor { anchor } => HostResult::AnchorMatch {
                outcome: ctx.lookup_anchor(page, anchor).await?,
            },
            HostOp::Drive { input, .. } => match annotation_input(input)? {
                DriveInput::Key(key) => {
                    if self.with(page, |known| known.picking) == Some(Pick::Running) {
                        ctx.drive_picker_key(page, key).await?;
                    }
                    HostResult::Done
                }
                input => match ctx.drive(page, &input).await? {
                    Driven::Text(text) => HostResult::Text { text },
                    _ => HostResult::Done,
                },
            },
            HostOp::Viewport => {
                let [width, height] = ctx.viewport(page).await?;
                HostResult::Viewport { width, height }
            }
            HostOp::HideHeld { texts } => {
                let passwords = ctx.typed_passwords(page).await?;
                let texts = texts.iter().map(|text| hide_shown(text, &passwords));
                HostResult::Hidden {
                    texts: texts.collect(),
                }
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
        HostOp::SetOverlay { .. } | HostOp::ClearOverlay { .. } => Capability::Overlay,
        HostOp::SelectTab => Capability::SelectTab,
        HostOp::CopyCookies { .. } | HostOp::DeleteCookies { .. } => Capability::SiteCookies,
        _ => Capability::Drive,
    }
}

/// The person's pointer and picker keys reach the tab through the service
/// while they annotate. The window sends everything else itself.
fn annotation_input(input: &WireInput) -> EngineResult<DriveInput> {
    Ok(match *input {
        WireInput::Click {
            x,
            y,
            count,
            extend,
        } => DriveInput::Click {
            at: [x, y],
            count,
            extend,
        },
        WireInput::Down { x, y, count } => DriveInput::Down { at: [x, y], count },
        WireInput::Move { x, y, pressed } => DriveInput::Move {
            at: [x, y],
            pressed,
        },
        WireInput::Up { x, y, count } => DriveInput::Up { at: [x, y], count },
        WireInput::Wheel {
            x,
            y,
            delta_x,
            delta_y,
        } => DriveInput::Wheel([x, y], [delta_x, delta_y]),
        WireInput::Key { ref key } => {
            let chord: clast_browser_engine::Chord = key.parse().map_err(EngineError::Engine)?;
            if chord.picker_key().is_none() {
                return Err(EngineError::Unsupported(Capability::Drive));
            }
            DriveInput::Key(chord)
        }
        // Cancels a composition; the notes take the tab with one.
        WireInput::Compose { ref text, .. } if text.is_empty() => DriveInput::Compose {
            text: String::new(),
            selection: None,
        },
        _ => return Err(EngineError::Unsupported(Capability::Drive)),
    })
}
