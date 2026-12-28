//! The person's own tabs: a Chromium workspace that this app makes for them,
//! apart from every agent's. It is there from the first look at the tabs until
//! the app quits, whatever the window shows meanwhile.

use std::collections::{HashMap, HashSet};
use std::fs::{File, OpenOptions};
use std::io::{Read as _, Seek as _, Write as _};
use std::path::Path;
use std::sync::{Arc, LazyLock, Mutex, PoisonError};
use std::time::Duration;

use clast_browser_kit::tab_control::sdk::DialogDriver;
use clast_browser_kit::tab_control::{Drive, DriveError, Reach, Sent};
use clast_browser_kit::tabs::Load;
use clast_browser_kit::watched_input::SERVICE_STOPPED;
use clast_browser_sdk::{
    Client, DriveInput, Endpoint, Error, ErrorCode, Event, SessionInfo, SessionState, Tab,
    Viewport, WatchedDialogState, WorkspaceEngine, WorkspaceOptions,
};
use gpui::{App, Context, Entity, Global, Task, prelude::*};
use tokio::sync::{mpsc, watch};
use tokio::time::{Instant, timeout};

use super::home::{NO_ANSWER, failure};
use crate::sessions::SessionKey;
use crate::{Action, ActionError, Frame, Session, SessionEvent, TabCommand};

/// How long the service may take to start.
const START_WITHIN: Duration = Duration::from_secs(30);
/// How long the service may take to end the workspace.
const END_WITHIN: Duration = Duration::from_secs(3);
/// How long closing a tab waits for the window to let go of it.
const RELEASED_WITHIN: Duration = Duration::from_secs(3);
/// How long a tab that is left may take to set out for its address. The next
/// tab gets no input meanwhile.
const SENT_WITHIN: Duration = Duration::from_secs(10);
/// How long the first tab waits for the service to download Chromium.
const INSTALLED_WITHIN: Duration = Duration::from_secs(20 * 60);
/// The sides of a page, in CSS pixels, whatever the window's size.
const SIDES: std::ops::RangeInclusive<f64> = 100.0..=4096.0;

/// The workspaces this app made for these tabs, which are no agents' sessions
/// to list. There is another one after the service stopped.
static WORKSPACES: Mutex<Vec<SessionKey>> = Mutex::new(Vec::new());

/// A worker that runs has one, and a workspace to end.
static WORKERS: LazyLock<watch::Sender<()>> = LazyLock::new(watch::Sender::default);

/// Whether `session` holds the person's own tabs. A restarted service gives
/// the id to another session, made at another time.
pub(super) fn is_own(session: &SessionInfo) -> bool {
    let own = WORKSPACES.lock().unwrap_or_else(PoisonError::into_inner);
    own.iter().any(|own| is(session, own))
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
    fn take(dir: &Path) -> Option<Self> {
        let mut options = OpenOptions::new();
        let options = options.read(true).write(true).create(true).truncate(false);
        let file = options.open(dir.join(Self::FILE)).ok()?;
        file.try_lock().ok()?;
        Some(Self(file))
    }

    /// Waits a moment for [`end_leftover`] to be through with it.
    async fn take_soon(dir: &Path) -> Option<Self> {
        for _ in 0..20 {
            if let Some(kept) = Self::take(dir) {
                return Some(kept);
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        None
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

/// Ends the tabs of an app that crashed: they would show as an agent's session.
pub(super) async fn end_leftover(endpoint: Endpoint) {
    if let Some(dir) = &endpoint.state_dir
        && dir.join(Kept::FILE).exists()
        && let Some(mut kept) = Kept::take(dir)
    {
        kept.end(&endpoint).await;
    }
}

/// Waits until no worker runs.
pub(super) async fn workers_done() {
    WORKERS.closed().await;
}

/// What the window asks of the worker.
enum Ask {
    Tab(TabCommand),
    /// Looks for local dev servers again.
    Discover,
}

/// What the worker tells the window.
enum Told {
    /// The workspace's id, and how to act in it for the person.
    Ready(String, Endpoint),
    Changed(Box<Frame>),
    /// A command is through, with why it did not happen.
    Answered(TabCommand, Option<String>),
    Ended(String),
}

/// The workspace, once there is one.
#[derive(Clone)]
pub(super) struct Workspace {
    pub id: String,
    /// With the token that acts for the person in it.
    pub endpoint: Endpoint,
}

/// The address a tab is yet to be sent to. The window notes it, and the driver
/// drops it once the tab set out or will not go.
#[derive(Clone, Default)]
pub(super) struct Unsent(Arc<Mutex<Option<String>>>);

impl Unsent {
    pub fn note(&self, load: &DriveInput) {
        *self.address() = match load {
            DriveInput::Navigate { url } => Some(url.clone()),
            _ => None,
        };
    }

    pub fn take(&self) -> Option<String> {
        self.address().take()
    }

    /// The tab was sent to `load`. The person may have entered another address
    /// since.
    fn sent(&self, load: &DriveInput) {
        if let DriveInput::Navigate { url } = load {
            self.address().take_if(|unsent| unsent == url);
        }
    }

    fn address(&self) -> std::sync::MutexGuard<'_, Option<String>> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

/// Sends tabs the person left to the addresses they still have to go to. The
/// service lets the person drive one tab at a time, so one goes after the
/// other, and the tab shown next waits for them.
#[derive(Default)]
struct Departures {
    left: watch::Sender<usize>,
    last: Option<tokio::task::JoinHandle<()>>,
}

impl Departures {
    fn send(
        &mut self,
        tasks: &tokio::runtime::Handle,
        workspace: &Workspace,
        tab: Tab,
        url: String,
    ) {
        self.left.send_modify(|left| *left += 1);
        let departing = Departing(self.left.clone());
        let (before, workspace) = (self.last.take(), workspace.clone());
        self.last = Some(tasks.spawn(async move {
            let _departing = departing;
            if let Some(before) = before {
                before.await.ok();
            }
            // Why it did not go is for nobody: the tab is not on show.
            timeout(SENT_WITHIN, send_off(&workspace, &tab, url))
                .await
                .ok();
        }));
    }
}

struct Departing(watch::Sender<usize>);

impl Drop for Departing {
    fn drop(&mut self) {
        self.0.send_modify(|left| *left -= 1);
    }
}

/// Drives `tab` just long enough to send it to `url`.
async fn send_off(workspace: &Workspace, tab: &Tab, url: String) -> Result<(), Error> {
    let session = &workspace.id;
    loop {
        let mut client = workspace.endpoint.driver().await?;
        let go = DriveInput::Navigate { url: url.clone() };
        let sent = client.browser().drive(session, tab, go).await;
        match sent {
            // The window's connection to it is still closing.
            Err(error) if error.code() == Some(ErrorCode::UnderHumanControl) => {
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
            sent => {
                client.browser().drive_end(session, tab).await?;
                return sent;
            }
        }
    }
}

pub(super) struct OwnTabs {
    endpoint: Endpoint,
    tasks: tokio::runtime::Handle,
    frame: Frame,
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
    /// The tabs on their way out, by id: the window keeps its hands off them.
    closing: HashSet<String>,
    departures: Departures,
    error: Option<String>,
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
        OwnTabs {
            // A token in the environment is for one agent's workspace.
            endpoint: Endpoint {
                token: None,
                host_token: None,
                ..endpoint.clone()
            },
            tasks: tasks.clone(),
            frame: Frame::default(),
            workspace: None,
            asks: None,
            opening: 0,
            opened: HashSet::new(),
            arrival: None,
            first_address: None,
            closing: HashSet::new(),
            departures: Departures::default(),
            error: None,
            _listener: None,
        }
    });
    cx.set_global(Shared(own.clone()));
    own
}

impl OwnTabs {
    pub fn frame(&self) -> &Frame {
        &self.frame
    }

    pub fn workspace(&self) -> Option<&Workspace> {
        self.workspace.as_ref()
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
                self.control(TabCommand::Load(tab, Load::Address(url)), cx);
            }
        }
        self.is_opening() || self.arrival.is_some()
    }

    /// Sends `tab`, which the window just let go of, to `url`.
    pub fn send_off(&mut self, tab: Tab, url: String) {
        if let Some(workspace) = &self.workspace {
            self.departures.send(&self.tasks, workspace, tab, url);
        }
    }

    /// How many tabs still have to be sent off.
    pub fn departing(&self) -> watch::Receiver<usize> {
        self.departures.left.subscribe()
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
        self.error.as_deref()
    }

    pub fn clear_error(&mut self, cx: &mut Context<Self>) {
        self.error = None;
        cx.notify();
    }

    /// Makes the workspace, unless there is one or it is on its way. It starts
    /// the service, but no browser.
    pub fn start(&mut self, cx: &mut Context<Self>) {
        if self.asks.is_some() {
            return;
        }
        let (asks, asked) = mpsc::unbounded_channel();
        let (tell, mut told) = mpsc::unbounded_channel();
        let running = WORKERS.subscribe();
        let endpoint = self.endpoint.clone();
        self.tasks.spawn(async move {
            let _running = running;
            if let Err(why) = start(endpoint, asked, &tell).await {
                tell.send(Told::Ended(why)).ok();
            }
        });
        self.asks = Some(asks);
        // A window yet to hear of a failed open says why it failed.
        if self.arrival != Some(None) {
            self.error = None;
        }
        self._listener = Some(cx.spawn(async move |this, cx| {
            while let Some(told) = told.recv().await {
                if this.update(cx, |own, cx| own.take(told, cx)).is_err() {
                    break;
                }
            }
        }));
    }

    pub fn open(&mut self, cx: &mut Context<Self>) {
        self.start(cx);
        self.error = None;
        self.opening += 1;
        self.ask(Ask::Tab(TabCommand::Open(None)), cx);
    }

    pub fn control(&mut self, command: TabCommand, cx: &mut Context<Self>) {
        self.error = None;
        if let TabCommand::Close(tab) = &command {
            self.closing.insert(tab.0.clone());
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
            Told::Ready(id, endpoint) => self.workspace = Some(Workspace { id, endpoint }),
            Told::Changed(frame) => {
                self.frame = *frame;
                let tabs = self.frame.tabs();
                let open = |id: &String| tabs.iter().any(|row| row.tab.0 == *id);
                self.opened.retain(open);
                self.closing.retain(open);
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
                    _ => {}
                }
                self.error = error;
            }
            Told::Ended(why) => {
                self.frame = Frame::default();
                self.workspace = None;
                self.asks = None;
                self.closing.clear();
                self.arrival = (std::mem::take(&mut self.opening) > 0).then_some(None);
                if self.arrival.is_none() {
                    self.first_address = None;
                }
                self.error = Some(why);
            }
        }
        cx.notify();
    }
}

/// Starts the service if none runs, and then [`serve`]s.
async fn start(
    endpoint: Endpoint,
    asked: mpsc::UnboundedReceiver<Ask>,
    tell: &mpsc::UnboundedSender<Told>,
) -> Result<(), String> {
    tokio::select! {
        () = tell.closed() => return Ok(()),
        started = timeout(START_WITHIN, endpoint.ensure_service()) => {
            started
                .map_err(|_| NO_ANSWER.to_owned())?
                .map_err(|error| failure(&error, &endpoint))?;
        }
    }
    serve(endpoint, asked, tell).await
}

/// Makes the workspace, carries out what the window asks and ends the
/// workspace again, once the window's side is gone or the service is.
async fn serve(
    endpoint: Endpoint,
    asked: mpsc::UnboundedReceiver<Ask>,
    tell: &mpsc::UnboundedSender<Told>,
) -> Result<(), String> {
    let mut kept = match &endpoint.state_dir {
        Some(dir) => Kept::take_soon(dir).await,
        None => None,
    };
    if let Some(kept) = &mut kept {
        kept.end(&endpoint).await;
    }
    let why = |error: Error| failure(&error, &endpoint);
    let (own, person) = make(&endpoint).await.map_err(why)?;
    if let Some(kept) = &mut kept {
        kept.write(&own);
    }
    hide(&own);
    tell.send(Told::Ready(own.id.clone(), person.clone())).ok();
    let ran = tokio::select! {
        () = tell.closed() => Ok(()),
        ran = run(&person, asked, tell) => ran,
    };
    match &mut kept {
        Some(kept) => kept.end(&endpoint).await,
        None => drop(timeout(END_WITHIN, end(&endpoint, &own)).await),
    }
    ran.map_err(|error| match error {
        ActionError::Sdk(Error::Protocol(why)) if why == SERVICE_STOPPED => why,
        ActionError::Sdk(error) => failure(&error, &endpoint),
        error => error.to_string(),
    })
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

async fn run(
    person: &Endpoint,
    mut asked: mpsc::UnboundedReceiver<Ask>,
    tell: &mpsc::UnboundedSender<Told>,
) -> Result<(), ActionError> {
    let mut session = Session::connect(person).await?;
    session.refresh_dev_servers();
    let mut shown = Frame::default();
    // Where each tab last set out for.
    let mut started = HashMap::new();
    loop {
        let frame = readable(session.frame(), &started);
        if frame != shown {
            shown.clone_from(&frame);
            tell.send(Told::Changed(Box::new(frame))).ok();
        }
        tokio::select! {
            ask = asked.recv() => match ask {
                None => return Ok(()),
                Some(Ask::Discover) => session.refresh_dev_servers(),
                Some(Ask::Tab(command)) => {
                    let error = refusal(act(&mut session, &command).await)?;
                    let frame = readable(session.frame(), &started);
                    tell.send(Told::Changed(Box::new(frame))).ok();
                    tell.send(Told::Answered(command, error)).ok();
                }
            },
            event = session.recv() => {
                let SessionEvent::Browser(event) = event? else { continue };
                match &event {
                    Event::NavigationStarted { tab, url } if !is_error_page(url) => {
                        started.insert(tab.clone(), url.clone());
                    }
                    Event::TabClosed { tab } => drop(started.remove(tab)),
                    _ => {}
                }
                // The window's own opens are listed before their event comes.
                let by_page = match &event {
                    Event::TabOpened { tab, .. } => Some(Tab(tab.clone())),
                    _ => None,
                };
                let by_page = by_page.filter(|tab| session.tabs().get(tab).is_none());
                session.apply_event(&event).await?;
                if let Some(tab) = by_page {
                    refusal(act(&mut session, &TabCommand::Select(tab)).await)?;
                }
            }
        }
    }
}

/// Chromium shows a page of its own for one that did not load.
fn is_error_page(url: &str) -> bool {
    url.starts_with("chrome-error:")
}

/// `frame` with the address the person knows for a tab whose page did not
/// load.
fn readable(mut frame: Frame, started: &HashMap<String, String>) -> Frame {
    for row in frame.tabs.tabs_mut() {
        if is_error_page(&row.url) {
            row.url = started.get(&row.tab.0).cloned().unwrap_or_default();
            row.title = "Page did not load".into();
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

/// Drives one of these tabs. Its page gets the size of the page area, where an
/// agent's tab keeps the size its agent works in.
pub(super) struct OwnDriver {
    drive: DialogDriver,
    person: Endpoint,
    tab: Tab,
    /// The size the page is still to get.
    owed: Option<[f64; 2]>,
    pressed: bool,
    hold: Hold,
}

/// What the window and the driver of an own tab share.
#[derive(Clone)]
pub(super) struct Hold {
    pub unsent: Unsent,
    /// [`OwnTabs::departing`].
    pub departing: watch::Receiver<usize>,
}

impl OwnDriver {
    pub fn new(person: Endpoint, session: String, tab: Tab, hold: Hold) -> Self {
        Self {
            drive: DialogDriver::new(person.clone(), session, tab.clone()),
            person,
            tab,
            owed: None,
            pressed: false,
            hold,
        }
    }

    async fn resize(&self, [width, height]: [f64; 2]) -> Result<(), Error> {
        let side = |side: f64| side.clamp(*SIDES.start(), *SIDES.end()).round() as u32;
        let viewport = Viewport::new(side(width), side(height), 1.0);
        let token = self.person.person_token().await?;
        let mut client = Client::connect(&self.person.socket, &token).await?;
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
        // Taking this tab now would keep the one before from its address.
        self.hold.departing.wait_for(|left| *left == 0).await.ok();
        self.drive.take().await
    }

    async fn send(&mut self, input: DriveInput) -> Result<Sent, DriveError> {
        match input {
            DriveInput::Down { .. } => self.pressed = true,
            DriveInput::Up { .. } | DriveInput::Click { .. } => self.pressed = false,
            _ => {}
        }
        self.drive.send(input).await
    }

    async fn load(&mut self, input: DriveInput) -> Result<(), DriveError> {
        let loaded = self.drive.load(input.clone()).await;
        self.hold.unsent.sent(&input);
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
        let watched = self.drive.watched(poll).await?;
        // A dialog ends a press: no release follows it.
        if self.reach() == Reach::Blocked {
            self.pressed = false;
            // Nor does the tab go anywhere.
            self.hold.unsent.take();
        }
        if poll {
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
        self.hold.unsent.take();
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

    pub(super) fn stop(&mut self, cx: &mut Context<Self>) {
        self.take(Told::Ended(SERVICE_STOPPED.into()), cx);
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
                Ask::Discover => None,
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
        let started = HashMap::from([("t1".to_owned(), "https://nowhere.test/".to_owned())]);
        let frame = readable(frame, &started);
        let shown = |at: usize| {
            (
                frame.tabs()[at].url.as_str(),
                frame.tabs()[at].title.as_str(),
            )
        };
        assert_eq!(shown(0), ("https://nowhere.test/", "Page did not load"));
        assert_eq!(shown(1), ("", "Page did not load"));
    }

    #[test]
    fn only_the_address_entered_last_is_still_to_be_sent() {
        let go = |url: &str| DriveInput::Navigate { url: url.into() };
        let unsent = Unsent::default();
        unsent.note(&go("https://one.test/"));
        unsent.note(&go("https://two.test/"));
        unsent.sent(&go("https://one.test/"));
        assert_eq!(unsent.take().as_deref(), Some("https://two.test/"));
        assert_eq!(unsent.take(), None);
        unsent.note(&go("https://one.test/"));
        unsent.sent(&go("https://one.test/"));
        assert_eq!(unsent.take(), None);
        unsent.note(&go("https://one.test/"));
        unsent.note(&DriveInput::Stop);
        assert_eq!(unsent.take(), None, "the person stopped it");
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

    #[test]
    fn one_app_at_a_time_keeps_the_name_of_its_workspace() {
        let dir = tempfile::tempdir().unwrap();
        let key = |created_ms| SessionKey {
            id: "w3".into(),
            created_ms,
        };
        let mut kept = Kept::take(dir.path()).unwrap();
        assert_eq!(kept.read(), None);
        for created_ms in [1234, 5] {
            kept.write(&key(created_ms));
            assert_eq!(kept.read(), Some(key(created_ms)));
        }
        assert!(Kept::take(dir.path()).is_none(), "the app still runs");
        drop(kept);
        let mut kept = Kept::take(dir.path()).unwrap();
        assert_eq!(kept.read(), Some(key(5)));
    }

    #[cfg(unix)]
    mod live {
        use std::future::Future;
        use std::io::{BufRead as _, BufReader};

        use clast_browser_kit::tab_control::sdk::Watched;
        use clast_browser_sdk::Result as SdkResult;
        use tokio::sync::mpsc::{UnboundedReceiver, UnboundedSender};

        use super::super::*;

        struct Worker {
            asks: UnboundedSender<Ask>,
            told: UnboundedReceiver<Told>,
            workspace: Workspace,
            running: tokio::task::JoinHandle<Result<(), String>>,
        }

        impl Worker {
            async fn start(endpoint: &Endpoint) -> Self {
                let (asks, asked) = mpsc::unbounded_channel();
                let (tell, mut told) = mpsc::unbounded_channel();
                let service = endpoint.clone();
                let running = tokio::spawn(async move { serve(service, asked, &tell).await });
                let Some(Told::Ready(id, endpoint)) = told.recv().await else {
                    panic!("no workspace");
                };
                Self {
                    asks,
                    told,
                    workspace: Workspace { id, endpoint },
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
                        Told::Ready(..) => panic!("another workspace"),
                        Told::Ended(why) => panic!("{why}"),
                    }
                }
            }
        }

        fn hold() -> Hold {
            Hold {
                unsent: Unsent::default(),
                departing: watch::Sender::new(0).subscribe(),
            }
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
        async fn a_page_follows_its_area_while_the_person_has_it_and_then_closes() {
            let (_daemon, endpoint) = daemon::start().await;
            let mut worker = Worker::start(&endpoint).await;
            let frame = worker.act(TabCommand::Open(None)).await;
            let tab = frame.active().unwrap().tab.clone();
            let person = worker.workspace.endpoint.clone();
            let token = person.person_token().await.unwrap();
            let mut client = Client::connect(&person.socket, &token).await.unwrap();
            let id = worker.workspace.id.clone();
            let mut driver = OwnDriver::new(person, id, tab.clone(), hold());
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
            end_leftover(endpoint.clone()).await;
            assert!(!is_listed(&endpoint, &id).await);
        }

        #[tokio::test]
        async fn the_next_app_is_still_signed_in() {
            let (_daemon, endpoint) = daemon::start().await;
            let url = serve_page(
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
                        Told::Ended(why) => panic!("{why}"),
                        _ => {}
                    }
                }
                drop(worker.told);
                worker.running.await.unwrap().unwrap();
            }
        }

        #[tokio::test]
        async fn a_tab_left_right_after_its_address_goes_there_before_the_next_is_driven() {
            let (_daemon, endpoint) = daemon::start().await;
            let mut worker = Worker::start(&endpoint).await;
            let mut tabs = Vec::new();
            for _ in 0..3 {
                let frame = worker.act(TabCommand::Open(None)).await;
                tabs.push(frame.active().unwrap().tab.clone());
            }
            let shown = tabs.pop().unwrap();
            let workspace = worker.workspace.clone();
            let driver = |tab: &Tab, hold| {
                let Workspace { id, endpoint } = workspace.clone();
                OwnDriver::new(endpoint, id, tab.clone(), hold)
            };
            // The first one is still the window's when it is sent off.
            let mut held = driver(&tabs[0], hold());
            held.take().await.unwrap();
            let url = serve_page("<title>arrived</title>");
            let mut departures = Departures::default();
            let tasks = tokio::runtime::Handle::current();
            for tab in &tabs {
                departures.send(&tasks, &workspace, tab.clone(), url.clone());
            }
            let mut next = driver(
                &shown,
                Hold {
                    unsent: Unsent::default(),
                    departing: departures.left.subscribe(),
                },
            );
            let next = tokio::spawn(async move {
                next.take().await.unwrap();
                next
            });
            tokio::time::sleep(Duration::from_millis(300)).await;
            assert!(!next.is_finished(), "it would keep the others from going");
            drop(held);
            let mut next = timeout(SENT_WITHIN, next).await.unwrap().unwrap();
            let (x, y, pressed) = (9., 9., false);
            next.send(DriveInput::Move { x, y, pressed }).await.unwrap();
            assert!(next.driving());

            let mut arrived = HashSet::new();
            while arrived.len() < tabs.len() {
                let told = timeout(Duration::from_secs(10), worker.told.recv()).await;
                if let Some(Told::Changed(frame)) = told.expect("both pages") {
                    let rows = frame.tabs().iter().filter(|row| row.title == "arrived");
                    arrived.extend(rows.map(|row| row.tab.0.clone()));
                }
            }
            assert!(!arrived.contains(&shown.0));
        }

        /// A tab that a page opened, whose server then had no page for it. The
        /// browser never answers the first picture of it that the window asks
        /// for.
        #[tokio::test]
        async fn a_tab_that_never_showed_a_page_closes_at_once() {
            let (_daemon, endpoint) = daemon::start().await;
            let mut worker = Worker::start(&endpoint).await;
            let frame = worker.act(TabCommand::Open(None)).await;
            let opener = frame.active().unwrap().tab.clone();
            let Workspace { id, endpoint } = worker.workspace.clone();
            let driver =
                |tab: &Tab| OwnDriver::new(endpoint.clone(), id.clone(), tab.clone(), hold());
            let mut opening = driver(&opener);
            opening.take().await.unwrap();
            let url = serve_link();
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
            let tab = tab.await.expect("the link's tab");
            drop(opening);

            let mut watched = Watched::new(endpoint.clone(), id.clone(), tab.clone());
            let shown = tokio::spawn(async move { watched.shot().await.map(drop) });
            tokio::time::sleep(Duration::from_millis(500)).await;
            let mut driver = driver(&tab);
            let used = tokio::spawn(async move {
                driver.lay_out([700., 560.], 1.).await;
                driver.take().await.unwrap();
                let (x, y, pressed) = (60., 60., false);
                driver
                    .send(DriveInput::Move { x, y, pressed })
                    .await
                    .unwrap();
                std::future::pending::<()>().await;
            });
            // The size is given up by then, and the tab is the person's.
            tokio::time::sleep(RELEASED_WITHIN + Duration::from_millis(500)).await;
            assert!(!shown.is_finished(), "it showed a page");
            assert!(!used.is_finished());
            shown.abort();
            used.abort();
            let asked = Instant::now();
            worker.act(TabCommand::Close(tab)).await;
            assert!(asked.elapsed() < Duration::from_secs(1));
        }

        /// The address of a page that is one link to a new tab, for which the
        /// server has no page.
        fn serve_link() -> String {
            let server = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            let url = format!("http://{}/", server.local_addr().unwrap());
            std::thread::spawn(move || {
                for asked in server.incoming() {
                    let Ok(mut asked) = asked else { break };
                    let mut head = BufReader::new(&asked).lines().map_while(Result::ok);
                    let first = head.next().unwrap_or_default();
                    head.take_while(|line| !line.is_empty()).for_each(drop);
                    if first.contains(" /none ") {
                        write!(
                            asked,
                            "HTTP/1.1 204 No Content\r\nConnection: close\r\n\r\n"
                        )
                        .ok();
                        continue;
                    }
                    let head = "HTTP/1.1 200 OK\r\nContent-Type: text/html\r\nConnection: close";
                    let page = "<a href=/none target=_blank style=position:fixed;inset:0>go</a>";
                    write!(asked, "{head}\r\n\r\n{page}").ok();
                }
            });
            url
        }

        async fn find(endpoint: &Endpoint, id: &str) -> Option<SessionInfo> {
            let sessions = endpoint.list_sessions().await.unwrap();
            sessions.into_iter().find(|open| open.id == id)
        }

        /// Whether the session list has it.
        async fn is_listed(endpoint: &Endpoint, id: &str) -> bool {
            let open = find(endpoint, id).await;
            open.is_some_and(|open| !is_own(&open))
        }

        /// The next app is another process, which knows of no workspace.
        async fn forget(endpoint: &Endpoint, id: &str) {
            let open = find(endpoint, id).await.expect("a session");
            WORKSPACES.lock().unwrap().retain(|own| !is(&open, own));
        }

        /// The address of a server that answers everything with `page`.
        fn serve_page(page: &'static str) -> String {
            let server = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            let url = format!("http://{}/", server.local_addr().unwrap());
            std::thread::spawn(move || {
                for asked in server.incoming() {
                    let Ok(mut asked) = asked else { break };
                    let head = BufReader::new(&asked).lines().map_while(Result::ok);
                    head.take_while(|line| !line.is_empty()).for_each(drop);
                    let head = "HTTP/1.1 200 OK\r\nContent-Type: text/html\r\nConnection: close";
                    write!(asked, "{head}\r\n\r\n{page}").ok();
                }
            });
            url
        }

        #[tokio::test]
        async fn a_page_gets_its_size_after_a_dialog_that_ended_a_press() {
            let (_daemon, endpoint) = daemon::start().await;
            let mut worker = Worker::start(&endpoint).await;
            let frame = worker.act(TabCommand::Open(None)).await;
            let tab = frame.active().unwrap().tab.clone();
            let person = worker.workspace.endpoint.clone();
            let id = worker.workspace.id.clone();
            let mut driver = OwnDriver::new(person, id, tab, hold());
            driver.take().await.unwrap();
            let url = serve_page("<body onmousedown=alert(1) style=height:90vh>");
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
