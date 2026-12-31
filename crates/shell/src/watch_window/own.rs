//! The person's own tabs: a Chromium workspace that this app makes for them,
//! apart from every agent's. It is there from the first look at the tabs until
//! the app quits, whatever the window shows meanwhile. The tabs of the last one
//! are listed again, and open once the person chooses one or asks for another.

use std::collections::{HashMap, HashSet, VecDeque};
use std::fs::{File, OpenOptions, TryLockError};
use std::io::{self, Read as _, Seek as _, Write as _};
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, LazyLock, Mutex, PoisonError};
use std::time::Duration;

use clast_browser_kit::tab_control::sdk::{DialogDriver, failed_load};
use clast_browser_kit::tab_control::{Drive, DriveError, Reach, Sent};
use clast_browser_kit::tabs::Load;
use clast_browser_kit::watched_input::SERVICE_STOPPED;
use clast_browser_sdk::{
    AppWant, Client, DriveInput, Endpoint, Error, ErrorCode, Event, LocalEndpoint, Press,
    SessionInfo, SessionState, Tab, Viewport, WatchedDialogState, WorkspaceEngine,
    WorkspaceOptions,
};
use gpui::{App, Context, Entity, Global, Task, prelude::*};
use tokio::sync::{mpsc, watch};
use tokio::task::JoinSet;
use tokio::time::{Instant, timeout};

use super::files::{self, Answer, Files, News};
use super::headings::{Headings, heading, is_error_page};
use super::saved_tabs::{SavedTab, SavedTabs, Saver, is_saved, unread, unsaved};
use super::session_list::{NO_ANSWER, failure, start_failure};
use crate::sessions::SessionKey;
use crate::{Action, ActionError, Frame, Session, SessionEvent, TabCommand, TabRow};

/// How long the service may take to start.
const START_WITHIN: Duration = Duration::from_secs(30);
/// How long the service may take to end the workspace.
const END_WITHIN: Duration = Duration::from_secs(3);
/// How long the service may take for a workspace once the app quits.
const HANGS_AFTER: Duration = Duration::from_secs(1);
/// How long closing a tab waits for the window to let go of it.
const RELEASED_WITHIN: Duration = Duration::from_secs(3);
/// How long the first tab waits for the service to download Chromium.
const INSTALLED_WITHIN: Duration = Duration::from_secs(20 * 60);
/// How far apart a page's question about a download and the end of the tab it
/// opened for that can come.
const TOGETHER: Duration = Duration::from_secs(5);
/// The wait before another look into a tab that the window still has.
const LOOK_AGAIN: Duration = Duration::from_millis(100);
/// How long a tab without a page may keep from being looked into.
const LOOKED_WITHIN: Duration = Duration::from_secs(60);
/// Why the tabs ended with the browser.
const CRASHED: &str = "The browser crashed. Choose a tab to open your tabs again.";
const STOPPED: &str = "The browser service stopped. Choose a tab to open your tabs again.";
const CLOSED_ELSEWHERE: &str = "This tab was closed in another copy of the app.";
const OTHER_APP: &str = "Your tabs are open in another copy of the app. Quit that one first.";
/// The title of a tab whose page did not load.
const NO_PAGE: &str = "Page did not load";
/// The sides of a page, in CSS pixels, whatever the window's size.
const SIDES: std::ops::RangeInclusive<f64> = 100.0..=4096.0;

/// The workspaces this app made for these tabs, which are no agents' sessions
/// to list. There is another one after the service stopped.
static WORKSPACES: Mutex<Vec<SessionKey>> = Mutex::new(Vec::new());

/// A worker that runs has one, and a workspace to end.
static WORKERS: LazyLock<watch::Sender<()>> = LazyLock::new(watch::Sender::default);

/// Held from before a workspace is made until [`WORKSPACES`] has it.
static MAKING: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

/// Whether this app made `session` for the person's own tabs. A restarted
/// service gives the id to another session, made at another time.
fn is_own(session: &SessionInfo) -> bool {
    let own = WORKSPACES.lock().unwrap_or_else(PoisonError::into_inner);
    own.iter().any(|own| is(session, own))
}

/// `listed` without the person's own workspaces, also those of another copy
/// of the app. A service from before `person` does not name them: then only
/// this app's go, also one that was made just before the service listed them.
///
/// The other copy can crash while this one runs. Its tabs would go on where
/// nobody sees them, so this ends them, as the next app does at its start.
pub(super) async fn agents_only(
    endpoint: &Endpoint,
    mut listed: Vec<SessionInfo>,
) -> Vec<SessionInfo> {
    drop(timeout(END_WITHIN, MAKING.lock()).await);
    if let Some((left, _kept)) = crashed(endpoint, &listed) {
        // When this fails, the next list tries again.
        timeout(END_WITHIN, end(endpoint, &left)).await.ok();
    }
    listed.retain(|session| !session.person && !is_own(session));
    listed
}

fn hide(own: &SessionKey) {
    let mut hidden = WORKSPACES.lock().unwrap_or_else(PoisonError::into_inner);
    if !hidden.contains(own) {
        hidden.push(own.clone());
    }
}

fn is(session: &SessionInfo, key: &SessionKey) -> bool {
    session.id == key.id && session.created_ms == key.created_ms
}

/// The file that names the workspace of the app that ran last, for the next
/// one to end should that one crash. The app holds it locked, so nobody ends
/// the tabs of an app that still runs.
struct Kept(File);

impl Kept {
    const FILE: &str = "shell-own-tabs";

    /// `None` while another app holds it.
    fn take(dir: &Path) -> io::Result<Option<Self>> {
        let mut options = OpenOptions::new();
        let options = options.read(true).write(true).create(true).truncate(false);
        let file = options.open(dir.join(Self::FILE))?;
        match file.try_lock() {
            Ok(()) => Ok(Some(Self(file))),
            Err(TryLockError::WouldBlock) => Ok(None),
            Err(TryLockError::Error(error)) => Err(error),
        }
    }

    /// Waits a moment for [`end_leftover`] to be through with it.
    async fn take_soon(dir: &Path) -> io::Result<Option<Self>> {
        for _ in 0..80 {
            if let Some(kept) = Self::take(dir)? {
                return Ok(Some(kept));
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        Ok(None)
    }

    fn read(&mut self) -> Option<SessionKey> {
        let mut text = String::new();
        self.0.rewind().ok()?;
        self.0.read_to_string(&mut text).ok()?;
        let (id, created_ms) = text.trim().split_once(' ')?;
        Some(SessionKey {
            id: id.to_owned(),
            created_ms: created_ms.parse().ok()?,
        })
    }

    /// A file that cannot be written only means that nobody tidies up after
    /// a crash.
    fn write(&mut self, own: &SessionKey) {
        let text = format!("{} {}\n", own.id, own.created_ms);
        let written = (self.0.rewind())
            .and_then(|()| self.0.set_len(0))
            .and_then(|()| self.0.write_all(text.as_bytes()));
        if let Err(error) = written {
            eprintln!("could not note the workspace of your tabs: {error}");
        }
    }

    /// Ends the workspace it names, if there is one. The service keeps it for
    /// a while, when it is no agent's session to list or to take back. So the
    /// name stays for an app that starts meanwhile.
    async fn end(&mut self, endpoint: &Endpoint) {
        let Some(left) = self.read() else { return };
        hide(&left);
        timeout(END_WITHIN, end(endpoint, &left)).await.ok();
    }
}

/// The file, when an app left it and none runs.
fn left_behind(endpoint: &Endpoint) -> Option<Kept> {
    let dir = endpoint.state_dir.as_ref()?;
    if !dir.join(Kept::FILE).exists() {
        return None;
    }
    Kept::take(dir).ok()?
}

/// Ends the tabs of an app that crashed: they would go on where nobody sees
/// them, or show as an agent's session when the service is an older one.
pub(super) async fn end_leftover(endpoint: Endpoint) {
    if let Some(mut kept) = left_behind(&endpoint) {
        kept.end(&endpoint).await;
    }
}

/// The one of the `listed` workspaces that an app left when it crashed, and
/// the file, so that no app starts meanwhile.
fn crashed(endpoint: &Endpoint, listed: &[SessionInfo]) -> Option<(SessionKey, Kept)> {
    let runs = |open: &&SessionInfo| open.person && open.state != SessionState::Ending;
    listed.iter().find(runs)?;
    let mut kept = left_behind(endpoint)?;
    let left = kept.read()?;
    let found = listed.iter().filter(runs).any(|open| is(open, &left));
    found.then_some((left, kept))
}

/// Waits until no worker runs.
pub(super) async fn workers_done() {
    WORKERS.closed().await;
}

/// What the window asks of the worker.
enum Ask {
    Tab(TabCommand),
    /// The person sends a tab to an address, or without one stops it or moves
    /// through its history.
    Goes(Tab, Option<String>),
    /// Looks for local dev servers again.
    Discover,
}

/// What the worker tells the window.
enum Told {
    Ready(Workspace),
    Changed(Box<Frame>),
    /// The tabs from the last time that have no page yet, by id, with where
    /// they go. Comes before the list with them.
    Unloaded(HashMap<String, String>),
    /// The new tab of each one from the last time. The same.
    Reopened(HashMap<Tab, Tab>),
    /// Why these tabs may not come back, until that is over.
    Unsaved(Option<String>),
    /// A tab, by id, set out for an address.
    Started(String, String),
    /// A command is through, with why it did not happen.
    Answered(TabCommand, Option<String>),
    /// What a page wants to save or to read, or what came of that.
    File(News),
    /// Why there is no workspace any more, with what is left of its list.
    Ended(String, Option<Box<Left>>),
}

/// The list of a workspace that ended, and what the window asked for since the
/// worker last looked. Only the window knows when that is all.
struct Left {
    saver: Saver,
    asked: mpsc::UnboundedReceiver<Ask>,
    _kept: Option<Kept>,
}

impl Left {
    fn settle(mut self) {
        let asks = std::iter::from_fn(|| self.asked.try_recv().ok());
        settle(&mut self.saver, asks);
    }
}

/// Puts into the list what nobody got to: where the person sent their tabs, and
/// which ones they closed.
fn settle(saver: &mut Saver, asks: impl Iterator<Item = Ask>) {
    let mut goes = HashMap::new();
    let mut closes = Vec::new();
    for ask in asks {
        match ask {
            Ask::Goes(tab, url) => drop(goes.insert(tab, url)),
            Ask::Tab(TabCommand::Close(tab)) => closes.push(tab),
            _ => {}
        }
    }
    for (tab, url) in goes {
        if let Some(url) = url {
            saver.goes(&tab, url);
        }
    }
    for tab in closes {
        saver.forget(&tab);
    }
}

/// The workspace, once there is one.
#[derive(Clone)]
pub(super) struct Workspace {
    pub id: String,
    /// When it was made, if the service said.
    pub created_ms: Option<u64>,
    /// With the token that acts for the person in it.
    pub endpoint: Endpoint,
}

/// The address the person entered last for a tab, until the tab was sent
/// there. The window and the tab's driver share it.
#[derive(Clone, Default)]
pub(super) struct Unsent(Arc<Mutex<Address>>);

#[derive(Default)]
struct Address {
    url: Option<String>,
    /// The driver waits for the service to have sent the tab there.
    sending: bool,
    /// The window let go of the tab: the driver sends it nowhere any more.
    left: bool,
    /// The tab may be on its way to `url` since the person left it before.
    before: Option<Departure>,
}

impl Unsent {
    /// Of a tab that `before` may already have sent to its address.
    pub fn after(before: Option<Departure>) -> Self {
        let address = Address {
            before,
            ..Address::default()
        };
        Self(Arc::new(Mutex::new(address)))
    }

    pub fn note(&self, load: &DriveInput) {
        let mut address = self.address();
        address.sending = false;
        address.url = match load {
            DriveInput::Navigate { url } => Some(url.clone()),
            _ => None,
        };
        if (address.before.as_ref()).is_some_and(|before| !before.goes_to(load)) {
            address.before = None;
        }
    }

    /// The address the tab still has to go to, whether its driver is sending
    /// it there right now, and what else may be.
    pub fn leave(&self) -> Option<(String, bool, Option<Departure>)> {
        let mut address = self.address();
        address.left = true;
        let url = address.url.take()?;
        // A driver that sends it asks for that itself.
        let before = match address.sending {
            true => None,
            false => address.before.take(),
        };
        Some((url, address.sending, before))
    }

    /// False once the window let go of the tab.
    fn start(&self, load: &DriveInput) -> bool {
        let mut address = self.address();
        address.sending = address.is(load);
        !address.left
    }

    /// The tab was sent to `load`. The person may have entered another address
    /// since.
    fn sent(&self, load: &DriveInput) {
        let mut address = self.address();
        if address.is(load) {
            address.url = None;
        }
    }

    fn before(&self) -> Option<Departure> {
        self.address().before.take()
    }

    fn forget(&self) {
        let mut address = self.address();
        (address.url, address.before) = (None, None);
    }

    fn address(&self) -> std::sync::MutexGuard<'_, Address> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

impl Address {
    fn is(&self, load: &DriveInput) -> bool {
        matches!(load, DriveInput::Navigate { url } if self.url.as_ref() == Some(url))
    }
}

/// A tab the person left on its way to `url`. Dropping it ends that, unless
/// the browser has set out.
pub(super) struct Departure {
    url: String,
    way: Arc<Way>,
    task: tokio::task::JoinHandle<()>,
}

#[derive(Default)]
struct Way {
    /// The browser set out for it, or was told to. Sent again, it could reach
    /// the server twice.
    going: AtomicBool,
    /// The person has the tab again: it is not tried again.
    back: AtomicBool,
}

impl Departure {
    /// By `driver`, the task of the tab's page, which is sending it.
    pub fn driven(url: String, driver: tokio::task::JoinHandle<()>) -> Self {
        let way = Way::default();
        way.going.store(true, Ordering::Relaxed);
        Self {
            url,
            way: Arc::new(way),
            task: driver,
        }
    }

    fn goes_to(&self, load: &DriveInput) -> bool {
        matches!(load, DriveInput::Navigate { url } if *url == self.url)
    }

    fn is_going(&self) -> bool {
        self.way.going.load(Ordering::Relaxed)
    }

    /// Whether the browser was told to go there, once that is known.
    async fn settle(mut self) -> bool {
        self.way.back.store(true, Ordering::Relaxed);
        (&mut self.task).await.ok();
        self.is_going()
    }
}

impl Drop for Departure {
    fn drop(&mut self) {
        self.task.abort();
    }
}

/// Sends `tab` to `url` without driving it: the service lets the person drive
/// one tab at a time, and that is another one now. Does not wait for the page.
async fn send_off(person: &Endpoint, tab: &Tab, url: &str, way: &Way) -> Result<(), Error> {
    let connect = async || {
        let token = person.person_token().await?;
        Client::connect(&person.socket, &token).await
    };
    let mut client = connect().await?;
    let mut starts = true;
    loop {
        let sent = match starts {
            true => client.browser().start_load(tab, url).await,
            false => client.navigate(tab, url).await,
        };
        let code = sent.as_ref().err().and_then(Error::code);
        let is_over = way.going.load(Ordering::Relaxed) || way.back.load(Ordering::Relaxed);
        match code {
            // An older service that still runs. It waits for the page.
            Some(ErrorCode::Unsupported) if starts => {
                client = connect().await?;
                starts = false;
            }
            // The connection the window drove it on is still closing.
            Some(ErrorCode::UnderHumanControl) if !is_over => {
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
            Some(ErrorCode::UnderHumanControl) => return sent,
            _ => {
                way.going.store(true, Ordering::Relaxed);
                return sent;
            }
        }
    }
}

/// A tab from the last time, open and without its page.
struct Unloaded {
    url: String,
    /// The window sent it there.
    asked: bool,
}

pub(super) struct OwnTabs {
    endpoint: Endpoint,
    tasks: tokio::runtime::Handle,
    frame: Frame,
    /// The tabs of the last workspace, while there is no list of this one.
    saved: Vec<TabRow>,
    /// Which of them was on show.
    saved_shown: usize,
    /// A change of that list on its way to the disk.
    edit: Option<tokio::task::JoinHandle<()>>,
    /// The tabs that opened for them, by the tab of the list.
    reopened: HashMap<Tab, Tab>,
    unloaded: HashMap<String, Unloaded>,
    workspace: Option<Workspace>,
    /// `None` while no worker runs.
    asks: Option<mpsc::UnboundedSender<Ask>>,
    /// Tabs the service has yet to open.
    opening: usize,
    /// The tabs the person opened, by id. The others come from a page.
    opened: HashSet<String>,
    /// What came of the last open: its tab, or none.
    arrival: Option<Option<Tab>>,
    /// Where the tab on its way goes first. It outlasts a window that shows
    /// something else before the tab comes.
    pub first_address: Option<String>,
    /// The tabs the worker has yet to switch to, the last one asked for last.
    selects: VecDeque<Tab>,
    /// The tabs whose last failure the person closed, by id.
    dismissed: HashSet<String>,
    /// The tabs on their way out, by id: the window keeps its hands off them.
    closing: HashSet<String>,
    /// The tabs the person left on their way to an address, by id.
    departures: HashMap<String, Departure>,
    /// Where each tab last set out for, by id.
    headings: HashMap<String, String>,
    error: Option<String>,
    /// Why the tabs may not come back.
    unsaved: Option<String>,
    files: Entity<Files>,
    _listener: Option<Task<()>>,
}

struct Shared(Entity<OwnTabs>);

impl Global for Shared {}

/// The app's own tabs, without a workspace until [`OwnTabs::start`].
pub(super) fn own_tabs(
    endpoint: &Endpoint,
    tasks: &tokio::runtime::Handle,
    cx: &mut App,
) -> Entity<OwnTabs> {
    if let Some(own) = cx.try_global::<Shared>() {
        return own.0.clone();
    }
    let own = cx.new(|cx| {
        // The worker ends the workspace once nobody can ask it for anything.
        cx.on_app_quit(|own: &mut OwnTabs, _| {
            own.asks = None;
            own._listener = None;
            async {}
        })
        .detach();
        let mut own = OwnTabs {
            // A token in the environment is for one agent's workspace.
            endpoint: Endpoint {
                token: None,
                host_token: None,
                ..endpoint.clone()
            },
            tasks: tasks.clone(),
            frame: Frame::default(),
            saved: Vec::new(),
            saved_shown: 0,
            edit: None,
            reopened: HashMap::new(),
            unloaded: HashMap::new(),
            workspace: None,
            asks: None,
            opening: 0,
            opened: HashSet::new(),
            arrival: None,
            first_address: None,
            selects: VecDeque::new(),
            dismissed: HashSet::new(),
            closing: HashSet::new(),
            departures: HashMap::new(),
            headings: HashMap::new(),
            error: None,
            unsaved: None,
            files: cx.new(|cx| Files::new(clast_browser_os::files::downloads_folder(), cx)),
            _listener: None,
        };
        own.read_saved();
        own
    });
    cx.set_global(Shared(own.clone()));
    own
}

impl OwnTabs {
    pub fn frame(&self) -> &Frame {
        &self.frame
    }

    /// The tabs to list: those of the last workspace until there is a new one.
    pub fn rows(&self) -> &[TabRow] {
        match self.saved.is_empty() {
            true => self.frame.tabs(),
            false => &self.saved,
        }
    }

    fn read_saved(&mut self) {
        let dir = self.endpoint.state_dir.as_deref();
        let saved = dir.map(SavedTabs::read).transpose();
        let saved = saved.unwrap_or_else(|error| {
            self.unsaved = Some(unread(&error));
            None
        });
        let saved = saved.unwrap_or_default();
        self.saved_shown = saved.shown;
        self.saved = saved.tabs.into_iter().map(saved_row).collect();
    }

    fn saved_at(&self, tab: &Tab) -> Option<usize> {
        self.saved.iter().position(|row| row.tab == *tab)
    }

    /// Whether `tab` is one of the last workspace.
    pub fn is_saved(&self, tab: &Tab) -> bool {
        self.saved_at(tab).is_some()
    }

    /// The one of them that was on show.
    pub fn saved_on_show(&self) -> Option<&Tab> {
        self.saved.get(self.saved_shown).map(|row| &row.tab)
    }

    /// Where a tab from the last time goes that has no page yet.
    pub fn unloaded(&self, tab: &Tab) -> Option<&str> {
        self.unloaded.get(&tab.0).map(|tab| tab.url.as_str())
    }

    /// Whether `tab` loads its page once it is on show.
    pub fn sleeps(&self, tab: &Tab) -> bool {
        self.is_saved(tab) || self.unloaded.get(&tab.0).is_some_and(|tab| !tab.asked)
    }

    /// The tab that is open now for one of the last workspace, or `tab`. Until
    /// the new list is here, that is the one of the old.
    pub fn current(&self, tab: &Tab) -> Tab {
        let new = self.reopened.get(tab).filter(|_| self.saved.is_empty());
        new.unwrap_or(tab).clone()
    }

    /// Whether the tabs of the last workspace are being opened again.
    pub fn is_reopening(&self) -> bool {
        self.is_started() && !self.saved.is_empty()
    }

    /// Takes `tab` off the list of the last workspace.
    fn forget_saved(&mut self, tab: &Tab, cx: &mut Context<Self>) {
        let (Some(at), Some(dir)) = (self.saved_at(tab), self.endpoint.state_dir.clone()) else {
            return;
        };
        self.saved.remove(at);
        self.saved_shown -= usize::from(self.saved_shown > at);
        self.saved_shown = self.saved_shown.min(self.saved.len().saturating_sub(1));
        let (before, id) = (self.edit.take(), tab.0.clone());
        // The app does not quit before it is done.
        let running = WORKERS.subscribe();
        let (tell, told) = tokio::sync::oneshot::channel();
        self.edit = Some(self.tasks.spawn(async move {
            let _running = running;
            if let Some(before) = before {
                before.await.ok();
            }
            tell.send(forget_tab(&dir, &id).await).ok();
        }));
        cx.spawn(async move |this, cx| {
            let Ok(Err(why)) = told.await else { return };
            this.update(cx, |own, cx| {
                if !own.is_started() {
                    own.read_saved();
                }
                own.error = Some(why);
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    pub fn files(&self) -> &Entity<Files> {
        &self.files
    }

    pub fn workspace(&self) -> Option<&Workspace> {
        self.workspace.as_ref()
    }

    /// What came of an open that ended, until it is taken.
    pub fn arrival(&self) -> Option<&Option<Tab>> {
        self.arrival.as_ref()
    }

    /// What came of an open that ended since the last call.
    pub fn take_arrival(&mut self) -> Option<Option<Tab>> {
        self.arrival.take()
    }

    /// Whether a new window waits for a tab that an earlier one asked for,
    /// also when it has come. With `new_tab` the person asks for another one:
    /// what has come goes to its address by itself.
    pub fn is_awaited(&mut self, new_tab: bool, cx: &mut Context<Self>) -> bool {
        if new_tab && let Some(arrived) = self.arrival.take() {
            let url = self.first_address.take();
            if let (Some(tab), Some(url)) = (arrived, url) {
                let input = DriveInput::Navigate { url: url.clone() };
                self.sends(&tab, &input);
                self.control(TabCommand::Load(tab, Load::Address(url)), cx);
            }
        }
        self.is_opening() || self.arrival.is_some()
    }

    /// The window let go of `tab`, which still has to go to `url`, unless
    /// `before` sends it there.
    pub fn send_off(&mut self, tab: Tab, url: String, before: Option<Departure>) {
        let Some(workspace) = &self.workspace else {
            return;
        };
        let id = tab.0.clone();
        let departure = before.unwrap_or_else(|| {
            let person = workspace.endpoint.clone();
            let way = Arc::<Way>::default();
            let (to, going) = (url.clone(), way.clone());
            let task = self.tasks.spawn(async move {
                // The list says of a page that it did not load.
                send_off(&person, &tab, &to, &going).await.ok();
            });
            Departure { url, way, task }
        });
        self.departures.retain(|_, left| !left.task.is_finished());
        self.departures.insert(id, departure);
    }

    /// Where `tab` is still on its way, for a window that shows it again, and
    /// whether it set out. If not, the window sends it there, after
    /// [`Self::hand_over`].
    pub fn take_back(&mut self, tab: &Tab) -> Option<(String, bool)> {
        if let Some(sleeps) = self.unloaded.get_mut(&tab.0)
            && !std::mem::replace(&mut sleeps.asked, true)
        {
            return Some((sleeps.url.clone(), false));
        }
        let left = self.departures.get(&tab.0)?;
        if left.task.is_finished() {
            self.departures.remove(&tab.0);
            return None;
        }
        Some((left.url.clone(), left.is_going()))
    }

    /// What may be sending `tab` where its page starts with `load`. Anything
    /// else that sends it ends.
    pub fn hand_over(&mut self, tab: &Tab, load: &DriveInput) -> Option<Departure> {
        let left = self.departures.remove(&tab.0);
        self.end_departure(tab);
        left.filter(|left| left.goes_to(load))
    }

    /// The person sends `tab` somewhere else, stops it or closes it.
    pub fn end_departure(&mut self, tab: &Tab) {
        self.departures.remove(&tab.0);
        self.headings.remove(&tab.0);
        if let Some(sleeps) = self.unloaded.get_mut(&tab.0) {
            sleeps.asked = true;
        }
    }

    /// The person sends `tab` where `input` leads. A reload before it is there
    /// goes there too. A tab on its way out goes nowhere.
    pub fn sends(&mut self, tab: &Tab, input: &DriveInput) {
        if self.is_closing(tab) {
            return;
        }
        let url = match input {
            DriveInput::Navigate { url } => Some(url.clone()),
            _ => None,
        };
        if let (Some(url), Some(sleeps)) = (&url, self.unloaded.get_mut(&tab.0)) {
            sleeps.url.clone_from(url);
        }
        // Nothing to draw before the worker answers.
        if let Some(asks) = &self.asks {
            asks.send(Ask::Goes(tab.clone(), url)).ok();
        }
    }

    /// The tab on show once the worker did what it was asked for, and now if
    /// that is nothing.
    pub fn next_shown(&self) -> Option<&Tab> {
        let open = |tab: &&Tab| self.frame.tabs.get(tab).is_some();
        let next = self.selects.iter().rev().find(open);
        next.or_else(|| self.frame.active().map(|row| &row.tab))
    }

    /// Why the shown tab has no page, once that is known, unless the person
    /// closed that.
    pub fn failure(&self) -> Option<&str> {
        let row = self.frame.active().filter(|row| !row.loading)?;
        let why = row.navigation_error.as_deref();
        why.filter(|why| *why != NO_PAGE && !self.dismissed.contains(&row.tab.0))
    }

    /// The person closed what [`Self::failure`] says of `tab`, or what the
    /// tab's driver said of the same load.
    pub fn dismiss(&mut self, tab: &Tab) {
        self.dismissed.insert(tab.0.clone());
    }

    /// Where the shown tab goes from the start page, while it loads.
    pub fn first_heading(&self) -> Option<&str> {
        let row = self.frame.active().filter(|row| row.loading)?;
        // In a tab that a page opened, the address could pass for that of what
        // the page wrote into it.
        let heading = self.headings.get(&row.tab.0);
        heading.filter(|_| self.starts_blank()).map(String::as_str)
    }

    pub fn is_closing(&self, tab: &Tab) -> bool {
        self.closing.contains(&tab.0)
    }

    /// Whether a tab is on its way. The first one can wait for a download of
    /// Chromium.
    pub fn is_opening(&self) -> bool {
        self.opening > 0
    }

    /// Whether the start page is in the shown tab, or there is no tab. A blank
    /// tab that a page opened can have what that page wrote into it.
    pub fn starts_blank(&self) -> bool {
        let Some(row) = self.frame.active() else {
            return true;
        };
        let by_person = self.is_opening() || self.opened.contains(&row.tab.0);
        row.url == "about:blank" && by_person
    }

    pub fn error(&self) -> Option<&str> {
        self.error.as_deref().or(self.unsaved.as_deref())
    }

    /// Takes away what [`Self::error`] says.
    pub fn clear_error(&mut self, cx: &mut Context<Self>) {
        if self.error.take().is_none() {
            self.unsaved = None;
        }
        cx.notify();
    }

    /// Whether there is a workspace, or one on its way.
    pub fn is_started(&self) -> bool {
        self.asks.is_some()
    }

    /// Whether the person has tabs, or one on its way.
    pub fn has_tabs(&self) -> bool {
        !self.frame.tabs().is_empty() || self.is_opening() || self.arrival.is_some()
    }

    /// Makes the workspace, unless there is one or it is on its way. It starts
    /// the service, and a browser only for the tabs of the last one. Of those
    /// it shows `shown`, or the one on show then.
    fn start(&mut self, shown: Option<Tab>, cx: &mut Context<Self>) {
        if self.asks.is_some() {
            return;
        }
        let (asks, mut asked) = mpsc::unbounded_channel();
        let (tell, mut told) = mpsc::unbounded_channel();
        let (answers, answered) = mpsc::unbounded_channel();
        self.files.update(cx, |files, _| files.answer_to(answers));
        let running = WORKERS.subscribe();
        let (endpoint, edit) = (self.endpoint.clone(), self.edit.take());
        self.tasks.spawn(async move {
            let _running = running;
            if let Some(edit) = edit {
                edit.await.ok();
            }
            let dir = endpoint.state_dir.clone();
            let mut list = None;
            let ended = start(endpoint, shown, &mut asked, answered, &tell, &mut list).await;
            let left = match list {
                Some((saver, _kept)) => Some(Box::new(Left {
                    saver,
                    asked,
                    _kept,
                })),
                None => {
                    // What the person closed while the service was still to start.
                    for tab in closes(&mut asked) {
                        if let Some(dir) = &dir
                            && let Err(why) = forget_tab(dir, &tab.0).await
                        {
                            eprintln!("{why}");
                        }
                    }
                    None
                }
            };
            if let Err(why) = ended
                && let Err(unheard) = tell.send(Told::Ended(why, left))
                && let Told::Ended(_, Some(left)) = unheard.0
            {
                left.settle();
            }
        });
        self.asks = Some(asks);
        self._listener = Some(cx.spawn(async move |this, cx| {
            while let Some(told) = told.recv().await {
                if this.update(cx, |own, cx| own.take(told, cx)).is_err() {
                    break;
                }
            }
        }));
    }

    pub fn open(&mut self, cx: &mut Context<Self>) {
        self.start(None, cx);
        self.error = None;
        self.opening += 1;
        self.ask(Ask::Tab(TabCommand::Open(None)), cx);
    }

    pub fn control(&mut self, command: TabCommand, cx: &mut Context<Self>) {
        self.error = None;
        match &command {
            TabCommand::Close(tab) if self.asks.is_none() => self.forget_saved(tab, cx),
            TabCommand::Close(tab) => {
                self.closing.insert(tab.0.clone());
                self.end_departure(tab);
            }
            TabCommand::Select(tab) if self.asks.is_none() && self.is_saved(tab) => {
                self.start(Some(tab.clone()), cx);
                return cx.notify();
            }
            // One from the last time gets no answer while those open.
            TabCommand::Select(tab) if self.asks.is_some() && !is_saved(tab) => {
                self.selects.push_back(tab.clone());
            }
            _ => {}
        }
        self.ask(Ask::Tab(command), cx);
    }

    pub fn discover(&mut self, cx: &mut Context<Self>) {
        self.ask(Ask::Discover, cx);
    }

    fn ask(&mut self, ask: Ask, cx: &mut Context<Self>) {
        if let Some(asks) = &self.asks {
            asks.send(ask).ok();
        }
        cx.notify();
    }

    fn take(&mut self, told: Told, cx: &mut Context<Self>) {
        match told {
            Told::Ready(workspace) => self.workspace = Some(workspace),
            Told::Unloaded(urls) => {
                self.unloaded.retain(|id, _| urls.contains_key(id));
                for (id, url) in urls {
                    let tab = Unloaded { url, asked: false };
                    self.unloaded.entry(id).or_insert(tab);
                }
            }
            Told::Reopened(tabs) => {
                let new = |id: String| match tabs.get(&Tab(id.clone())) {
                    Some(tab) => tab.0.clone(),
                    None => id,
                };
                self.closing = self.closing.drain().map(new).collect();
                self.reopened = tabs;
            }
            Told::Unsaved(why) => self.unsaved = why,
            Told::Changed(frame) => {
                self.saved.clear();
                self.frame = *frame;
                let tabs = self.frame.tabs();
                let open = |id: &String| tabs.iter().any(|row| row.tab.0 == *id);
                self.opened.retain(open);
                self.closing.retain(open);
                self.dismissed.retain(open);
                self.headings.retain(|id, _| open(id));
            }
            Told::Answered(command, error) => {
                match &command {
                    TabCommand::Open(_) => {
                        // The session shows a tab as soon as it is open.
                        let row = self.frame.active().filter(|_| error.is_none());
                        let tab = row.map(|row| row.tab.clone());
                        self.opened.extend(tab.iter().map(|tab| tab.0.clone()));
                        self.opening = self.opening.saturating_sub(1);
                        self.arrival = Some(tab);
                    }
                    TabCommand::Close(tab) if error.is_some() => {
                        self.closing.remove(&tab.0);
                    }
                    TabCommand::Select(tab) if self.selects.front() == Some(tab) => {
                        self.selects.pop_front();
                    }
                    _ => {}
                }
                self.error = error;
            }
            Told::Started(tab, url) => {
                self.dismissed.remove(&tab);
                if let Some(left) = self.departures.get(&tab)
                    && left.url == url
                {
                    left.way.going.store(true, Ordering::Relaxed);
                }
                match url.as_str() {
                    "about:blank" => self.headings.remove(&tab),
                    _ => self.headings.insert(tab, url),
                };
            }
            Told::File(news) => self.files.update(cx, |files, cx| files.hear(news, cx)),
            Told::Ended(why, left) => {
                if let Some(left) = left {
                    left.settle();
                }
                self.files.update(cx, |files, cx| files.end(cx));
                self.frame = Frame::default();
                self.workspace = None;
                self.asks = None;
                self.closing.clear();
                self.selects.clear();
                self.dismissed.clear();
                self.departures.clear();
                self.headings.clear();
                self.unloaded.clear();
                self.reopened.clear();
                self.unsaved = None;
                self.read_saved();
                self.arrival = (std::mem::take(&mut self.opening) > 0).then_some(None);
                if self.arrival.is_none() {
                    self.first_address = None;
                }
                self.error = Some(match why == SERVICE_STOPPED && !self.saved.is_empty() {
                    true => STOPPED.into(),
                    false => why,
                });
            }
        }
        cx.notify();
    }
}

/// Starts the service if none runs, and then [`serve`]s.
async fn start(
    endpoint: Endpoint,
    shown: Option<Tab>,
    asked: &mut mpsc::UnboundedReceiver<Ask>,
    answered: mpsc::UnboundedReceiver<Answer>,
    tell: &mpsc::UnboundedSender<Told>,
    list: &mut Option<(Saver, Option<Kept>)>,
) -> Result<(), String> {
    tokio::select! {
        () = tell.closed() => return Ok(()),
        started = timeout(START_WITHIN, endpoint.ensure_service()) => {
            started
                .map_err(|_| NO_ANSWER.to_owned())?
                .map_err(|error| start_failure(&error, &endpoint))?;
        }
    }
    serve(endpoint, shown, asked, answered, tell, list).await
}

/// Makes the workspace, carries out what the window asks and ends the
/// workspace again, once the window's side is gone or the service is. `list`
/// has its tabs then.
async fn serve(
    endpoint: Endpoint,
    shown: Option<Tab>,
    asked: &mut mpsc::UnboundedReceiver<Ask>,
    answered: mpsc::UnboundedReceiver<Answer>,
    tell: &mpsc::UnboundedSender<Told>,
    list: &mut Option<(Saver, Option<Kept>)>,
) -> Result<(), String> {
    let mut kept = match &endpoint.state_dir {
        Some(dir) => match Kept::take_soon(dir).await {
            Ok(None) => return Err(OTHER_APP.into()),
            Ok(kept) => kept,
            Err(error) => {
                tell.send(Told::Unsaved(Some(unsaved(&error)))).ok();
                None
            }
        },
        None => None,
    };
    // Without the lock another app can have them.
    let mut dir = endpoint.state_dir.as_deref().filter(|_| kept.is_some());
    let last = match dir.map(SavedTabs::read).transpose() {
        Err(error) if shown.is_some() => return Err(unread(&error)),
        Err(error) => {
            // What it has may come back another time.
            tell.send(Told::Unsaved(Some(unread(&error)))).ok();
            dir = None;
            None
        }
        Ok(last) => last,
    };
    let mut last = last.unwrap_or_default();
    if let Some(tab) = &shown {
        let at = last.tabs.iter().position(|saved| saved.id == tab.0);
        last.shown = at.ok_or(CLOSED_ELSEWHERE)?;
    }
    if let Some(kept) = &mut kept {
        kept.end(&endpoint).await;
    }
    let why = |error: Error| failure(&error, &endpoint);
    let making = MAKING.lock().await;
    let Some(made) = unless_quit(tell, make(&endpoint)).await else {
        return Ok(());
    };
    let (own, person) = made.map_err(why)?;
    if let Some(kept) = &mut kept {
        kept.write(&own);
    }
    hide(&own);
    drop(making);
    let created_ms = Some(own.created_ms).filter(|made| *made != 0);
    let bound = LocalEndpoint::from(&person).for_session(&own.id, created_ms);
    // Before the first tab: a page asks nobody while no app is there.
    let Some(app) = unless_quit(tell, files::attach(&bound, &own.id)).await else {
        if let Some(kept) = &mut kept {
            kept.end(&endpoint).await;
        }
        return Ok(());
    };
    let (hear, news) = mpsc::unbounded_channel();
    let hear = |news| drop(hear.send(news));
    let workspace = Workspace {
        id: own.id.clone(),
        created_ms,
        endpoint: person.clone(),
    };
    tell.send(Told::Ready(workspace)).ok();
    let mut saver = Saver::new(dir, own.created_ms, last.clone());
    let mut meanwhile = Meanwhile::default();
    let ran = tokio::select! {
        // What the person asked for last, such as a close, counts.
        biased;
        ran = run(&person, last, &mut saver, &mut *asked, &mut meanwhile, news, tell) => ran,
        () = tell.closed() => Ok(()),
        never = files::relay(&bound, &own.id, app, answered, hear) => match never {},
    };
    let left = std::iter::from_fn(|| asked.try_recv().ok());
    settle(&mut saver, meanwhile.later.drain(..).chain(left));
    // Otherwise the browser is gone, and its tabs come back.
    if ran.is_ok() {
        saver.write();
    }
    match &mut kept {
        Some(kept) => kept.end(&endpoint).await,
        None => drop(timeout(END_WITHIN, end(&endpoint, &own)).await),
    }
    *list = Some((saver, kept));
    ran.map_err(|error| match error {
        ActionError::Sdk(Error::Protocol(why)) if [SERVICE_STOPPED, CRASHED].contains(&&*why) => {
            why
        }
        ActionError::Sdk(error) => failure(&error, &endpoint),
        error => error.to_string(),
    })
}

/// What `work` comes to. `None` when it still hangs a moment after the app
/// quit: what the person closed is yet to be written then.
async fn unless_quit<T>(
    tell: &mpsc::UnboundedSender<Told>,
    work: impl Future<Output = T>,
) -> Option<T> {
    tokio::select! {
        done = work => Some(done),
        () = async {
            tell.closed().await;
            tokio::time::sleep(HANGS_AFTER).await;
        } => None,
    }
}

/// A new workspace, and how to act in it for the person. It has what they
/// signed in to in the last one.
async fn make(endpoint: &Endpoint) -> Result<(SessionKey, Endpoint), Error> {
    let mut owner = endpoint.for_person().await?;
    let grant = match owner.browser().create_person_workspace().await {
        // An older service that still runs keeps no sign-ins.
        Err(error) if error.code() == Some(ErrorCode::Unsupported) => {
            // The oldest hang up on a request they do not know.
            owner = endpoint.for_person().await?;
            let options = WorkspaceOptions::new(WorkspaceEngine::Chromium);
            owner.create_workspace_on(options).await?
        }
        made => made?,
    };
    let sessions = owner.browser().list_sessions().await?;
    let made = sessions.iter().find(|made| made.id == grant.workspace);
    let own = SessionKey {
        created_ms: made.map_or(0, |made| made.created_ms),
        id: grant.workspace,
    };
    let person = Endpoint {
        host_token: Some(grant.host_token),
        ..endpoint.clone()
    };
    Ok((own, person))
}

/// Ends the workspace, unless its service is gone: the next one may have
/// given the id to an agent's session.
async fn end(endpoint: &Endpoint, own: &SessionKey) -> Result<(), Error> {
    let mut owner = endpoint.for_person().await?;
    let sessions = owner.browser().list_sessions().await?;
    let ends = |open: &&SessionInfo| is(open, own) && open.state != SessionState::Ending;
    if sessions.iter().find(ends).is_some() {
        owner.browser().end_session(&own.id).await?;
    }
    Ok(())
}

/// The tabs the person asked to close that nobody got to.
fn closes(asked: &mut mpsc::UnboundedReceiver<Ask>) -> Vec<Tab> {
    let left = std::iter::from_fn(|| asked.try_recv().ok());
    left.filter_map(|ask| match ask {
        Ask::Tab(TabCommand::Close(tab)) => Some(tab),
        _ => None,
    })
    .collect()
}

/// Takes a tab off the list on disk while no worker has it.
async fn forget_tab(dir: &Path, id: &str) -> Result<(), String> {
    let kept = Kept::take_soon(dir).await;
    let kept = kept.map_err(|error| unsaved(&error))?;
    let _kept = kept.ok_or(OTHER_APP)?;
    let mut saved = SavedTabs::read(dir).map_err(|error| unread(&error))?;
    saved.remove(id);
    saved.write(dir).map_err(|error| unsaved(&error))
}

fn saved_row(tab: SavedTab) -> TabRow {
    let mut row = TabRow::new(Tab(tab.id));
    (row.url, row.title) = (tab.url, tab.title);
    row
}

/// What the person asked for while the tabs of the last workspace open.
#[derive(Default)]
struct Meanwhile {
    /// The one of the list on disk to show, once chosen.
    shown: Option<Tab>,
    closed: HashSet<Tab>,
    /// What waits until they are open.
    later: VecDeque<Ask>,
}

impl Meanwhile {
    fn take(&mut self, ask: Ask, saver: &mut Saver) {
        match ask {
            // One chosen after another was asked for shows after it.
            Ask::Tab(TabCommand::Select(tab)) if is_saved(&tab) && self.later.is_empty() => {
                self.shown = Some(tab);
            }
            Ask::Tab(TabCommand::Close(tab)) if is_saved(&tab) => {
                saver.forget(&tab);
                self.closed.insert(tab);
            }
            ask => self.later.push_back(ask),
        }
    }
}

/// Opens the tabs of the last workspace again, without their pages, and shows
/// the one that was on show or that the person chose. What each was, by its
/// new tab. `None` once the app quits.
async fn reopen(
    session: &mut Session,
    last: SavedTabs,
    saver: &mut Saver,
    asked: &mut mpsc::UnboundedReceiver<Ask>,
    meanwhile: &mut Meanwhile,
) -> Result<Option<Vec<(Tab, SavedTab)>>, ActionError> {
    let on_show = last.tabs.get(last.shown).map(|tab| Tab(tab.id.clone()));
    let mut open: Vec<(Tab, SavedTab)> = Vec::with_capacity(last.tabs.len());
    for saved in last.tabs {
        while let Ok(ask) = asked.try_recv() {
            meanwhile.take(ask, saver);
        }
        if meanwhile.closed.contains(&Tab(saved.id.clone())) {
            continue;
        }
        let command = TabCommand::Open(None);
        {
            // The first one can wait for a download of Chromium.
            let mut opens = std::pin::pin!(act(session, &command));
            loop {
                tokio::select! {
                    done = opens.as_mut() => break done?,
                    ask = asked.recv() => match ask {
                        Some(ask) => meanwhile.take(ask, saver),
                        None => return Ok(None),
                    },
                }
            }
        }
        let row = session.frame().active().map(|row| row.tab.clone());
        open.extend(row.map(|tab| (tab, saved)));
    }
    while let Ok(ask) = asked.try_recv() {
        meanwhile.take(ask, saver);
    }
    // Those that were open already.
    let is_closed = |saved: &SavedTab| meanwhile.closed.contains(&Tab(saved.id.clone()));
    for (tab, _) in open.iter().filter(|(_, saved)| is_closed(saved)) {
        saver.closes(tab);
        if refusal(act(session, &TabCommand::Close(tab.clone())).await)?.is_some() {
            saver.stays(tab);
        }
    }
    let mut stay = open.iter().filter(|(_, saved)| !is_closed(saved));
    let tab_of = |id: &Tab| stay.clone().find(|(_, saved)| saved.id == id.0);
    let shown = meanwhile.shown.as_ref().and_then(tab_of);
    let shown = shown.or_else(|| on_show.as_ref().and_then(tab_of));
    if let Some((tab, _)) = shown.or_else(|| stay.next()) {
        act(session, &TabCommand::Select(tab.clone())).await?;
    }
    Ok(Some(open))
}

async fn run(
    person: &Endpoint,
    last: SavedTabs,
    saver: &mut Saver,
    asked: &mut mpsc::UnboundedReceiver<Ask>,
    meanwhile: &mut Meanwhile,
    mut news: mpsc::UnboundedReceiver<News>,
    tell: &mpsc::UnboundedSender<Told>,
) -> Result<(), ActionError> {
    let mut session = Session::connect(person).await?;
    session.refresh_dev_servers();
    let mut shown = Frame::default();
    let mut headings = Headings::default();
    let mut empty = EmptyTabs::default();
    let mut reasons = JoinSet::<(Tab, u64, Option<String>)>::new();
    let open = reopen(&mut session, last, saver, asked, meanwhile).await?;
    let Some(open) = open else { return Ok(()) };
    let reopened: HashMap<_, _> = (open.iter())
        .map(|(tab, saved)| (Tab(saved.id.clone()), tab.clone()))
        .collect();
    tell.send(Told::Reopened(reopened.clone())).ok();
    saver.reopens(reopened.clone());
    let current = |tab: Tab| reopened.get(&tab).cloned().unwrap_or(tab);
    let mut unloaded: HashMap<_, _> = open
        .into_iter()
        .map(|(tab, saved)| (tab.0, saved))
        .collect();
    let mut told_unloaded = 0;
    loop {
        let frame = session.frame();
        unloaded.retain(|id, _| {
            let row = frame.tabs().iter().find(|row| row.tab.0 == *id);
            row.is_some_and(|row| row.url == "about:blank")
        });
        if told_unloaded != unloaded.len() {
            told_unloaded = unloaded.len();
            let urls = unloaded
                .iter()
                .map(|(id, tab)| (id.clone(), tab.url.clone()));
            tell.send(Told::Unloaded(urls.collect())).ok();
        }
        let frame = readable(frame, &headings, &unloaded);
        saver.note(&frame, &headings);
        if let Some(why) = saver.take_news() {
            tell.send(Told::Unsaved(why)).ok();
        }
        let frame = heading(frame, &headings);
        if frame != shown {
            shown.clone_from(&frame);
            tell.send(Told::Changed(Box::new(frame))).ok();
        }
        tokio::select! {
            () = saver.due() => if let Some(tab) = saver.tick() {
                // The service hears of a browser's end from the next call that
                // needs it, and says so in an event.
                match session.tabs.requests().tab_info(&tab).await {
                    Ok(_) | Err(Error::Service(_)) => {}
                    Err(error) => return Err(error.into()),
                }
            },
            ask = async {
                match meanwhile.later.pop_front() {
                    Some(ask) => Some(ask),
                    None => asked.recv().await,
                }
            } => match ask {
                None => return Ok(()),
                Some(Ask::Discover) => session.refresh_dev_servers(),
                Some(Ask::Goes(tab, url)) => {
                    headings.enter(tab, url);
                    saver.note(&readable(session.frame(), &headings, &unloaded), &headings);
                    // At once, since the service can stop.
                    saver.write();
                }
                Some(Ask::Tab(command)) => {
                    let command = match command {
                        TabCommand::Select(tab) => TabCommand::Select(current(tab)),
                        TabCommand::Close(tab) => TabCommand::Close(current(tab)),
                        command => command,
                    };
                    // Before the close, which can wait: the app may quit.
                    if let TabCommand::Close(tab) = &command {
                        let frame = readable(session.frame(), &headings, &unloaded);
                        saver.close(tab, &frame, &headings);
                    }
                    let error = refusal(act(&mut session, &command).await)?;
                    if let (TabCommand::Close(tab), Some(_)) = (&command, &error) {
                        saver.stays(tab);
                    }
                    let frame = readable(session.frame(), &headings, &unloaded);
                    let frame = heading(frame, &headings);
                    tell.send(Told::Changed(Box::new(frame))).ok();
                    tell.send(Told::Answered(command, error)).ok();
                }
            },
            () = until_due(headings.due()) => headings.give_up(Instant::now()),
            Some(news) = news.recv() => {
                if let News::Asked { tab, want: AppWant::Download { .. }, .. } = &news {
                    empty.asked = Some((tab.clone(), Instant::now()));
                    empty.leave(person, &mut session).await?;
                }
                tell.send(Told::File(news)).ok();
            }
            Some(look) = empty.looks.join_next() => {
                if let Ok(look) = look {
                    look.settle(&mut session).await?;
                }
            }
            Some(reason) = reasons.join_next() => {
                if let Ok((tab, number, Some(why))) = reason {
                    headings.explain(&tab, number, why);
                }
            }
            event = session.recv() => {
                let SessionEvent::Browser(event) = event? else { continue };
                // An address the person entered is known before its load is.
                while let Ok(ask) = asked.try_recv() {
                    match ask {
                        Ask::Goes(tab, url) => {
                            headings.enter(tab, url);
                            let frame = readable(session.frame(), &headings, &unloaded);
                            saver.note(&frame, &headings);
                            saver.write();
                        }
                        ask => meanwhile.later.push_back(ask),
                    }
                }
                headings.follow(&event);
                match &event {
                    Event::NavigationStarted { tab, url } if !is_error_page(url) => {
                        tell.send(Told::Started(tab.clone(), url.clone())).ok();
                    }
                    Event::NavigationCommitted { tab, url } if is_error_page(url) => {
                        let tab = Tab(tab.clone());
                        if let Some((number, url)) = headings.failure(&tab) {
                            let (person, url) = (person.clone(), url.to_owned());
                            reasons.spawn(async move {
                                let why = reason(&person, &tab, &url).await;
                                (tab, number, why)
                            });
                        }
                    }
                    Event::TabClosed { tab } => {
                        empty.openers.remove(tab);
                        saver.left(tab);
                    }
                    Event::BrowserExited { crashed: true } if saver.has_tabs() => {
                        return Err(ActionError::Sdk(Error::Protocol(CRASHED.into())));
                    }
                    _ => {}
                }
                // The window's own opens are listed before their event comes.
                let by_page = match &event {
                    Event::TabOpened { tab, .. } => Some(Tab(tab.clone())),
                    _ => None,
                };
                let by_page = by_page.filter(|tab| session.tabs().get(tab).is_none());
                let opener = session.frame().active().map(|row| row.tab.clone());
                session.apply_event(&event).await?;
                empty.follow(&event);
                if let Some(tab) = by_page {
                    empty.openers.extend(opener.map(|opener| (tab.0.clone(), opener)));
                    if !opened_behind(person, &tab).await {
                        refusal(act(&mut session, &TabCommand::Select(tab)).await)?;
                    }
                }
                empty.leave(person, &mut session).await?;
            }
        }
    }
}

/// Why `tab` has no page of `url`.
async fn reason(person: &Endpoint, tab: &Tab, url: &str) -> Option<String> {
    let asks = async {
        let token = person.person_token().await?;
        let mut client = Client::connect(&person.socket, &token).await?;
        failed_load(&mut client, tab, url).await
    };
    let why = timeout(RELEASED_WITHIN, asks).await;
    why.ok().and_then(Result::ok).flatten()
}

async fn until_due(due: Option<Instant>) {
    match due {
        Some(due) => tokio::time::sleep_until(due).await,
        None => std::future::pending().await,
    }
}

/// Whether the person asked for `tab` behind the shown one. One that the
/// service no longer lists has no page to show either way.
async fn opened_behind(person: &Endpoint, tab: &Tab) -> bool {
    let listed = async {
        let token = person.person_token().await?;
        let mut client = Client::connect(&person.socket, &token).await?;
        client.list_tabs().await
    };
    let Ok(Ok(tabs)) = timeout(RELEASED_WITHIN, listed).await else {
        return false;
    };
    tabs.iter().any(|row| row.tab == *tab && row.opened_behind)
}

/// The tabs that a page opened for a file to save. They never get a page, and
/// the tab whose page opened them asks about the file.
#[derive(Default)]
struct EmptyTabs {
    /// Of the tabs that a page opened, by id, until they have a page: the tab
    /// on show then. A page opens one only on the person's click.
    openers: HashMap<String, Tab>,
    /// The last of them that got no page, with its opener, and the last tab
    /// that asked about a download. For such a tab the two come together, in
    /// any order.
    failed: Option<(Tab, Tab, Instant)>,
    asked: Option<(Tab, Instant)>,
    /// Looks into those to close. The window lets go of a tab on show first.
    looks: JoinSet<Look>,
}

/// What a look into a tab found.
struct Look {
    tab: Tab,
    /// Whether a page wrote into it, if that is known.
    written: Option<bool>,
    /// The tab to which the window went from it for the look, and when.
    left_for: Option<(Tab, Instant)>,
}

impl Look {
    /// Closes the tab, or goes back to it if it has something to show. The
    /// person stays where they went meanwhile, or have been for a while.
    async fn settle(self, session: &mut Session) -> Result<(), ActionError> {
        match (self.written, self.left_for) {
            (Some(false), _) => close_empty(session, self.tab).await,
            (Some(true), Some((to, left)))
                if left.elapsed() < TOGETHER
                    && session.frame().active().is_some_and(|row| row.tab == to) =>
            {
                refusal(act(session, &TabCommand::Select(self.tab)).await).map(drop)
            }
            _ => Ok(()),
        }
    }
}

impl EmptyTabs {
    fn follow(&mut self, event: &Event) {
        match event {
            Event::NavigationCommitted { tab, url } if url != "about:blank" => {
                self.openers.remove(tab);
            }
            // It is on its way to something else.
            Event::NavigationStarted { tab, .. } => {
                self.failed.take_if(|(failed, ..)| failed.0 == *tab);
            }
            Event::NavigationFailed { tab, .. } => {
                if let Some(opener) = self.openers.get(tab) {
                    self.failed = Some((Tab(tab.clone()), opener.clone(), Instant::now()));
                }
            }
            _ => {}
        }
    }

    /// Goes back from a tab that turned out to be a download only.
    async fn leave(&mut self, person: &Endpoint, session: &mut Session) -> Result<(), ActionError> {
        let (Some((tab, opener, failed)), Some((asker, asked))) = (&self.failed, &self.asked)
        else {
            return Ok(());
        };
        let apart = failed.max(asked).duration_since(*failed.min(asked));
        if opener != asker || apart > TOGETHER || !is_empty(session, tab) {
            return Ok(());
        }
        let (tab, opener) = (tab.clone(), opener.clone());
        (self.failed, self.asked) = (None, None);
        let mut left_for = None;
        if session.frame().active().is_some_and(|row| row.tab == tab) {
            refusal(act(session, &TabCommand::Select(opener.clone())).await)?;
            left_for = Some((opener, Instant::now()));
        }
        let person = person.clone();
        self.looks.spawn(async move {
            let written = timeout(LOOKED_WITHIN, is_written(&person, &tab)).await;
            let written = written.ok().and_then(Result::ok);
            Look {
                tab,
                written,
                left_for,
            }
        });
        Ok(())
    }
}

/// Closes a tab with nothing in it, unless the person went to it or it is on
/// its way to a page.
async fn close_empty(session: &mut Session, tab: Tab) -> Result<(), ActionError> {
    let active = session.frame().active().is_some_and(|row| row.tab == tab);
    if active || !is_empty(session, &tab) {
        return Ok(());
    }
    refusal(act(session, &TabCommand::Close(tab)).await).map(drop)
}

/// Whether `tab` is open, without a page and without one on its way.
fn is_empty(session: &Session, tab: &Tab) -> bool {
    let row = session.tabs().get(tab);
    row.is_some_and(|row| !row.loading && matches!(row.url.as_str(), "" | "about:blank"))
}

/// Whether a page wrote anything into `tab`: it can, into a tab it opened.
/// Waits until nobody drives the tab.
async fn is_written(person: &Endpoint, tab: &Tab) -> Result<bool, Error> {
    let token = person.person_token().await?;
    let mut client = Client::connect(&person.socket, &token).await?;
    loop {
        match client.snapshot(tab).await {
            // The line that an empty page has too.
            Ok(seen) => return Ok(seen.content.text.trim() != "- document"),
            Err(error) if error.code() == Some(ErrorCode::UnderHumanControl) => {}
            Err(error) => return Err(error),
        }
        tokio::time::sleep(LOOK_AGAIN).await;
    }
}

/// `frame` with the address the person knows for a tab whose page did not
/// load, or not yet since the last time.
fn readable(mut frame: Frame, headings: &Headings, unloaded: &HashMap<String, SavedTab>) -> Frame {
    for row in frame.tabs.tabs_mut() {
        if let Some(saved) = unloaded
            .get(&row.tab.0)
            .filter(|_| row.url == "about:blank")
        {
            // The person may have sent it somewhere else since.
            let goes = headings.started(&row.tab).filter(|_| row.loading);
            let goes = goes.filter(|url| *url != "about:blank");
            row.url = goes.unwrap_or(&saved.url).to_owned();
            if row.url == saved.url {
                row.title.clone_from(&saved.title);
            }
        } else if is_error_page(&row.url) {
            let failure = headings.failure(&row.tab).map(|(_, url)| url);
            let url = failure.or_else(|| headings.started(&row.tab));
            row.url = url.unwrap_or_default().to_owned();
            row.title = NO_PAGE.into();
            let why = headings.why_failed(&row.tab).unwrap_or(NO_PAGE);
            row.navigation_error = Some(why.to_owned());
        }
    }
    frame
}

/// Why the service refused one command. Any other error ends the connection.
fn refusal(done: Result<(), ActionError>) -> Result<Option<String>, ActionError> {
    match done {
        Ok(()) => Ok(None),
        // What the service says of it is for agents.
        Err(ActionError::Sdk(error)) if error.code() == Some(ErrorCode::UnderHumanControl) => Ok(
            Some("This tab is still busy. Try again in a moment.".into()),
        ),
        Err(
            error @ (ActionError::InvalidAddress
            | ActionError::Unsupported(_)
            | ActionError::Sdk(Error::Service(_))),
        ) => Ok(Some(error.to_string())),
        Err(error) => Err(error),
    }
}

/// Carries out `command`, and asks again while the service cannot yet. The
/// window drives the tab it shows on another connection, and lets go of it
/// just before it asks to close it. The first tab waits for Chromium.
async fn act(session: &mut Session, command: &TabCommand) -> Result<(), ActionError> {
    let asked = Instant::now();
    loop {
        let done = session.act(Action::Tab(command.clone())).await;
        let code = match &done {
            Err(ActionError::Sdk(error)) => error.code(),
            _ => None,
        };
        let (within, wait) = match (command, code) {
            (TabCommand::Close(_), Some(ErrorCode::UnderHumanControl)) => {
                (RELEASED_WITHIN, Duration::from_millis(50))
            }
            (TabCommand::Open(_), Some(ErrorCode::BrowserInstalling)) => {
                (INSTALLED_WITHIN, Duration::from_secs(1))
            }
            _ => return done,
        };
        if asked.elapsed() >= within {
            return done;
        }
        tokio::time::sleep(wait).await;
    }
}

/// The size of a page shown in `area`.
pub(super) fn page_sides(area: [f64; 2]) -> [f64; 2] {
    area.map(|side| side.clamp(*SIDES.start(), *SIDES.end()).round())
}

/// Drives one of these tabs. Its page gets the size of the page area, where an
/// agent's tab keeps the size its agent works in.
pub(super) struct OwnDriver {
    drive: DialogDriver,
    person: LocalEndpoint,
    tab: Tab,
    /// The size the page is still to get.
    owed: Option<[f64; 2]>,
    pressed: bool,
    unsent: Unsent,
}

impl OwnDriver {
    pub fn new(
        person: impl Into<LocalEndpoint>,
        session: String,
        tab: Tab,
        unsent: Unsent,
    ) -> Self {
        let person = person.into();
        Self {
            drive: DialogDriver::new(person.clone(), session, tab.clone())
                .taking_within(RELEASED_WITHIN),
            person,
            tab,
            owed: None,
            pressed: false,
            unsent,
        }
    }

    async fn resize(&self, area: [f64; 2]) -> Result<(), Error> {
        let [width, height] = page_sides(area).map(|side| side as u32);
        let viewport = Viewport::new(width, height, 1.0);
        let person = self.person.endpoint();
        let token = person.person_token().await?;
        let mut client = Client::connect(&person.socket, &token).await?;
        client.set_viewport(&self.tab, Some(viewport)).await
    }

    /// Gives the page the size it is owed, but not under a held button or a
    /// dialog. The service sizes a tab only while nobody drives it.
    async fn settle_size(&mut self) {
        if self.pressed || self.reach() != Reach::Open {
            return;
        }
        let Some(size) = self.owed.take() else { return };
        let driving = self.driving();
        if driving && self.drive.hand_back().await.is_err() {
            self.owed = Some(size);
            return;
        }
        let resized = timeout(RELEASED_WITHIN, self.resize(size)).await;
        if driving && self.drive.take().await.is_err() {
            self.hang_up();
        }
        // Soon it is free again. Any other answer stays the same.
        if let Ok(Err(error)) = resized
            && matches!(
                error.code(),
                Some(ErrorCode::UnderHumanControl | ErrorCode::DialogOpen)
            )
        {
            self.owed = Some(size);
        }
    }
}

impl Drive for OwnDriver {
    fn driving(&self) -> bool {
        self.drive.driving()
    }

    fn taken_by_input(&self) -> bool {
        self.drive.taken_by_input()
    }

    fn reach(&self) -> Reach {
        self.drive.reach()
    }

    async fn take(&mut self) -> Result<(), DriveError> {
        self.drive.take().await
    }

    async fn send(&mut self, input: DriveInput) -> Result<Sent, DriveError> {
        self.send_press(input, Press::default()).await
    }

    async fn send_press(&mut self, input: DriveInput, press: Press) -> Result<Sent, DriveError> {
        match input {
            DriveInput::Down { .. } => self.pressed = true,
            DriveInput::Up { .. } | DriveInput::Click { .. } => self.pressed = false,
            _ => {}
        }
        self.drive.send_press(input, press).await
    }

    async fn load(&mut self, input: DriveInput) -> Result<(), DriveError> {
        if !self.unsent.start(&input) {
            return Ok(());
        }
        if let Some(before) = self.unsent.before()
            && before.settle().await
        {
            self.unsent.sent(&input);
            return Ok(());
        }
        let loaded = self.drive.load(input.clone()).await;
        self.unsent.sent(&input);
        loaded
    }

    async fn copy(&mut self, cut: bool) -> Result<String, DriveError> {
        self.drive.copy(cut).await
    }

    async fn paste(&mut self, text: String) -> Result<(), DriveError> {
        self.drive.paste(text).await
    }

    async fn cancel_composition(&mut self) {
        self.drive.cancel_composition().await;
    }

    async fn set_density(&mut self, scale: f64) -> bool {
        self.drive.set_density(scale).await
    }

    /// Always `true`: what cannot be done now follows with a poll. The loop's
    /// own retry waits longer than the time between two polls, which start it
    /// over.
    async fn lay_out(&mut self, size: [f64; 2], _: f64) -> bool {
        self.owed = Some(size);
        self.settle_size().await;
        true
    }

    fn polls(&self) -> bool {
        self.drive.polls()
    }

    async fn watched(&mut self, poll: bool) -> Result<Option<WatchedDialogState>, DriveError> {
        let before = self.reach();
        let watched = self.drive.watched(poll).await?;
        // A dialog ends a press: no release follows it.
        if self.reach() == Reach::Blocked {
            self.pressed = false;
            // Nor does the tab go anywhere.
            self.unsent.forget();
        }
        // The window hears of a page that opened first: it takes no keys for
        // it until then, and the size can take long.
        if poll && self.reach() == before {
            self.settle_size().await;
        }
        Ok(watched)
    }

    async fn answer(
        &mut self,
        id: u64,
        accept: bool,
        text: Option<String>,
    ) -> Result<Option<WatchedDialogState>, DriveError> {
        self.drive.answer(id, accept, text).await
    }

    async fn hand_back(&mut self) -> Result<(), DriveError> {
        self.drive.hand_back().await
    }

    fn hang_up(&mut self) {
        self.pressed = false;
        self.unsent.forget();
        self.drive.hang_up();
    }
}

#[cfg(all(test, unix))]
#[path = "../../tests/support/daemon.rs"]
mod daemon;

#[cfg(test)]
impl OwnTabs {
    /// Puts `frame` in a workspace no service has, and hands out what the
    /// window asks for.
    pub(super) fn pretend(
        &mut self,
        change: impl FnOnce(&mut Frame),
        cx: &mut Context<Self>,
    ) -> tests::Asked {
        let (asks, asked) = mpsc::unbounded_channel();
        self.asks = Some(asks);
        self.workspace = Some(Workspace {
            id: "w9".into(),
            created_ms: None,
            endpoint: self.endpoint.clone(),
        });
        self.change(change, cx);
        let tabs = self.frame.tabs().iter();
        self.opened.extend(tabs.map(|row| row.tab.0.clone()));
        cx.notify();
        tests::Asked(asked)
    }

    pub(super) fn change(&mut self, change: impl FnOnce(&mut Frame), cx: &mut Context<Self>) {
        let mut frame = self.frame.clone();
        change(&mut frame);
        self.take(Told::Changed(Box::new(frame)), cx);
    }

    /// The tabs of the last workspace are open again, with `shown` on show:
    /// what the worker tells of it, one after the other.
    pub(super) fn reopens(
        &mut self,
        step: usize,
        tabs: &[(&str, &str)],
        shown: &str,
        cx: &mut Context<Self>,
    ) {
        let new = tabs.iter().map(|(id, _)| Tab((*id).into()));
        let ids = self.saved.iter().map(|row| row.tab.clone()).zip(new);
        let ids = ids.collect();
        let urls = tabs.iter().map(|(id, url)| ((*id).into(), (*url).into()));
        let urls = urls.collect();
        let mut frame = Frame::default();
        for (id, url) in tabs {
            frame.opened(Tab((*id).into()));
            frame.tabs.tab_mut(id).unwrap().url = (*url).into();
        }
        assert!(frame.tabs.select(&Tab(shown.into())));
        let told = match step {
            0 => Told::Ready(Workspace {
                id: "w9".into(),
                created_ms: None,
                endpoint: self.endpoint.clone(),
            }),
            1 => Told::Reopened(ids),
            2 => Told::Unloaded(urls),
            _ => Told::Changed(Box::new(frame)),
        };
        self.take(told, cx);
    }

    pub(super) fn cannot_save(&mut self, cx: &mut Context<Self>) {
        self.take(Told::Unsaved(Some("No room.".into())), cx);
    }

    pub(super) fn starts(&mut self, tab: &str, url: &str, cx: &mut Context<Self>) {
        self.take(Told::Started(tab.into(), url.into()), cx);
    }

    pub(super) fn departing(&self) -> Vec<String> {
        self.departures.keys().cloned().collect()
    }

    pub(super) fn stop(&mut self, cx: &mut Context<Self>) {
        self.take(Told::Ended(SERVICE_STOPPED.into(), None), cx);
    }

    pub(super) fn answer(
        &mut self,
        command: TabCommand,
        error: Option<&str>,
        cx: &mut Context<Self>,
    ) {
        self.take(Told::Answered(command, error.map(str::to_owned)), cx);
    }
}

#[cfg(test)]
pub(super) mod tests {
    use super::*;
    use clast_browser_sdk::ErrorBody;

    /// What a window asked for.
    pub struct Asked(pub(super) mpsc::UnboundedReceiver<Ask>);

    impl Asked {
        /// The commands since the last call.
        pub fn commands(&mut self) -> Vec<TabCommand> {
            let asks = std::iter::from_fn(|| self.0.try_recv().ok());
            asks.filter_map(|ask| match ask {
                Ask::Tab(command) => Some(command),
                Ask::Goes(..) | Ask::Discover => None,
            })
            .collect()
        }

        /// Where the person sent which tab since the last call.
        pub fn goes(&mut self) -> Vec<(String, Option<String>)> {
            let asks = std::iter::from_fn(|| self.0.try_recv().ok());
            asks.filter_map(|ask| match ask {
                Ask::Goes(tab, url) => Some((tab.0, url)),
                Ask::Tab(_) | Ask::Discover => None,
            })
            .collect()
        }
    }

    #[test]
    fn a_page_that_did_not_load_keeps_the_address_the_person_knows() {
        let mut frame = Frame::default();
        for id in ["t1", "t2"] {
            frame.opened(Tab(id.into()));
            let url = "chrome-error://chromewebdata/".into();
            let tab = id.into();
            frame.apply(&Event::UrlChanged { tab, url });
        }
        let headings = Headings::of(&[("t1", "https://nowhere.test/")]);
        let frame = readable(frame, &headings, &HashMap::new());
        let shown = |at: usize| {
            (
                frame.tabs()[at].url.as_str(),
                frame.tabs()[at].title.as_str(),
            )
        };
        assert_eq!(shown(0), ("https://nowhere.test/", "Page did not load"));
        assert_eq!(shown(1), ("", "Page did not load"));
        assert!(
            frame
                .tabs()
                .iter()
                .all(|row| row.navigation_error.is_some())
        );
    }

    #[test]
    fn a_tab_from_the_last_time_shows_where_it_goes_until_it_has_a_page() {
        let mut frame = Frame::default();
        frame.opened(Tab("t1".into()));
        let saved = SavedTab {
            url: "https://one.test/".into(),
            title: "One".into(),
            ..SavedTab::default()
        };
        let unloaded = HashMap::from([("t1".to_owned(), saved)]);
        let shown = |frame: &Frame, started: &str| {
            let headings = Headings::of(&[("t1", started)]);
            let frame = readable(frame.clone(), &headings, &unloaded);
            (frame.tabs()[0].url.clone(), frame.tabs()[0].title.clone())
        };
        let one = ("https://one.test/".to_owned(), "One".to_owned());
        assert_eq!(shown(&frame, "about:blank"), one);
        frame.tabs.tab_mut("t1").unwrap().loading = true;
        assert_eq!(shown(&frame, "about:blank"), one);
        assert_eq!(shown(&frame, "https://one.test/"), one);
        let two = "https://two.test/";
        assert_eq!(shown(&frame, two), (two.into(), String::new()));
        // It answered with a file.
        frame.tabs.tab_mut("t1").unwrap().loading = false;
        assert_eq!(shown(&frame, two), one);
    }

    /// The window hears of the end of the service a moment after the worker.
    #[test]
    fn what_the_person_does_before_the_window_hears_of_the_end_is_kept() {
        let dir = tempfile::tempdir().unwrap();
        let mut frame = Frame::default();
        for id in ["t1", "t2"] {
            frame.opened(Tab(id.into()));
            let (tab, url) = (id.to_owned(), format!("https://{id}.test/"));
            frame.apply(&Event::UrlChanged { tab, url });
        }
        let mut saver = Saver::new(Some(dir.path()), 1, SavedTabs::default());
        saver.note(&frame, &Headings::default());
        saver.write();
        let (asks, asked) = mpsc::unbounded_channel();
        let left = Left {
            saver,
            asked,
            _kept: None,
        };
        let url = "https://new.test/".to_owned();
        asks.send(Ask::Goes(Tab("t3".into()), Some(url.clone())))
            .unwrap();
        let close = TabCommand::Close(Tab("t1".into()));
        asks.send(Ask::Tab(close)).unwrap();
        left.settle();
        let saved = SavedTabs::read(dir.path()).unwrap().tabs;
        let saved: Vec<_> = saved.into_iter().map(|tab| tab.url).collect();
        assert_eq!(saved, ["https://t2.test/".to_owned(), url]);
    }

    #[test]
    fn only_the_address_entered_last_is_still_to_be_sent() {
        let go = |url: &str| DriveInput::Navigate { url: url.into() };
        let (one, two) = (go("https://one.test/"), go("https://two.test/"));
        let left = |change: &dyn Fn(&Unsent)| {
            let unsent = Unsent::default();
            unsent.note(&one);
            change(&unsent);
            unsent.leave().map(|(url, sending, _)| (url.len(), sending))
        };
        let length = "https://one.test/".len();
        assert_eq!(left(&|_| ()), Some((length, false)));
        assert_eq!(
            left(&|unsent| assert!(unsent.start(&one))),
            Some((length, true))
        );
        assert_eq!(left(&|unsent| unsent.sent(&one)), None);
        assert_eq!(left(&|unsent| unsent.note(&DriveInput::Stop)), None);
        assert_eq!(left(&|unsent| unsent.forget()), None);
        // The one before is on its way when the person enters another.
        let unsent = Unsent::default();
        unsent.note(&one);
        assert!(unsent.start(&one));
        unsent.note(&two);
        unsent.sent(&one);
        let (url, sending, _) = unsent.leave().unwrap();
        assert_eq!((url.as_str(), sending), ("https://two.test/", false));
        assert!(!unsent.start(&two), "the window sends it now");
    }

    #[test]
    fn a_tab_that_is_not_free_yet_says_so_to_the_person() {
        let refused = |code| {
            let message = "wait for handed_back, then take a new snapshot".into();
            let error = Error::Service(ErrorBody { code, message });
            refusal(Err(ActionError::Sdk(error))).unwrap().unwrap()
        };
        let busy = refused(ErrorCode::UnderHumanControl);
        assert_eq!(busy, "This tab is still busy. Try again in a moment.");
        assert!(refused(ErrorCode::Engine).contains("snapshot"));
    }

    #[tokio::test]
    async fn one_app_at_a_time_keeps_the_name_of_its_workspace() {
        let dir = tempfile::tempdir().unwrap();
        let key = |created_ms| SessionKey {
            id: "w3".into(),
            created_ms,
        };
        let mut kept = Kept::take(dir.path()).unwrap().unwrap();
        assert_eq!(kept.read(), None);
        for created_ms in [1234, 5] {
            kept.write(&key(created_ms));
            assert_eq!(kept.read(), Some(key(created_ms)));
        }
        assert!(
            Kept::take(dir.path()).unwrap().is_none(),
            "the app still runs"
        );
        drop(kept);
        // On Linux, a process that another test starts has a copy of the
        // locked file until it runs its own program.
        let mut kept = Kept::take_soon(dir.path()).await.unwrap().unwrap();
        assert_eq!(kept.read(), Some(key(5)));
    }

    #[cfg(unix)]
    mod live {
        use std::future::Future;
        use std::io::{BufRead as _, BufReader};
        use std::sync::atomic::AtomicUsize;
        use std::sync::mpsc::{Receiver, channel};

        use clast_browser_kit::tab_control::sdk::Watched;
        use clast_browser_sdk::{AppAnswer, AppRequestEnd, Result as SdkResult, SecretValue};
        use tokio::sync::mpsc::{UnboundedReceiver, UnboundedSender};

        use super::super::*;
        use crate::TabRow;

        struct Worker {
            asks: UnboundedSender<Ask>,
            answers: UnboundedSender<Answer>,
            told: UnboundedReceiver<Told>,
            workspace: Workspace,
            running: tokio::task::JoinHandle<Result<(), String>>,
        }

        impl Worker {
            async fn start(endpoint: &Endpoint) -> Self {
                Self::start_on(endpoint, None, Vec::new()).await
            }

            /// Shows `shown` of the last tabs, and is asked for `commands`
            /// before it opens any.
            async fn start_on(
                endpoint: &Endpoint,
                shown: Option<Tab>,
                commands: Vec<TabCommand>,
            ) -> Self {
                let (asks, mut asked) = mpsc::unbounded_channel();
                let (tell, mut told) = mpsc::unbounded_channel();
                let service = endpoint.clone();
                for command in commands {
                    asks.send(Ask::Tab(command)).unwrap();
                }
                let (answers, answered) = mpsc::unbounded_channel();
                let running = tokio::spawn(async move {
                    serve(service, shown, &mut asked, answered, &tell, &mut None).await
                });
                let Some(Told::Ready(workspace)) = told.recv().await else {
                    panic!("no workspace");
                };
                Self {
                    asks,
                    answers,
                    told,
                    workspace,
                    running,
                }
            }

            /// Sends `command` and waits for its answer. What the tabs are then.
            async fn act(&mut self, command: TabCommand) -> Frame {
                self.asks.send(Ask::Tab(command)).unwrap();
                let mut frame = None;
                loop {
                    let told = timeout(Duration::from_secs(30), self.told.recv()).await;
                    match told.expect("an answer").expect("the worker") {
                        Told::Changed(changed) => frame = Some(*changed),
                        Told::Answered(_, error) => {
                            assert_eq!(error, None);
                            return frame.expect("the tabs before the answer");
                        }
                        Told::Started(..) | Told::Unloaded(_) | Told::Reopened(_) => {}
                        Told::Unsaved(why) => panic!("{why:?}"),
                        Told::File(news) => panic!("{news:?}"),
                        Told::Ready(..) => panic!("another workspace"),
                        Told::Ended(why, _) => panic!("{why}"),
                    }
                }
            }
        }

        /// #1249: where it never ran, the window only said "not running".
        #[tokio::test]
        async fn a_service_that_cannot_start_says_why() {
            use std::os::unix::fs::PermissionsExt;

            let dir = tempfile::tempdir().unwrap();
            let endpoint = Endpoint {
                socket: dir.path().join("browser.sock"),
                state_dir: Some(dir.path().to_owned()),
                token: None,
                host_token: None,
            };
            let read_only = |file: &str| {
                let path = dir.path().join(file);
                std::fs::write(&path, "").unwrap();
                std::fs::set_permissions(&path, PermissionsExt::from_mode(0o400)).unwrap();
                let reason = std::fs::write(&path, "").unwrap_err();
                let path = path.display();
                format!("Could not start the browser service: {path}: {reason}")
            };

            let expected = read_only("service.log");
            let daemon = daemon::build_daemon();
            let error = endpoint.ensure_service_with(&daemon).await.unwrap_err();
            assert_eq!(start_failure(&error, &endpoint), expected);

            let expected = read_only("start.lock");
            let (_asks, mut asked) = mpsc::unbounded_channel();
            let (_answers, answered) = mpsc::unbounded_channel();
            let (tell, _told) = mpsc::unbounded_channel();
            let told = start(endpoint, None, &mut asked, answered, &tell, &mut None).await;
            assert_eq!(told, Err(expected));
        }

        async fn refused<T>(call: impl Future<Output = SdkResult<T>>) -> Option<ErrorCode> {
            call.await.err().and_then(|error| error.code())
        }

        #[tokio::test]
        async fn agents_cannot_list_read_or_drive_the_persons_tabs() {
            let (_daemon, endpoint) = daemon::start().await;
            let mut worker = Worker::start(&endpoint).await;
            let frame = worker.act(TabCommand::Open(None)).await;
            let own = frame.active().unwrap().tab.clone();
            let session = worker.workspace.id.clone();

            let mut owner = endpoint.for_person().await.unwrap();
            let options = WorkspaceOptions::new(WorkspaceEngine::Chromium);
            let token = owner.create_workspace_on(options).await.unwrap().token;
            let mut agent = Client::connect(&endpoint.socket, &token).await.unwrap();
            assert!(agent.list_tabs().await.unwrap().is_empty());
            let unknown = Some(ErrorCode::UnknownTab);
            assert_eq!(refused(agent.tab_info(&own)).await, unknown);
            assert_eq!(refused(agent.snapshot(&own)).await, unknown);
            assert_eq!(refused(agent.navigate(&own, "about:blank")).await, unknown);
            assert_eq!(refused(agent.close_tab(&own)).await, unknown);
            let forbidden = Some(ErrorCode::Forbidden);
            assert_eq!(refused(agent.browser().list_sessions()).await, forbidden);
            assert_eq!(
                refused(agent.browser().session_tabs(&session)).await,
                forbidden
            );
            let click = DriveInput::Click {
                x: 1.0,
                y: 1.0,
                count: 1,
                extend: false,
            };
            let drive = agent.browser().drive(&session, &own, click);
            assert_eq!(refused(drive).await, forbidden);

            // The window leaves only the person's own session out of its list.
            let sessions = endpoint.list_sessions().await.unwrap();
            let own: Vec<_> = sessions.iter().filter(|open| is_own(open)).collect();
            assert_eq!(own.len(), 1);
            assert_eq!(own[0].id, session);
            assert_eq!(sessions.len(), 2);
        }

        #[tokio::test]
        async fn a_second_window_lists_the_agents_session_alone() {
            let (_daemon, endpoint) = daemon::start().await;
            let own = Worker::start(&endpoint).await;
            let id = own.workspace.id.clone();
            let mut owner = endpoint.for_person().await.unwrap();
            let options = WorkspaceOptions::new(WorkspaceEngine::Chromium);
            let agents = owner.create_workspace_on(options).await.unwrap().workspace;
            let lists = async || {
                let listed = endpoint.list_sessions().await.unwrap();
                let listed = agents_only(&endpoint, listed).await;
                listed.into_iter().map(|open| open.id).collect::<Vec<_>>()
            };
            assert_eq!(lists().await, [agents.as_str()]);
            // A window in another process, which did not make it.
            forget(&endpoint, &id).await;
            assert_eq!(lists().await, [agents.as_str()]);
            assert!(!ends(&endpoint, &id).await, "its app still runs");

            own.running.abort();
            own.running.await.unwrap_err();
            let dir = tempfile::tempdir().unwrap();
            let fails = Endpoint {
                socket: dir.path().join("browser.sock"),
                ..endpoint.clone()
            };
            let server = clast_browser_os::local::listen(&fails.socket).unwrap();
            let asked = tokio::spawn(async move { server.accept().await.map(drop) });
            let listed = endpoint.list_sessions().await.unwrap();
            lock_is_free(&endpoint).await;
            agents_only(&fails, listed).await;
            let asked = timeout(Duration::from_secs(5), asked).await;
            asked.expect("it tried").unwrap().unwrap();
            assert!(!ends(&endpoint, &id).await, "it did not get through");
            let ended = async {
                while !ends(&endpoint, &id).await {
                    assert_eq!(lists().await, [agents.as_str()]);
                    tokio::time::sleep(Duration::from_millis(50)).await;
                }
            };
            let ended = timeout(Duration::from_secs(10), ended).await;
            ended.expect("nobody else ends them");
            assert!(!ends(&endpoint, &agents).await);
        }

        #[tokio::test]
        async fn a_page_follows_its_area_while_the_person_has_it_and_then_closes() {
            let (_daemon, endpoint) = daemon::start().await;
            let mut worker = Worker::start(&endpoint).await;
            let frame = worker.act(TabCommand::Open(None)).await;
            let tab = frame.active().unwrap().tab.clone();
            let person = worker.workspace.endpoint.clone();
            let token = person.person_token().await.unwrap();
            let mut client = Client::connect(&person.socket, &token).await.unwrap();
            let id = worker.workspace.id.clone();
            let mut driver = OwnDriver::new(person, id, tab.clone(), Unsent::default());
            let mut width = async || {
                let image = client.screenshot(&tab).await.unwrap().png;
                // A PNG has its width there.
                u32::from_be_bytes(image[16..20].try_into().unwrap())
            };
            driver.lay_out([700., 500.], 1.).await;
            assert_eq!(width().await, 700);
            driver.take().await.unwrap();
            driver.lay_out([810.4, 500.], 1.).await;
            assert!(driver.driving(), "the person still has the tab");
            assert_eq!(width().await, 810);

            // Not under a held button: the page would move under it.
            let at = |x| DriveInput::Down { x, y: 9., count: 1 };
            driver.send(at(9.)).await.unwrap();
            driver.lay_out([900., 500.], 1.).await;
            driver.watched(true).await.unwrap();
            assert_eq!(driver.owed, Some([900., 500.]));
            let up = DriveInput::Up {
                x: 9.,
                y: 9.,
                count: 1,
            };
            driver.send(up).await.unwrap();
            driver.watched(true).await.unwrap();
            assert_eq!(width().await, 900, "the next poll makes up for it");
            assert!(driver.driving());

            // The window lets go of the tab a moment before it asks.
            let released = tokio::spawn(async move {
                tokio::time::sleep(Duration::from_millis(300)).await;
                drop(driver);
            });
            let mut frame = worker.act(TabCommand::Close(tab.clone())).await;
            released.await.unwrap();
            // The list follows the event.
            while frame.tabs().iter().any(|row| row.tab == tab) {
                let told = timeout(Duration::from_secs(10), worker.told.recv()).await;
                if let Some(Told::Changed(changed)) = told.expect("the tab's end") {
                    frame = *changed;
                }
            }
        }

        #[tokio::test]
        async fn the_workspace_ends_with_the_app() {
            let (_daemon, endpoint) = daemon::start().await;
            let worker = Worker::start(&endpoint).await;
            let id = worker.workspace.id.clone();
            drop(worker.told);
            worker.running.await.unwrap().unwrap();
            assert!(ends(&endpoint, &id).await);
            drop(worker.asks);
        }

        async fn ends(endpoint: &Endpoint, id: &str) -> bool {
            let open = find(endpoint, id).await;
            open.is_none_or(|open| open.state == SessionState::Ending)
        }

        /// Waits until the lock of an app that is gone is free: a process that
        /// another test starts has a copy of it for a moment, which this
        /// unlocks too.
        async fn lock_is_free(endpoint: &Endpoint) {
            let dir = endpoint.state_dir.as_ref().unwrap();
            let kept = Kept::take_soon(dir).await.unwrap().unwrap();
            kept.0.unlock().unwrap();
        }

        #[tokio::test]
        async fn the_next_app_ends_what_a_crashed_one_left() {
            let (_daemon, endpoint) = daemon::start().await;
            for next_shows_tabs in [false, true] {
                let crashed = Worker::start(&endpoint).await;
                let id = crashed.workspace.id.clone();
                end_leftover(endpoint.clone()).await;
                assert!(!ends(&endpoint, &id).await, "its app still runs");
                crashed.running.abort();
                crashed.running.await.unwrap_err();
                assert!(!ends(&endpoint, &id).await, "nobody ended it");
                forget(&endpoint, &id).await;
                if next_shows_tabs {
                    let next = Worker::start(&endpoint).await;
                    assert!(!ends(&endpoint, &next.workspace.id).await);
                    next.running.abort();
                } else {
                    lock_is_free(&endpoint).await;
                    end_leftover(endpoint.clone()).await;
                }
                assert!(ends(&endpoint, &id).await);
                assert!(!is_listed(&endpoint, &id).await, "as an agent's");
            }
        }

        #[tokio::test]
        async fn an_app_that_starts_again_lists_nothing_of_the_one_before() {
            let (_daemon, endpoint) = daemon::start().await;
            let quit = Worker::start(&endpoint).await;
            let id = quit.workspace.id.clone();
            drop(quit.told);
            quit.running.await.unwrap().unwrap();
            forget(&endpoint, &id).await;
            assert!(is_listed(&endpoint, &id).await, "the service still has it");
            lock_is_free(&endpoint).await;
            end_leftover(endpoint.clone()).await;
            assert!(!is_listed(&endpoint, &id).await);
        }

        /// Three tabs with pages, the second one on show, once they are on
        /// disk. The number of requests for a page since.
        async fn three_tabs(worker: &mut Worker, dir: &Path) -> (Vec<String>, Arc<AtomicUsize>) {
            let requests = Arc::<AtomicUsize>::default();
            let server = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            let base = format!("http://{}", server.local_addr().unwrap());
            let count = requests.clone();
            std::thread::spawn(move || {
                for stream in server.incoming() {
                    let mut stream = stream.unwrap();
                    let mut line = String::new();
                    BufReader::new(&stream).read_line(&mut line).ok();
                    let path = line.split(' ').nth(1).unwrap_or_default().to_owned();
                    if path.starts_with("/page") {
                        count.fetch_add(1, Ordering::Relaxed);
                    }
                    let page = format!("<title>{path}</title>");
                    let head = "HTTP/1.1 200 OK\r\nContent-Type: text/html\r\nConnection: close";
                    let length = page.len();
                    write!(stream, "{head}\r\nContent-Length: {length}\r\n\r\n{page}").ok();
                }
            });
            let urls: Vec<_> = (1..=3).map(|at| format!("{base}/page{at}")).collect();
            let mut tabs = Vec::new();
            for url in &urls {
                let frame = worker.act(TabCommand::Open(None)).await;
                let tab = frame.active().unwrap().tab.clone();
                let go = TabCommand::Load(tab.clone(), Load::Address(url.clone()));
                worker.act(go).await;
                tabs.push(tab);
            }
            worker.act(TabCommand::Select(tabs[1].clone())).await;
            saved(dir, |saved| {
                let titled = saved.tabs.iter().all(|tab| tab.title.starts_with("/page"));
                saved.tabs.len() == 3 && titled && saved.shown == 1
            })
            .await;
            requests.store(0, Ordering::Relaxed);
            (urls, requests)
        }

        /// Waits until the list on disk is as `like` says.
        async fn saved(dir: &Path, like: impl Fn(&SavedTabs) -> bool) {
            let is_so = async {
                while !like(&SavedTabs::read(dir).unwrap()) {
                    tokio::time::sleep(Duration::from_millis(20)).await;
                }
            };
            let waited = timeout(Duration::from_secs(20), is_so).await;
            waited.unwrap_or_else(|_| panic!("{:?}", SavedTabs::read(dir).unwrap()));
        }

        /// The addresses of the tabs that a new worker has before anyone asks
        /// it for one, and which of them is on show.
        async fn reopened(worker: &mut Worker) -> (Frame, Vec<String>, usize) {
            let told = async {
                let mut unloaded = 0;
                loop {
                    match worker.told.recv().await.expect("the worker") {
                        Told::Unloaded(urls) => unloaded = urls.len(),
                        Told::Changed(frame) => return (*frame, unloaded),
                        Told::Ended(why, _) => panic!("{why}"),
                        _ => {}
                    }
                }
            };
            let (frame, unloaded) = timeout(Duration::from_secs(30), told).await.unwrap();
            let urls: Vec<_> = frame.tabs().iter().map(|row| row.url.clone()).collect();
            assert_eq!(unloaded, urls.len());
            let active = frame.active().unwrap().tab.clone();
            let shown = frame.tabs().iter().position(|row| row.tab == active);
            (frame, urls, shown.unwrap())
        }

        #[tokio::test]
        async fn the_next_app_has_the_tabs_of_the_last_one_and_loads_none_unseen() {
            let (_daemon, endpoint) = daemon::start().await;
            let dir = endpoint.state_dir.clone().unwrap();
            let mut worker = Worker::start(&endpoint).await;
            let (mut urls, requests) = three_tabs(&mut worker, &dir).await;
            let mut first = Tab(String::new());
            for crashed in [false, true] {
                if crashed {
                    worker.running.abort();
                    worker.running.await.unwrap_err();
                } else {
                    drop(worker.told);
                    worker.running.await.unwrap().unwrap();
                }
                first = saved_tab(&dir, 0);
                worker = Worker::start(&endpoint).await;
                let (frame, open, shown) = reopened(&mut worker).await;
                assert_eq!((&open, shown), (&urls, 1), "crashed: {crashed}");
                assert!(frame.tabs()[2].title.starts_with("/page"));
                assert_eq!(requests.load(Ordering::Relaxed), 0);
            }

            // Its row can still be that of the list on disk.
            worker.act(TabCommand::Close(first)).await;
            assert_eq!(SavedTabs::read(&dir).unwrap().tabs.len(), 2, "at once");
            worker.running.abort();
            worker.running.await.unwrap_err();
            urls.remove(0);
            let mut worker = Worker::start(&endpoint).await;
            let (frame, open, shown) = reopened(&mut worker).await;
            assert_eq!((&open, shown), (&urls, 0));
            let tab = frame.active().unwrap().tab.clone();
            let go = TabCommand::Load(tab, Load::Address(urls[0].clone()));
            worker.act(go).await;
            let loaded = async {
                loop {
                    if let Some(Told::Unloaded(urls)) = worker.told.recv().await {
                        return urls.into_values().collect::<Vec<_>>();
                    }
                }
            };
            let left = timeout(Duration::from_secs(10), loaded).await.unwrap();
            assert_eq!(left, urls[1..]);
            assert_eq!(requests.load(Ordering::Relaxed), 1);
        }

        fn saved_tab(dir: &Path, at: usize) -> Tab {
            Tab(SavedTabs::read(dir).unwrap().tabs[at].id.clone())
        }

        #[tokio::test]
        async fn the_person_chooses_and_closes_tabs_before_they_are_open() {
            let (_daemon, endpoint) = daemon::start().await;
            let dir = endpoint.state_dir.clone().unwrap();
            let mut worker = Worker::start(&endpoint).await;
            let (urls, _) = three_tabs(&mut worker, &dir).await;
            for (chosen, then, shown) in [(2, None, 2), (1, Some(0), 0)] {
                worker.running.abort();
                worker.running.await.unwrap_err();
                let chosen = saved_tab(&dir, chosen);
                let then = then.map(|at| TabCommand::Select(saved_tab(&dir, at)));
                let commands = then.into_iter().collect();
                worker = Worker::start_on(&endpoint, Some(chosen), commands).await;
                let (_, open, on_show) = reopened(&mut worker).await;
                assert_eq!((open, on_show), (urls.clone(), shown));
                saved(&dir, |saved| saved.shown == shown).await;
            }
            worker.running.abort();
            worker.running.await.unwrap_err();
            let close = TabCommand::Close(saved_tab(&dir, 1));
            let mut worker = Worker::start_on(&endpoint, None, vec![close]).await;
            assert_eq!(reopened(&mut worker).await.1, [&*urls[0], &*urls[2]]);
            assert_eq!(SavedTabs::read(&dir).unwrap().tabs.len(), 2);

            // The app quits before the worker got to it.
            worker.running.abort();
            worker.running.await.unwrap_err();
            let close = TabCommand::Close(saved_tab(&dir, 0));
            let worker = Worker::start_on(&endpoint, None, vec![close]).await;
            drop((worker.told, worker.asks));
            worker.running.await.unwrap().unwrap();
            let left = SavedTabs::read(&dir).unwrap().tabs;
            assert_eq!((left.len(), &left[0].url), (1, &urls[2]));
        }

        #[tokio::test]
        async fn a_tab_closed_while_the_others_open_does_not_come_back() {
            let (_daemon, endpoint) = daemon::start().await;
            let dir = endpoint.state_dir.clone().unwrap();
            let mut worker = Worker::start(&endpoint).await;
            let (urls, _) = three_tabs(&mut worker, &dir).await;
            worker.running.abort();
            worker.running.await.unwrap_err();
            let close = |at| Ask::Tab(TabCommand::Close(saved_tab(&dir, at)));
            let (first, second) = (close(0), close(1));
            let mut worker = Worker::start(&endpoint).await;
            // The first one is open by then, or on its way.
            tokio::time::sleep(Duration::from_millis(300)).await;
            for ask in [first, second] {
                worker.asks.send(ask).unwrap();
            }
            let alone = async {
                loop {
                    if let Some(Told::Changed(frame)) = worker.told.recv().await
                        && frame.tabs().len() == 1
                    {
                        return frame.tabs()[0].url.clone();
                    }
                }
            };
            let alone = timeout(Duration::from_secs(20), alone).await.unwrap();
            assert_eq!(alone, urls[2]);
            tokio::time::sleep(Duration::from_millis(1500)).await;
            assert_eq!(SavedTabs::read(&dir).unwrap().tabs.len(), 1);
        }

        #[tokio::test]
        async fn a_close_counts_when_the_app_quits_while_the_service_hangs() {
            let dir = tempfile::tempdir().unwrap();
            let tab = SavedTab {
                id: "saved-1-t1".into(),
                url: "https://one.test/".into(),
                title: String::new(),
            };
            let list = SavedTabs {
                tabs: vec![tab.clone()],
                shown: 0,
            };
            list.write(dir.path()).unwrap();
            std::fs::write(dir.path().join("owner-token"), "secret").unwrap();
            let socket = dir.path().join("browser.sock");
            let _hangs = std::os::unix::net::UnixListener::bind(&socket).unwrap();
            let endpoint = Endpoint {
                socket,
                state_dir: Some(dir.path().to_owned()),
                token: None,
                host_token: None,
            };
            let (asks, mut asked) = mpsc::unbounded_channel();
            let (tell, told) = mpsc::unbounded_channel();
            let (_answers, answered) = mpsc::unbounded_channel();
            let id = Tab(tab.id);
            asks.send(Ask::Tab(TabCommand::Close(id.clone()))).unwrap();
            drop((asks, told));
            let mut list = None;
            let served = serve(endpoint, None, &mut asked, answered, &tell, &mut list);
            let served = timeout(Duration::from_secs(3), served).await;
            served.expect("no wait for the service").unwrap();
            assert_eq!(closes(&mut asked), [id], "for the list");
            assert!(Kept::take_soon(dir.path()).await.unwrap().is_some());
        }

        #[tokio::test]
        async fn a_tab_that_another_app_closed_opens_no_other() {
            let (_daemon, endpoint) = daemon::start().await;
            let (_asks, mut asked) = mpsc::unbounded_channel();
            let (tell, _told) = mpsc::unbounded_channel();
            let (_answers, answered) = mpsc::unbounded_channel();
            let gone = Some(Tab("saved-1-t1".into()));
            let served = serve(
                endpoint.clone(),
                gone,
                &mut asked,
                answered,
                &tell,
                &mut None,
            )
            .await;
            assert_eq!(served, Err(CLOSED_ELSEWHERE.to_owned()));
            assert!(endpoint.list_sessions().await.unwrap().is_empty());
        }

        #[tokio::test]
        async fn a_tab_leaves_the_list_once_no_other_app_has_it() {
            let dir = tempfile::tempdir().unwrap();
            let tab = |id: &str| SavedTab {
                id: id.into(),
                ..SavedTab::default()
            };
            let list = SavedTabs {
                tabs: vec![tab("saved-1-t1"), tab("saved-1-t2")],
                shown: 1,
            };
            list.write(dir.path()).unwrap();
            let kept = Kept::take(dir.path()).unwrap().unwrap();
            let let_go = async {
                tokio::time::sleep(Duration::from_millis(300)).await;
                drop(kept);
            };
            let (gone, ()) = tokio::join!(forget_tab(dir.path(), "saved-1-t1"), let_go);
            gone.unwrap();
            assert_eq!(
                SavedTabs::read(dir.path()).unwrap().tabs,
                [tab("saved-1-t2")]
            );
            let _kept = Kept::take_soon(dir.path()).await.unwrap().unwrap();
            let refused = forget_tab(dir.path(), "saved-1-t2").await;
            assert_eq!(refused, Err(OTHER_APP.to_owned()));
        }

        #[tokio::test]
        async fn the_tabs_outlast_a_service_that_stops() {
            let (mut daemon, endpoint) = daemon::start().await;
            let dir = endpoint.state_dir.clone().unwrap();
            let mut worker = Worker::start(&endpoint).await;
            let (urls, requests) = three_tabs(&mut worker, &dir).await;
            let state = std::mem::replace(&mut daemon.1, tempfile::tempdir().unwrap());
            // It ends Chromium in order, which closes every tab.
            drop(daemon);
            let ran = timeout(Duration::from_secs(20), worker.running).await;
            assert!(ran.unwrap().unwrap().is_err());
            assert_eq!(SavedTabs::read(&dir).unwrap().tabs.len(), 3);
            let (_daemon, endpoint) = daemon::start_in(daemon::build_daemon(), state).await;
            let mut worker = Worker::start(&endpoint).await;
            let (_, open, shown) = reopened(&mut worker).await;
            assert_eq!((open, shown), (urls, 1));
            assert_eq!(requests.load(Ordering::Relaxed), 0);
        }

        /// Nobody sends the tabs there, as when the service stops right after
        /// Enter, also while the worker still waits for it.
        #[tokio::test]
        async fn an_entered_address_outlasts_a_service_that_stops_at_once() {
            for busy in [false, true] {
                let (mut daemon, endpoint) = daemon::start().await;
                let dir = endpoint.state_dir.clone().unwrap();
                let mut worker = Worker::start(&endpoint).await;
                let (mut urls, _) = three_tabs(&mut worker, &dir).await;
                let frame = worker.act(TabCommand::Open(None)).await;
                let id = |at: usize| frame.tabs()[at].tab.clone();
                if busy {
                    let mut kill = std::process::Command::new("kill");
                    let stopped = kill.args(["-STOP", &daemon.0.id().to_string()]).status();
                    assert!(stopped.unwrap().success());
                    let asks = Ask::Tab(TabCommand::Select(id(1)));
                    worker.asks.send(asks).unwrap();
                    tokio::time::sleep(Duration::from_millis(200)).await;
                }
                urls[0] = "https://first.test/".into();
                urls.push("https://last.test/".into());
                for at in [0, 3] {
                    let goes = Ask::Goes(id(at), Some(urls[at].clone()));
                    worker.asks.send(goes).unwrap();
                }
                daemon.0.kill().unwrap();
                let ran = timeout(Duration::from_secs(20), worker.running).await;
                assert!(ran.unwrap().unwrap().is_err());
                let saved = SavedTabs::read(&dir).unwrap();
                let title = saved.tabs[0].title.clone();
                let saved: Vec<_> = saved.tabs.into_iter().map(|tab| tab.url).collect();
                assert_eq!((saved, title), (urls, String::new()), "busy: {busy}");
            }
        }

        /// The page of the tab stays on show meanwhile.
        #[tokio::test]
        async fn a_tab_has_the_entered_address_while_that_loads() {
            let (_daemon, endpoint) = daemon::start().await;
            let mut worker = Worker::start(&endpoint).await;
            let frame = worker.act(TabCommand::Open(None)).await;
            let tab = frame.active().unwrap().tab.clone();
            let Workspace { id, endpoint, .. } = worker.workspace.clone();
            let mut driver = OwnDriver::new(endpoint, id, tab.clone(), Unsent::default());
            driver.take().await.unwrap();
            let mut held = HeldPage::serve();
            let old = serve_web("<title>old</title>");
            async fn shows(worker: &mut Worker, url: &str, loading: bool) {
                let shown = async {
                    loop {
                        if let Told::Changed(frame) = worker.told.recv().await.expect("the worker")
                            && let Some(row) = frame.active()
                            && (row.url.as_str(), row.loading) == (url, loading)
                        {
                            return;
                        }
                    }
                };
                let shown = timeout(Duration::from_secs(10), shown).await;
                shown.unwrap_or_else(|_| panic!("{url}, loading: {loading}"));
            }
            let load = async |worker: &Worker, driver: &mut OwnDriver, url: &str| {
                let url = url.to_owned();
                let goes = Ask::Goes(tab.clone(), Some(url.clone()));
                worker.asks.send(goes).unwrap();
                driver.load(DriveInput::Navigate { url }).await.unwrap();
            };
            load(&worker, &mut driver, &old).await;
            shows(&mut worker, &old, false).await;
            load(&worker, &mut driver, &held.url).await;
            held.asked().await;
            shows(&mut worker, &held.url, true).await;
            // Without a word of the browser yet.
            worker.asks.send(Ask::Goes(tab.clone(), None)).unwrap();
            shows(&mut worker, &old, true).await;
            driver.load(DriveInput::Stop).await.unwrap();
            shows(&mut worker, &old, false).await;
            load(&worker, &mut driver, &held.url).await;
            shows(&mut worker, &held.url, true).await;
            held.answer.send(true).unwrap();
            shows(&mut worker, &held.url, false).await;
        }

        #[tokio::test]
        async fn the_tabs_outlast_a_browser_that_ends() {
            let (_daemon, endpoint) = daemon::start().await;
            let dir = endpoint.state_dir.clone().unwrap();
            for signal in ["-TERM", "-KILL"] {
                std::fs::remove_file(dir.join("your-tabs.json")).ok();
                let mut worker = Worker::start(&endpoint).await;
                let (urls, _) = three_tabs(&mut worker, &dir).await;
                let browser = format!("user-data-dir={}/your-tabs", dir.display());
                let mut kill = std::process::Command::new("pkill");
                let killed = kill.args([signal, "-f", "--", &browser]).status();
                assert!(killed.unwrap().success(), "no browser");
                // One that closed a tab first is found out by that. Otherwise the
                // next call that needs it does.
                let patience = Duration::from_secs(if signal == "-TERM" { 8 } else { 0 });
                let mut ran = timeout(patience, &mut worker.running).await;
                if ran.is_err() {
                    worker.asks.send(Ask::Tab(TabCommand::Open(None))).unwrap();
                    ran = timeout(Duration::from_secs(20), &mut worker.running).await;
                }
                let why = ran.expect("the end of the tabs").unwrap().unwrap_err();
                assert_eq!(why, CRASHED, "{signal}");
                let saved = SavedTabs::read(&dir).unwrap();
                let saved: Vec<_> = saved.tabs.into_iter().map(|tab| tab.url).collect();
                assert_eq!(saved, urls, "{signal}");
            }
        }

        #[tokio::test]
        async fn the_next_app_is_still_signed_in() {
            let (_daemon, endpoint) = daemon::start().await;
            let url = serve_web(
                "<script>document.title = document.cookie || 'signed out';
                 document.cookie = 'user=ada; max-age=86400'</script>",
            );
            for expected in ["signed out", "user=ada"] {
                let mut worker = Worker::start(&endpoint).await;
                let frame = worker.act(TabCommand::Open(None)).await;
                let tab = frame.active().unwrap().tab.clone();
                let go = TabCommand::Load(tab, Load::Address(url.clone()));
                let mut frame = worker.act(go).await;
                while frame.active().unwrap().title != expected {
                    let told = timeout(Duration::from_secs(10), worker.told.recv()).await;
                    match told.expect(expected).expect("the worker") {
                        Told::Changed(changed) => frame = *changed,
                        Told::Ended(why, _) => panic!("{why}"),
                        _ => {}
                    }
                }
                drop(worker.told);
                worker.running.await.unwrap().unwrap();
            }
        }

        /// The tab goes there without the person's hold on the next one.
        #[tokio::test]
        async fn a_tab_left_before_its_address_went_out_still_goes_there() {
            let (_daemon, endpoint) = daemon::start().await;
            let mut worker = Worker::start(&endpoint).await;
            let frame = worker.act(TabCommand::Open(None)).await;
            let left = frame.active().unwrap().tab.clone();
            let frame = worker.act(TabCommand::Open(None)).await;
            let shown = frame.active().unwrap().tab.clone();
            let Workspace { id, endpoint, .. } = worker.workspace.clone();
            let driver = |tab: &Tab| {
                OwnDriver::new(endpoint.clone(), id.clone(), tab.clone(), Unsent::default())
            };
            // The window's connection to it can take a moment to close.
            let mut old = driver(&left);
            old.take().await.unwrap();
            let url = serve_web("<title>arrived</title>");
            let person = endpoint.clone();
            let sent = tokio::spawn({
                let left = left.clone();
                async move { send_off(&person, &left, &url, &Way::default()).await }
            });
            tokio::time::sleep(Duration::from_millis(200)).await;
            assert!(!sent.is_finished());
            drop(old);
            let mut next = driver(&shown);
            next.take().await.unwrap();
            let sent = timeout(Duration::from_secs(10), sent).await;
            sent.unwrap().unwrap().unwrap();
            let state = next.watched(true).await.unwrap().unwrap();
            assert!(state.driving, "the person still has the tab on show");
            let title = async {
                loop {
                    match worker.told.recv().await.expect("the worker") {
                        Told::Changed(frame) => {
                            let mut rows = frame.tabs().iter();
                            if let Some(row) = rows.find(|row| row.title == "arrived") {
                                return row.tab.clone();
                            }
                        }
                        Told::Ended(why, _) => panic!("{why}"),
                        _ => {}
                    }
                }
            };
            assert_eq!(timeout(Duration::from_secs(10), title).await.unwrap(), left);
        }

        #[tokio::test]
        async fn a_tab_on_show_again_is_taken_once_its_last_connection_let_go() {
            let (_daemon, endpoint) = daemon::start().await;
            let mut worker = Worker::start(&endpoint).await;
            let frame = worker.act(TabCommand::Open(None)).await;
            let tab = frame.active().unwrap().tab.clone();
            let Workspace { id, endpoint, .. } = worker.workspace.clone();
            let driver =
                || OwnDriver::new(endpoint.clone(), id.clone(), tab.clone(), Unsent::default());
            let (mut old, mut new) = (driver(), driver());
            old.take().await.unwrap();
            let let_go = async {
                tokio::time::sleep(Duration::from_millis(300)).await;
                drop(old);
            };
            let (taken, ()) = tokio::join!(new.take(), let_go);
            taken.unwrap();
            assert!(new.driving());
        }

        /// The tab is sent off as when the window lets go of it.
        fn depart(person: &Endpoint, tab: &Tab, url: &str) -> Departure {
            let (person, tab, to) = (person.clone(), tab.clone(), url.to_owned());
            let way = Arc::<Way>::default();
            let on = way.clone();
            let task = tokio::spawn(async move {
                send_off(&person, &tab, &to, &on).await.ok();
            });
            let url = url.to_owned();
            Departure { url, way, task }
        }

        /// The person comes back at any moment of the way: before the service
        /// heard of the address, or before the window heard that the browser
        /// set out. The server hears of one Enter once either way.
        #[tokio::test]
        async fn a_tab_on_show_again_before_it_set_out_is_not_sent_twice() {
            let (_daemon, endpoint) = daemon::start().await;
            let mut worker = Worker::start(&endpoint).await;
            let frame = worker.act(TabCommand::Open(None)).await;
            let tab = frame.active().unwrap().tab.clone();
            let Workspace { id, endpoint, .. } = worker.workspace.clone();
            for back_after in [0, 2, 4, 6, 8, 12, 20, 60] {
                let mut server = HeldPage::serve();
                // Chromium drops a repeat while the first has no answer.
                server.answer.send_replace(true);
                let before = depart(&endpoint, &tab, &server.url);
                tokio::time::sleep(Duration::from_millis(back_after)).await;
                let unsent = Unsent::after(Some(before));
                let load = DriveInput::Navigate {
                    url: server.url.clone(),
                };
                unsent.note(&load);
                let mut driver = OwnDriver::new(endpoint.clone(), id.clone(), tab.clone(), unsent);
                let back = async {
                    driver.take().await.unwrap();
                    driver.load(load).await.unwrap();
                };
                let back = timeout(Duration::from_secs(20), back).await;
                back.expect("no wait for the page");
                server.asked().await;
                server.is_not_asked_again().await;
            }
        }

        /// The connection that the window drove it on may still be there.
        #[tokio::test]
        async fn a_tab_that_was_not_sent_off_yet_is_sent_once_it_is_on_show_again() {
            let (_daemon, endpoint) = daemon::start().await;
            let mut worker = Worker::start(&endpoint).await;
            let frame = worker.act(TabCommand::Open(None)).await;
            let tab = frame.active().unwrap().tab.clone();
            let Workspace { id, endpoint, .. } = worker.workspace.clone();
            let mut server = HeldPage::serve();
            server.answer.send_replace(true);
            let mut old =
                OwnDriver::new(endpoint.clone(), id.clone(), tab.clone(), Unsent::default());
            old.take().await.unwrap();
            let before = depart(&endpoint, &tab, &server.url);
            tokio::time::sleep(Duration::from_millis(200)).await;
            assert!(!before.is_going() && !before.task.is_finished());
            let unsent = Unsent::after(Some(before));
            let load = DriveInput::Navigate {
                url: server.url.clone(),
            };
            unsent.note(&load);
            let mut driver = OwnDriver::new(endpoint, id, tab, unsent);
            drop(old);
            driver.take().await.unwrap();
            driver.load(load).await.unwrap();
            server.asked().await;
            server.is_not_asked_again().await;
        }

        /// A tab that was sent off and is on show again while a file of its
        /// page hangs: the page takes the person's click.
        #[tokio::test]
        async fn a_page_sent_off_takes_input_before_all_of_it_is_there() {
            let (_daemon, endpoint) = daemon::start().await;
            let mut worker = Worker::start(&endpoint).await;
            let frame = worker.act(TabCommand::Open(None)).await;
            let tab = frame.active().unwrap().tab.clone();
            let Workspace { id, endpoint, .. } = worker.workspace.clone();
            let mut server = HeldPage::serve();
            let url = format!("{}?image", server.url);
            let way = Way::default();
            let sent = send_off(&endpoint, &tab, &url, &way);
            let sent = timeout(Duration::from_secs(20), sent).await;
            sent.expect("no wait for the page").unwrap();
            server.asked().await;
            server.answer.send_replace(true);
            until_title(&mut worker, "held").await;

            let mut driver = OwnDriver::new(endpoint, id, tab, Unsent::default());
            let click = async {
                driver.take().await.unwrap();
                let (x, y, count, extend) = (50., 50., 1, false);
                let click = DriveInput::Click {
                    x,
                    y,
                    count,
                    extend,
                };
                driver.send(click).await.unwrap();
                until_title(&mut worker, "clicked").await;
            };
            let clicked = timeout(Duration::from_secs(10), click).await;
            clicked.expect("the click, while the image hangs");
        }

        async fn until_title(worker: &mut Worker, title: &str) {
            let shown = async {
                loop {
                    match worker.told.recv().await.expect("the worker") {
                        Told::Changed(frame) if frame.active().unwrap().title == title => return,
                        Told::Ended(why, _) => panic!("{why}"),
                        _ => {}
                    }
                }
            };
            let shown = timeout(Duration::from_secs(10), shown).await;
            shown.unwrap_or_else(|_| panic!("no page {title}"));
        }

        /// Sent there by the person's drive, the worker hears of it from the
        /// browser alone, as after a link.
        #[tokio::test]
        async fn a_tab_says_that_its_page_did_not_load_until_it_does() {
            let (_daemon, endpoint) = daemon::start().await;
            let mut worker = Worker::start(&endpoint).await;
            // Until it listens, its port refuses, and no other test gets it.
            let server = tokio::net::TcpSocket::new_v4().unwrap();
            server.bind("127.0.0.1:0".parse().unwrap()).unwrap();
            let at = server.local_addr().unwrap();
            let mut server = Some(server);
            let url = format!("http://{at}/");
            let frame = worker.act(TabCommand::Open(None)).await;
            let tab = frame.active().unwrap().tab.clone();
            let Workspace { id, endpoint, .. } = worker.workspace.clone();
            let mut driver = OwnDriver::new(endpoint, id, tab, Unsent::default());
            driver.take().await.unwrap();
            let there = DriveInput::Navigate { url: url.clone() };
            for (load, title) in [
                (there, "Page did not load"),
                (DriveInput::Reload, "arrived"),
            ] {
                let fails = title != "arrived";
                if !fails {
                    let server = server.take().unwrap().listen(16).unwrap();
                    let server = server.into_std().unwrap();
                    server.set_nonblocking(false).unwrap();
                    serve_on(server, "<title>arrived</title>");
                }
                let answer = driver.load(load).await;
                // A refusal that takes over a second, as on a busy machine,
                // is not in the answer.
                assert!(fails || answer.is_ok(), "{answer:?}");
                let settled = async {
                    loop {
                        if let Told::Changed(frame) = worker.told.recv().await.expect("the worker")
                            && let Some(row) = frame.active()
                            && row.title == title
                            && !row.loading
                        {
                            return (row.url.clone(), row.navigation_error.is_some());
                        }
                    }
                };
                let settled = timeout(Duration::from_secs(20), settled).await;
                assert_eq!(settled.expect("the end of the load"), (url.clone(), fails));
            }
        }

        /// A link sends one there, and another goes as the window sends off
        /// one that the person left.
        #[tokio::test]
        async fn a_tab_says_why_its_page_did_not_load_whoever_sent_it() {
            let (_daemon, endpoint) = daemon::start().await;
            let mut worker = Worker::start(&endpoint).await;
            // Nobody listens there, and no other test gets the port.
            let server = tokio::net::TcpSocket::new_v4().unwrap();
            server.bind("127.0.0.1:0".parse().unwrap()).unwrap();
            let at = server.local_addr().unwrap();
            let url = format!("http://{at}/");
            let why = format!("{at} refused the connection.");
            async fn says(worker: &mut Worker, tab: &Tab, why: Option<&str>) {
                let says = async {
                    loop {
                        if let Told::Changed(frame) = worker.told.recv().await.expect("the worker")
                            && let Some(row) = frame.tabs.get(tab)
                            && row.url != "about:blank"
                            && row.navigation_error.as_deref() == why
                        {
                            return;
                        }
                    }
                };
                let says = timeout(Duration::from_secs(10), says).await;
                says.unwrap_or_else(|_| panic!("{tab:?}: {why:?}"));
            }
            let (_answer, late) = channel();
            let linked = follow_link(&mut worker, &url, late).await;
            says(&mut worker, &linked, Some(&why)).await;

            let frame = worker.act(TabCommand::Open(None)).await;
            let left = frame.active().unwrap().tab.clone();
            let person = worker.workspace.endpoint.clone();
            send_off(&person, &left, &url, &Way::default()).await.ok();
            says(&mut worker, &left, Some(&why)).await;
            // It goes with the next page.
            let page = serve_web("<title>arrived</title>");
            send_off(&person, &left, &page, &Way::default())
                .await
                .unwrap();
            let arrives = async {
                loop {
                    if let Told::Changed(frame) = worker.told.recv().await.expect("the worker")
                        && let Some(row) = frame.tabs.get(&left)
                        && (row.title.as_str(), row.loading) == ("arrived", false)
                    {
                        return (row.url.clone(), row.navigation_error.clone());
                    }
                }
            };
            let arrived = timeout(Duration::from_secs(10), arrives).await;
            assert_eq!(arrived.expect("the next page"), (page, None));
        }

        /// The driver of a tab that is left finishes what it is sending, so
        /// the server hears of one Enter once.
        #[tokio::test]
        async fn a_load_that_is_going_out_is_not_sent_twice() {
            let (_daemon, endpoint) = daemon::start().await;
            let mut worker = Worker::start(&endpoint).await;
            let frame = worker.act(TabCommand::Open(None)).await;
            let tab = frame.active().unwrap().tab.clone();
            let Workspace { id, endpoint, .. } = worker.workspace.clone();
            let mut server = HeldPage::serve();
            let unsent = Unsent::default();
            let mut driver = OwnDriver::new(endpoint, id, tab, unsent.clone());
            driver.take().await.unwrap();
            let url = server.url.clone();
            let load = DriveInput::Navigate { url: url.clone() };
            unsent.note(&load);
            let mut sends = std::pin::pin!(async {
                driver.load(load.clone()).await.unwrap();
                // Whatever else was queued goes nowhere.
                driver.load(load.clone()).await.unwrap();
            });
            // It goes out with the first poll.
            tokio::select! {
                biased;
                () = sends.as_mut() => panic!("no service answers that soon"),
                () = std::future::ready(()) => {}
            }
            let (left, sending, _) = unsent.leave().unwrap();
            assert_eq!((left, sending), (url, true), "its driver goes on");
            let sent = timeout(Duration::from_secs(20), sends).await;
            sent.expect("no wait for the answer");
            server.asked().await;
            server.is_not_asked_again().await;
        }

        /// A server that hears of every request for its page, and holds its
        /// answers back until it is told.
        struct HeldPage {
            url: String,
            requests: UnboundedReceiver<()>,
            answer: watch::Sender<bool>,
        }

        impl HeldPage {
            fn serve() -> Self {
                let server = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
                let url = format!("http://{}/", server.local_addr().unwrap());
                let (heard, requests) = mpsc::unbounded_channel();
                let (answer, answers) = watch::channel(false);
                std::thread::spawn(move || {
                    for asked in server.incoming().map_while(Result::ok) {
                        let (heard, answers) = (heard.clone(), answers.clone());
                        std::thread::spawn(move || hold(asked, &heard, answers));
                    }
                });
                Self {
                    url,
                    requests,
                    answer,
                }
            }

            async fn asked(&mut self) {
                let asked = timeout(Duration::from_secs(10), self.requests.recv()).await;
                asked.expect("a request").expect("the server");
            }

            async fn is_not_asked_again(&mut self) {
                let asked = timeout(Duration::from_millis(500), self.requests.recv()).await;
                assert!(asked.is_err(), "one request");
            }
        }

        fn hold(
            mut asked: std::net::TcpStream,
            heard: &UnboundedSender<()>,
            answers: watch::Receiver<bool>,
        ) {
            let mut head = BufReader::new(&asked).lines().map_while(Result::ok);
            // Chromium can open a connection without a request.
            let line = head.next().unwrap_or_default();
            head.take_while(|line| !line.is_empty()).for_each(drop);
            let (page, image) = match line.split(' ').nth(1) {
                Some("/") => (true, ""),
                Some("/?image") => (true, "<img src=/image>"),
                Some("/image") => (false, ""),
                _ => return,
            };
            if page {
                heard.send(()).ok();
            }
            // The image stays away.
            while !(page && *answers.borrow()) && answers.has_changed().is_ok() {
                std::thread::sleep(Duration::from_millis(20));
            }
            let head = "HTTP/1.1 200 OK\r\nContent-Type: text/html\r\nConnection: close";
            let script = "<script>onclick = () => document.title = 'clicked'</script>";
            write!(asked, "{head}\r\n\r\n<title>held</title>{script}{image}").ok();
        }

        /// The tab that the link of a page opens, for which the server has what
        /// `path` says.
        async fn follow_link(worker: &mut Worker, path: &str, late: Receiver<()>) -> Tab {
            let frame = worker.act(TabCommand::Open(None)).await;
            let opener = frame.active().unwrap().tab.clone();
            let Workspace { id, endpoint, .. } = worker.workspace.clone();
            let mut opening = OwnDriver::new(endpoint, id, opener.clone(), Unsent::default());
            opening.take().await.unwrap();
            let url = format!("{}?{path}", serve_link(late));
            opening.load(DriveInput::Navigate { url }).await.unwrap();
            let tab = timeout(Duration::from_secs(10), async {
                loop {
                    let (x, y, count, extend) = (50., 50., 1, false);
                    let click = DriveInput::Click {
                        x,
                        y,
                        count,
                        extend,
                    };
                    opening.send(click).await.unwrap();
                    tokio::time::sleep(Duration::from_millis(100)).await;
                    while let Ok(told) = worker.told.try_recv() {
                        if let Told::Changed(frame) = told
                            && let Some(new) = frame.tabs().iter().find(|row| row.tab != opener)
                        {
                            return new.tab.clone();
                        }
                    }
                }
            });
            tab.await.expect("the link's tab")
        }

        /// A page that comes after the window gave up on its size, and after
        /// the time a watch tries for its first picture (#1084).
        #[tokio::test]
        async fn a_slow_page_in_a_new_tab_shows_and_then_gets_its_size() {
            let (_daemon, endpoint) = daemon::start().await;
            let mut worker = Worker::start(&endpoint).await;
            let (send_page, late) = channel();
            let tab = follow_link(&mut worker, "/late", late).await;
            let Workspace { id, endpoint, .. } = worker.workspace.clone();
            let mut watched = Watched::new(endpoint.clone(), id.clone(), tab.clone());
            let shown = tokio::spawn(async move {
                let first = watched.shot().await;
                (watched, first)
            });
            let started = Instant::now();
            tokio::time::sleep(Duration::from_millis(500)).await;
            let mut driver = OwnDriver::new(endpoint, id, tab, Unsent::default());
            driver.lay_out([700., 560.], 1.).await;
            driver.take().await.unwrap();
            tokio::time::sleep_until(started + Duration::from_secs(6)).await;
            assert!(!shown.is_finished(), "the page is not there yet");
            send_page.send(()).unwrap();
            let first = timeout(Duration::from_secs(20), shown).await;
            let (mut watched, first) = first.expect("a picture").unwrap();
            let first = first.unwrap();
            assert!(first.url.unwrap().ends_with("/late"));
            // As the window does then.
            driver.lay_out([700., 560.], 1.).await;
            let sized = timeout(Duration::from_secs(10), async {
                while watched.shot().await.unwrap().css_size != Some([700., 560.]) {}
            });
            sized.await.expect("the page in the size of its area");
        }

        /// The window takes no keys for a page before it hears that it is open.
        #[tokio::test]
        async fn a_page_that_opens_is_announced_before_it_gets_its_size() {
            let (_daemon, endpoint) = daemon::start().await;
            let mut worker = Worker::start(&endpoint).await;
            let frame = worker.act(TabCommand::Open(None)).await;
            let tab = frame.active().unwrap().tab.clone();
            let Workspace { id, endpoint, .. } = worker.workspace.clone();
            let mut driver = OwnDriver::new(endpoint, id, tab, Unsent::default());
            driver.take().await.unwrap();
            let (send_page, late) = channel();
            let url = format!("{}late", serve_link(late));
            driver.load(DriveInput::Navigate { url }).await.unwrap();
            let mut until = async |reach| {
                let polls = async {
                    while driver.reach() != reach {
                        tokio::time::sleep(Duration::from_millis(20)).await;
                        driver.watched(true).await.unwrap();
                    }
                };
                timeout(Duration::from_secs(10), polls).await.expect("it");
                if reach == Reach::Opening {
                    driver.lay_out([900., 500.], 1.).await;
                }
                driver.owed
            };
            assert_eq!(until(Reach::Opening).await, Some([900., 500.]));
            send_page.send(()).unwrap();
            assert_eq!(until(Reach::Open).await, Some([900., 500.]));
            driver.watched(true).await.unwrap();
            assert_eq!(driver.owed, None, "the next poll settles it");
        }

        /// A tab that a page opened, whose server then had no page for it. The
        /// browser never answers the first picture of it that the window asks
        /// for.
        #[tokio::test]
        async fn a_tab_that_never_showed_a_page_closes_at_once() {
            let (_daemon, endpoint) = daemon::start().await;
            let mut worker = Worker::start(&endpoint).await;
            let tab = follow_link(&mut worker, "/none", channel().1).await;
            let Workspace { id, endpoint, .. } = worker.workspace.clone();
            let mut driver =
                OwnDriver::new(endpoint.clone(), id.clone(), tab.clone(), Unsent::default());

            let mut watched = Watched::new(endpoint.clone(), id.clone(), tab.clone());
            let shown = tokio::spawn(async move { watched.shot().await.map(drop) });
            tokio::time::sleep(Duration::from_millis(500)).await;
            let (took, taken) = tokio::sync::oneshot::channel();
            let used = tokio::spawn(async move {
                driver.lay_out([700., 560.], 1.).await;
                driver.take().await.unwrap();
                took.send(()).unwrap();
                let (x, y, pressed) = (60., 60., false);
                driver
                    .send(DriveInput::Move { x, y, pressed })
                    .await
                    .unwrap();
                std::future::pending::<()>().await;
            });
            // The window gives up on the size first.
            let taken = timeout(RELEASED_WITHIN + Duration::from_secs(5), taken).await;
            taken.expect("the tab is free for the person").unwrap();
            tokio::time::sleep(Duration::from_millis(100)).await;
            assert!(!shown.is_finished(), "it showed a page");
            assert!(!used.is_finished());
            shown.abort();
            used.abort();
            let asked = Instant::now();
            worker.act(TabCommand::Close(tab)).await;
            assert!(asked.elapsed() < Duration::from_secs(1));
        }

        /// The address of a page that is one link to a new tab, for the path in
        /// its query. The server has no page at `/none`, and sends the one at
        /// `/late` once `late` says so.
        fn serve_link(late: Receiver<()>) -> String {
            let server = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            let url = format!("http://{}/", server.local_addr().unwrap());
            std::thread::spawn(move || {
                for asked in server.incoming() {
                    let Ok(mut asked) = asked else { break };
                    let mut head = BufReader::new(&asked).lines().map_while(Result::ok);
                    let first = head.next().unwrap_or_default();
                    head.take_while(|line| !line.is_empty()).for_each(drop);
                    if first.contains(" /late ") {
                        late.recv().ok();
                    }
                    if first.contains(" /none ") {
                        write!(
                            asked,
                            "HTTP/1.1 204 No Content\r\nConnection: close\r\n\r\n"
                        )
                        .ok();
                        continue;
                    }
                    let head = "HTTP/1.1 200 OK\r\nContent-Type: text/html\r\nConnection: close";
                    let path = first.split(['?', ' ']).nth(2).unwrap_or_default();
                    let page =
                        format!("<a href={path} target=_blank style=position:fixed;inset:0>go</a>");
                    write!(asked, "{head}\r\n\r\n{page}").ok();
                }
            });
            url
        }

        async fn find(endpoint: &Endpoint, id: &str) -> Option<SessionInfo> {
            let sessions = endpoint.list_sessions().await.unwrap();
            sessions.into_iter().find(|open| open.id == id)
        }

        /// Whether the session list has it, from a service that does not say
        /// which are the person's.
        async fn is_listed(endpoint: &Endpoint, id: &str) -> bool {
            let open = find(endpoint, id).await;
            open.is_some_and(|open| !is_own(&open))
        }

        /// The next app is another process, which knows of no workspace.
        async fn forget(endpoint: &Endpoint, id: &str) {
            let open = find(endpoint, id).await.expect("a session");
            WORKSPACES.lock().unwrap().retain(|own| !is(&open, own));
        }

        /// The address of a server that answers `/report` with a file, `/none`
        /// with nothing, `/slow` late and all else with `page`.
        fn serve_web(page: &'static str) -> String {
            serve_on(std::net::TcpListener::bind("127.0.0.1:0").unwrap(), page)
        }

        fn serve_on(server: std::net::TcpListener, page: &'static str) -> String {
            let url = format!("http://{}/", server.local_addr().unwrap());
            std::thread::spawn(move || {
                for asked in server.incoming() {
                    let Ok(mut asked) = asked else { break };
                    std::thread::spawn(move || {
                        let mut head = BufReader::new(&asked).lines().map_while(Result::ok);
                        let first = head.next().unwrap_or_default();
                        head.take_while(|line| !line.is_empty()).for_each(drop);
                        let mut status = "200 OK";
                        let (header, body) = if first.contains("/report") {
                            let header = "Content-Disposition: attachment; filename=report.txt";
                            (header, "report")
                        } else if first.contains("/none") {
                            status = "204 No Content";
                            ("X-Page: none", "")
                        } else if first.contains("/slow") {
                            std::thread::sleep(Duration::from_secs(3));
                            ("Content-Type: text/html", "<title>Slow</title>slow")
                        } else {
                            ("Content-Type: text/html", page)
                        };
                        let head = format!("HTTP/1.1 {status}\r\n{header}\r\nConnection: close");
                        write!(asked, "{head}\r\n\r\n{body}").ok();
                    });
                }
            });
            url
        }

        /// #1050: the tab of a click with Ctrl held or the middle button waits
        /// behind the shown one.
        #[tokio::test]
        async fn a_link_opens_its_tab_behind_or_in_front_as_the_person_asks() {
            let (_daemon, endpoint) = daemon::start().await;
            let mut worker = Worker::start(&endpoint).await;
            let frame = worker.act(TabCommand::Open(None)).await;
            let shown = frame.active().unwrap().tab.clone();
            let person = worker.workspace.endpoint.clone();
            let id = worker.workspace.id.clone();
            let mut driver = OwnDriver::new(person, id, shown.clone(), Unsent::default());
            driver.take().await.unwrap();
            let url = serve_web("<title>ready</title><a href=/ style=position:fixed;inset:0>a");
            driver.load(DriveInput::Navigate { url }).await.unwrap();
            let mut next = async |frame: &mut Frame| {
                let told = timeout(Duration::from_secs(20), worker.told.recv()).await;
                if let Some(Told::Changed(changed)) = told.expect("a change") {
                    *frame = *changed;
                }
            };
            let mut frame = frame;
            while frame.active().unwrap().title != "ready" {
                next(&mut frame).await;
            }
            // The page takes no click before it is drawn.
            let loaded = timeout(Duration::from_secs(20), async {
                loop {
                    let state = driver.watched(true).await.unwrap().unwrap();
                    if !state.loading {
                        return state;
                    }
                    tokio::time::sleep(Duration::from_millis(50)).await;
                }
            });
            assert!(loaded.await.expect("the page").middle_click);

            let click = DriveInput::Click {
                x: 50.,
                y: 50.,
                count: 1,
                extend: false,
            };
            let press = |middle, platform, shift| Press {
                middle,
                platform,
                shift,
                key: false,
            };
            for (tabs, press, behind) in [
                (2, press(false, true, false), true),
                (3, press(true, false, false), true),
                (4, press(false, false, true), false),
            ] {
                driver.send_press(click.clone(), press).await.unwrap();
                // A later press, before the worker heard of the tab, is no
                // reason to show it.
                if behind {
                    let away = DriveInput::RightClick { x: 5., y: 5. };
                    driver.send(away).await.unwrap();
                }
                while frame.tabs().len() < tabs {
                    next(&mut frame).await;
                }
                let made = frame.tabs().last().unwrap().tab.clone();
                if !behind {
                    while frame.active().unwrap().tab != made {
                        next(&mut frame).await;
                    }
                }
                // The next change of the new tab comes after its choice.
                while frame.tabs().last().unwrap().title != "ready" {
                    next(&mut frame).await;
                }
                let active = &frame.active().unwrap().tab;
                assert_eq!(*active, if behind { shown.clone() } else { made });
            }
        }

        impl Worker {
            /// The next news of a file.
            async fn news(&mut self) -> News {
                let heard = timeout(Duration::from_secs(20), async {
                    loop {
                        match self.told.recv().await.expect("the worker") {
                            // The end of what this app answered.
                            Told::File(News::Ended {
                                end: AppRequestEnd::Answered | AppRequestEnd::Refused,
                                ..
                            }) => {}
                            Told::File(news) => return news,
                            _ => {}
                        }
                    }
                });
                heard.await.expect("no news")
            }

            /// Clicks the page until it asks for something.
            async fn asks(&mut self, driver: &mut OwnDriver) -> (u64, Tab, AppWant) {
                let (x, y, count) = (50., 50., 1);
                for _ in 0..10 {
                    let down = DriveInput::Down { x, y, count };
                    driver.send(down).await.unwrap();
                    driver.send(DriveInput::Up { x, y, count }).await.unwrap();
                    // A click can come before the page.
                    let Ok(news) = timeout(Duration::from_secs(2), self.news()).await else {
                        continue;
                    };
                    match news {
                        News::Asked {
                            request, tab, want, ..
                        } => return (request, tab, want),
                        // The one before is over.
                        News::Ended { .. } => {}
                        news => panic!("{news:?}"),
                    }
                }
                panic!("the page never asked");
            }
        }

        /// The person's tabs once they are as `seen` wants them.
        async fn until(worker: &Worker, seen: impl Fn(&[TabRow]) -> bool) -> Vec<TabRow> {
            let look = async {
                loop {
                    let session = Session::connect(&worker.workspace.endpoint).await.unwrap();
                    if seen(session.tabs().tabs()) {
                        return session.tabs().tabs().to_vec();
                    }
                    tokio::time::sleep(Duration::from_millis(100)).await;
                }
            };
            timeout(Duration::from_secs(20), look)
                .await
                .expect("the tabs")
        }

        /// A tab at a page of `serve_web`, which the person has.
        async fn at_page(worker: &mut Worker, page: &'static str) -> (Tab, OwnDriver) {
            let frame = worker.act(TabCommand::Open(None)).await;
            let tab = frame.active().unwrap().tab.clone();
            let person = worker.workspace.endpoint.clone();
            let id = worker.workspace.id.clone();
            let mut driver = OwnDriver::new(person, id, tab.clone(), Unsent::default());
            driver.take().await.unwrap();
            let url = serve_web(page);
            driver.load(DriveInput::Navigate { url }).await.unwrap();
            (tab, driver)
        }

        #[tokio::test]
        async fn a_link_in_a_new_tab_and_an_address_save_a_file_after_a_yes() {
            let (_daemon, endpoint) = daemon::start().await;
            let mut worker = Worker::start(&endpoint).await;
            let page = "<a href=/report target=_blank style=position:fixed;inset:0>report</a>";
            let (tab, mut driver) = at_page(&mut worker, page).await;
            let (request, asks, want) = worker.asks(&mut driver).await;
            assert_eq!(asks, tab, "the page that has the link");
            let AppWant::Download { url, filename } = want else {
                panic!("{want:?}");
            };
            assert_eq!(filename, "report.txt");
            let folder = tempfile::tempdir().unwrap();
            let save = |name: &str| AppAnswer::Save {
                path: SecretValue(folder.path().join(name).to_str().unwrap().into()),
                replace: false,
            };
            worker.answers.send((request, save("one.txt"))).unwrap();
            assert_eq!(worker.news().await, News::Done { request, ok: true });
            let saved = |name: &str| std::fs::read_to_string(folder.path().join(name)).ok();
            assert_eq!(saved("one.txt").as_deref(), Some("report"));

            // The tab that was only for the file is gone again.
            let left = until(&worker, |tabs| tabs.len() == 1).await;
            assert_eq!(left[0].tab, tab);

            // An address asks too. A no, and a place that is taken, save nothing.
            let answers = [
                (AppAnswer::Refuse, None),
                (save("one.txt"), Some(false)),
                (save("two.txt"), Some(true)),
            ];
            for (answer, ends) in answers {
                let url = url.clone();
                driver.load(DriveInput::Navigate { url }).await.unwrap();
                let News::Asked { request, .. } = worker.news().await else {
                    panic!("no question");
                };
                worker.answers.send((request, answer)).unwrap();
                if let Some(ok) = ends {
                    assert_eq!(worker.news().await, News::Done { request, ok });
                }
            }
            assert_eq!(saved("two.txt").as_deref(), Some("report"));
            assert_eq!(std::fs::read_dir(folder.path()).unwrap().count(), 2);
        }

        #[tokio::test]
        async fn a_file_field_gets_the_chosen_file_or_a_cancel() {
            let (_daemon, endpoint) = daemon::start().await;
            let mut worker = Worker::start(&endpoint).await;
            let page = "<input type=file style=position:fixed;inset:0;width:100% \
                onchange='files[0].text().then(text=>document.title=text)' \
                oncancel='window.no=(window.no||0)+1;document.title=`cancelled ${no}`'>";
            let (_, mut driver) = at_page(&mut worker, page).await;
            let folder = tempfile::tempdir().unwrap();
            let path = |name: &str| SecretValue(folder.path().join(name).to_str().unwrap().into());
            std::fs::write(&path("a.txt").0, "apple").unwrap();
            let titled = |title: &'static str| move |tabs: &[TabRow]| tabs[0].title == title;
            let (request, _, want) = worker.asks(&mut driver).await;
            assert_eq!(want, AppWant::Files { multiple: false });
            let paths = vec![path("a.txt")];
            let answer = AppAnswer::Files { paths };
            worker.answers.send((request, answer)).unwrap();
            assert_eq!(worker.news().await, News::Done { request, ok: true });
            until(&worker, titled("apple")).await;

            // Neither a file that is gone nor a no leaves the page waiting.
            let paths = vec![path("gone.txt")];
            let (request, ..) = worker.asks(&mut driver).await;
            let answer = AppAnswer::Files { paths };
            worker.answers.send((request, answer)).unwrap();
            assert_eq!(worker.news().await, News::Done { request, ok: false });
            until(&worker, titled("cancelled 1")).await;
            let (request, ..) = worker.asks(&mut driver).await;
            worker.answers.send((request, AppAnswer::Refuse)).unwrap();
            until(&worker, titled("cancelled 2")).await;
        }

        #[tokio::test]
        async fn a_script_that_opens_a_file_leaves_no_empty_tab() {
            let (_daemon, endpoint) = daemon::start().await;
            let mut worker = Worker::start(&endpoint).await;
            let page = "<body style=height:90vh onclick=\"window.open('/report')\">";
            let (tab, mut driver) = at_page(&mut worker, page).await;
            assert_eq!(worker.asks(&mut driver).await.1, tab);
            until(&worker, |tabs| tabs.len() > 1).await;
            until(&worker, |tabs| tabs.len() == 1).await;
        }

        /// Its tab opens behind the shown one, and goes as any that is only
        /// for a file.
        #[tokio::test]
        async fn a_ctrl_click_on_a_file_asks_and_leaves_no_empty_tab() {
            let (_daemon, endpoint) = daemon::start().await;
            let mut worker = Worker::start(&endpoint).await;
            let page = "<title>ready</title><a href=/report style=position:fixed;inset:0>a</a>";
            let (tab, mut driver) = at_page(&mut worker, page).await;
            until(&worker, |tabs| tabs[0].title == "ready").await;
            let (x, y, count, extend) = (50., 50., 1, false);
            let click = DriveInput::Click {
                x,
                y,
                count,
                extend,
            };
            let platform = true;
            let press = Press {
                platform,
                ..Press::default()
            };
            driver.send_press(click, press).await.unwrap();
            let News::Asked { tab: asks, .. } = worker.news().await else {
                panic!("no question");
            };
            assert_eq!(asks, tab, "the page that has the link");
            let left = until(&worker, |tabs| tabs.len() == 1).await;
            assert_eq!(left[0].tab, tab);
        }

        /// The window has a tab on show, and lets go of it a moment after.
        #[tokio::test]
        async fn an_empty_tab_closes_once_the_window_lets_go_of_it() {
            let (_daemon, endpoint) = daemon::start().await;
            let mut worker = Worker::start(&endpoint).await;
            let page = "<body style=height:90vh onclick=\"
                const tab = window.open('');
                setTimeout(() => tab.location = '/report', 1500)\">";
            let (_, mut driver) = at_page(&mut worker, page).await;
            let (person, id) = {
                let own = &worker.workspace;
                (own.endpoint.clone(), own.id.clone())
            };
            let hold = async {
                let opened = loop {
                    let session = Session::connect(&person).await.unwrap();
                    if let Some(row) = session.tabs().tabs().get(1) {
                        break row.tab.clone();
                    }
                    tokio::time::sleep(Duration::from_millis(50)).await;
                };
                let mut window = OwnDriver::new(person.clone(), id, opened, Unsent::default());
                window.take().await.unwrap();
                window
            };
            let (window, _) = tokio::join!(hold, worker.asks(&mut driver));
            tokio::time::sleep(Duration::from_secs(1)).await;
            drop(window);
            until(&worker, |tabs| tabs.len() == 1).await;
        }

        #[tokio::test]
        async fn a_tab_that_a_page_wrote_into_stays() {
            let (_daemon, endpoint) = daemon::start().await;
            let mut worker = Worker::start(&endpoint).await;
            // It sets out for a download a moment later, as its opener does.
            let page = "<body style=height:90vh onclick=\"
                const tab = window.open('');
                tab.document.write('<title>Written</title>text');
                setTimeout(() => tab.location = '/report', 300);
                setTimeout(() => location = '/report', 600)\">";
            let (_, mut driver) = at_page(&mut worker, page).await;
            worker.asks(&mut driver).await;
            tokio::time::sleep(Duration::from_secs(2)).await;
            let written = |tabs: &[TabRow]| tabs.iter().any(|row| row.title == "Written");
            until(&worker, written).await;
            // On show again after the look into it, at the latest soon.
            let mut shown = None;
            loop {
                let told = match worker.told.try_recv() {
                    Ok(told) => told,
                    Err(_) if shown.as_deref() == Some("Written") => break,
                    Err(_) => timeout(Duration::from_secs(10), worker.told.recv())
                        .await
                        .expect("the person was taken elsewhere")
                        .expect("the worker"),
                };
                if let Told::Changed(frame) = told {
                    shown = frame.active().map(|row| row.title.clone());
                }
            }
        }

        #[tokio::test]
        async fn a_tab_on_its_way_to_a_page_stays_on_show() {
            let (_daemon, endpoint) = daemon::start().await;
            let mut worker = Worker::start(&endpoint).await;
            // Nothing comes at first, and then a page that takes its time.
            let page = "<body style=height:90vh onclick=\"
                const tab = window.open('/none');
                setTimeout(() => tab.location = '/slow', 400);
                setTimeout(() => location = '/report', 700)\">";
            let (_, mut driver) = at_page(&mut worker, page).await;
            worker.asks(&mut driver).await;
            let shown = timeout(Duration::from_secs(20), async {
                loop {
                    let told = worker.told.recv().await.expect("the worker");
                    let Told::Changed(frame) = told else { continue };
                    if frame.active().is_some_and(|row| row.title == "Slow") {
                        break;
                    }
                }
            });
            shown.await.expect("the person was taken elsewhere");
        }

        #[tokio::test]
        async fn a_page_gets_its_size_after_a_dialog_that_ended_a_press() {
            let (_daemon, endpoint) = daemon::start().await;
            let mut worker = Worker::start(&endpoint).await;
            let frame = worker.act(TabCommand::Open(None)).await;
            let tab = frame.active().unwrap().tab.clone();
            let person = worker.workspace.endpoint.clone();
            let id = worker.workspace.id.clone();
            let mut driver = OwnDriver::new(person, id, tab, Unsent::default());
            driver.take().await.unwrap();
            let url = serve_web("<body onmousedown=alert(1) style=height:90vh>");
            driver.load(DriveInput::Navigate { url }).await.unwrap();
            let (x, y, count) = (50., 50., 1);
            let dialog = timeout(Duration::from_secs(10), async {
                // The first press can come before the page.
                loop {
                    match driver.send(DriveInput::Down { x, y, count }).await {
                        Ok(_) | Err(DriveError::Dialog(_)) => {}
                        Err(error) => panic!("{error:?}"),
                    }
                    for _ in 0..5 {
                        tokio::time::sleep(Duration::from_millis(50)).await;
                        let state = driver.watched(true).await.unwrap();
                        if let Some(dialog) = state.and_then(|state| state.dialog) {
                            return dialog.id;
                        }
                    }
                    driver.send(DriveInput::Up { x, y, count }).await.unwrap();
                }
            });
            let dialog = dialog.await.expect("a dialog");
            driver.lay_out([900., 500.], 1.).await;
            assert!(driver.owed.is_some(), "not under the dialog");
            driver.answer(dialog, true, None).await.unwrap();
            for _ in 0..50 {
                driver.watched(true).await.unwrap();
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
            assert_eq!(driver.owed, None);
        }
    }
}
