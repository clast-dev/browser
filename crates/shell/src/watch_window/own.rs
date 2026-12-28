//! The person's own tabs: a Chromium workspace that this app makes for them,
//! apart from every agent's. It is there from the first look at the tabs until
//! the app quits, whatever the window shows meanwhile.

use std::collections::{HashMap, HashSet};
use std::sync::{LazyLock, Mutex, PoisonError};
use std::time::Duration;

use clast_browser_kit::tab_control::sdk::DialogDriver;
use clast_browser_kit::tab_control::{Drive, DriveError, Reach, Sent};
use clast_browser_kit::watched_input::SERVICE_STOPPED;
use clast_browser_sdk::{
    Client, DriveInput, Endpoint, Error, ErrorCode, Event, SessionInfo, Tab, Viewport,
    WatchedDialogState, WorkspaceEngine, WorkspaceOptions,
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
/// The sides of a page, in CSS pixels, whatever the window's size.
const SIDES: std::ops::RangeInclusive<f64> = 100.0..=4096.0;

/// The workspace of these tabs, which is no agent's session to list.
static WORKSPACE: Mutex<Option<SessionKey>> = Mutex::new(None);

/// A worker that runs has one, and a workspace to end.
static WORKERS: LazyLock<watch::Sender<()>> = LazyLock::new(watch::Sender::default);

/// Whether `session` holds the person's own tabs. A restarted service gives
/// the id to another session, made at another time.
pub(super) fn is_own(session: &SessionInfo) -> bool {
    let own = WORKSPACE.lock().unwrap_or_else(PoisonError::into_inner);
    own.as_ref()
        .is_some_and(|own| own.id == session.id && own.created_ms == session.created_ms)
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
    Answered {
        opens: bool,
        error: Option<String>,
    },
    Ended(String),
}

/// The workspace, once there is one.
#[derive(Clone)]
pub(super) struct Workspace {
    pub id: String,
    /// With the token that acts for the person in it.
    pub endpoint: Endpoint,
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

    /// Whether a tab is on its way. The first one can wait for a download of
    /// Chromium.
    pub fn is_opening(&self) -> bool {
        self.opening > 0
    }

    /// Whether the start page is in the shown tab, or there is no tab. A tab
    /// that a page opened loads something from its first moment.
    pub fn starts_blank(&self) -> bool {
        let Some(row) = self.frame.active() else {
            return true;
        };
        let by_person = self.is_opening() || self.opened.contains(&row.tab.0);
        row.url == "about:blank" && (by_person || !row.loading)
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
            if let Err(why) = serve(endpoint, asked, &tell).await {
                tell.send(Told::Ended(why)).ok();
            }
        });
        self.asks = Some(asks);
        self.error = None;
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
        self.opening += 1;
        self.ask(Ask::Tab(TabCommand::Open(None)), cx);
    }

    pub fn control(&mut self, command: TabCommand, cx: &mut Context<Self>) {
        self.ask(Ask::Tab(command), cx);
    }

    pub fn discover(&mut self, cx: &mut Context<Self>) {
        self.ask(Ask::Discover, cx);
    }

    fn ask(&mut self, ask: Ask, cx: &mut Context<Self>) {
        self.error = None;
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
                (self.opened).retain(|id| tabs.iter().any(|row| row.tab.0 == *id));
            }
            Told::Answered { opens, error } => {
                // The window shows a tab as soon as it is open.
                if let Some(row) = self.frame.active()
                    && opens
                    && error.is_none()
                {
                    self.opened.insert(row.tab.0.clone());
                }
                self.opening -= usize::from(opens);
                self.error = error;
            }
            Told::Ended(why) => {
                self.frame = Frame::default();
                self.workspace = None;
                self.asks = None;
                self.opening = 0;
                self.error = Some(why);
            }
        }
        cx.notify();
    }
}

/// Makes the workspace, carries out what the window asks and ends the
/// workspace again, once the window's side is gone or the service is.
async fn serve(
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
    let why = |error: Error| failure(&error, &endpoint);
    let (own, person) = make(&endpoint).await.map_err(why)?;
    *WORKSPACE.lock().unwrap_or_else(PoisonError::into_inner) = Some(own.clone());
    tell.send(Told::Ready(own.id.clone(), person.clone())).ok();
    let ran = tokio::select! {
        () = tell.closed() => Ok(()),
        ran = run(&person, asked, tell) => ran,
    };
    timeout(END_WITHIN, end(&endpoint, &own)).await.ok();
    ran.map_err(|error| match error {
        ActionError::Sdk(Error::Protocol(why)) if why == SERVICE_STOPPED => why,
        ActionError::Sdk(error) => failure(&error, &endpoint),
        error => error.to_string(),
    })
}

/// A new workspace, and how to act in it for the person.
async fn make(endpoint: &Endpoint) -> Result<(SessionKey, Endpoint), Error> {
    let mut owner = endpoint.for_person().await?;
    let options = WorkspaceOptions::new(WorkspaceEngine::Chromium);
    let grant = owner.create_workspace_on(options).await?;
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
    let same = |open: &SessionInfo| open.id == own.id && open.created_ms == own.created_ms;
    if sessions.iter().any(same) {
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
                    let opens = matches!(command, TabCommand::Open(_));
                    let error = refusal(act(&mut session, command).await)?;
                    let frame = readable(session.frame(), &started);
                    tell.send(Told::Changed(Box::new(frame))).ok();
                    tell.send(Told::Answered { opens, error }).ok();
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
                    refusal(act(&mut session, TabCommand::Select(tab)).await)?;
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
        Err(
            error @ (ActionError::InvalidAddress
            | ActionError::Unsupported(_)
            | ActionError::Sdk(Error::Service(_))),
        ) => Ok(Some(error.to_string())),
        Err(error) => Err(error),
    }
}

/// The window drives the tab it shows on another connection, and lets go of
/// it just before it asks to close it.
async fn act(session: &mut Session, command: TabCommand) -> Result<(), ActionError> {
    let closes = matches!(command, TabCommand::Close(_));
    let released = Instant::now() + RELEASED_WITHIN;
    loop {
        match session.act(Action::Tab(command.clone())).await {
            Err(ActionError::Sdk(error))
                if closes
                    && error.code() == Some(ErrorCode::UnderHumanControl)
                    && Instant::now() < released =>
            {
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
            done => return done,
        }
    }
}

/// Drives one of these tabs. Its page gets the size of the page area, where an
/// agent's tab keeps the size its agent works in.
pub(super) struct OwnDriver {
    drive: DialogDriver,
    person: Endpoint,
    tab: Tab,
    /// The connection that sizes the page.
    client: Option<Client>,
    pressed: bool,
}

impl OwnDriver {
    pub fn new(person: Endpoint, session: String, tab: Tab) -> Self {
        Self {
            drive: DialogDriver::new(person.clone(), session, tab.clone()),
            person,
            tab,
            client: None,
            pressed: false,
        }
    }

    async fn resize(&mut self, [width, height]: [f64; 2]) -> Result<(), Error> {
        let side = |side: f64| side.clamp(*SIDES.start(), *SIDES.end()).round() as u32;
        let viewport = Viewport::new(side(width), side(height), 1.0);
        let client = match self.client.take() {
            Some(client) => client,
            None => {
                let token = self.person.person_token().await?;
                Client::connect(&self.person.socket, &token).await?
            }
        };
        let client = self.client.insert(client);
        client.set_viewport(&self.tab, Some(viewport)).await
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
        match input {
            DriveInput::Down { .. } => self.pressed = true,
            DriveInput::Up { .. } | DriveInput::Click { .. } => self.pressed = false,
            _ => {}
        }
        self.drive.send(input).await
    }

    async fn load(&mut self, input: DriveInput) -> Result<(), DriveError> {
        self.drive.load(input).await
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

    /// The service sizes a tab only while nobody drives it.
    async fn lay_out(&mut self, size: [f64; 2], _: f64) -> bool {
        if self.pressed || self.reach() != Reach::Open {
            return false;
        }
        let driving = self.driving();
        if driving && self.drive.hand_back().await.is_err() {
            return false;
        }
        let resized = timeout(RELEASED_WITHIN, self.resize(size)).await;
        if driving && self.drive.take().await.is_err() {
            self.hang_up();
        }
        match resized {
            Ok(Ok(())) => true,
            // Soon it is free again. Any other answer stays the same.
            Ok(Err(error)) => !matches!(
                error.code(),
                Some(ErrorCode::UnderHumanControl | ErrorCode::DialogOpen)
            ),
            Err(_) => {
                self.client = None;
                true
            }
        }
    }

    fn polls(&self) -> bool {
        self.drive.polls()
    }

    async fn watched(&mut self, poll: bool) -> Result<Option<WatchedDialogState>, DriveError> {
        self.drive.watched(poll).await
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
        tests::Asked(asked)
    }

    pub(super) fn change(&mut self, change: impl FnOnce(&mut Frame), cx: &mut Context<Self>) {
        let mut frame = self.frame.clone();
        change(&mut frame);
        self.take(Told::Changed(Box::new(frame)), cx);
    }

    pub(super) fn answer_open(&mut self, error: Option<&str>, cx: &mut Context<Self>) {
        let error = error.map(str::to_owned);
        self.take(Told::Answered { opens: true, error }, cx);
    }
}

#[cfg(test)]
pub(super) mod tests {
    use super::*;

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

    #[cfg(unix)]
    mod live {
        use std::future::Future;

        use clast_browser_sdk::Result as SdkResult;
        use tokio::sync::mpsc::{UnboundedReceiver, UnboundedSender};

        use super::super::*;

        struct Worker {
            asks: UnboundedSender<Ask>,
            told: UnboundedReceiver<Told>,
            workspace: Workspace,
            _running: tokio::task::JoinHandle<Result<(), String>>,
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
                    _running: running,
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
                        Told::Answered { error, .. } => {
                            assert_eq!(error, None);
                            return frame.expect("the tabs before the answer");
                        }
                        Told::Ready(..) => panic!("another workspace"),
                        Told::Ended(why) => panic!("{why}"),
                    }
                }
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
            let mut driver = OwnDriver::new(person, id, tab.clone());
            let mut width = async || {
                let image = client.screenshot(&tab).await.unwrap().png;
                // A PNG has its width there.
                u32::from_be_bytes(image[16..20].try_into().unwrap())
            };
            assert!(driver.lay_out([700., 500.], 1.).await);
            assert_eq!(width().await, 700);
            driver.take().await.unwrap();
            assert!(driver.lay_out([810.4, 500.], 1.).await);
            assert!(driver.driving(), "the person still has the tab");
            assert_eq!(width().await, 810);

            // Not under a held button: the page would move under it.
            let at = |x| DriveInput::Down { x, y: 9., count: 1 };
            driver.send(at(9.)).await.unwrap();
            assert!(!driver.lay_out([900., 500.], 1.).await);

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
            worker._running.await.unwrap().unwrap();
            let sessions = endpoint.list_sessions().await.unwrap();
            let own = sessions.iter().find(|open| open.id == id);
            let ending = clast_browser_sdk::SessionState::Ending;
            assert!(own.is_none_or(|own| own.state == ending));
            drop(worker.asks);
        }
    }
}
