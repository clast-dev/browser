mod activity;
mod address_suggestions;
mod annotation;
mod control;
mod engine_host;
mod file_panel;
mod fill_offer;
mod history;
mod history_buttons;
mod home;
mod idle;
mod import_keychain;
mod last_look;
mod login;
mod menu_bar;
mod notes;
mod notify;
mod open_in;
mod page_slot;
mod pairing;
mod passwords;
mod personal;
mod popup;
mod profile;
mod recording;
mod save_offer;
mod search_link;
mod servers;
mod sessions;
mod settings;
mod share;
mod show;
mod sidebar;
mod sidebar_hint;
mod site_import;
mod site_signin;
mod theme;
mod usage;
mod viewer;
mod watch;
mod window;

use std::collections::HashMap;
use std::path::PathBuf;

use std::sync::Arc;
use std::time::{Duration, Instant};

use clast_browser_sdk::{
    Client, Endpoint, Error, ErrorCode, Event, Role, SigninEntry, SigninScope, Tab,
};
use clast_browser_view::personal::{DOWNLOAD_STARTED, FileAnswers, FileEvent};
use clast_browser_view::{
    AgentCursorState, AppKitHost, Error as ViewError, LoginForm, SavedLogins, SignIn, StoreId,
    ViewEvent,
};
use gpui::{
    ActivationPolicy, AnyElement, App, AppContext as _, Bounds, Context, Div, ElementInputHandler,
    Entity, EntityInputHandler, FocusHandle, Focusable as _, KeyBinding, Menu, MenuItem, OsAction,
    Render, ScrollHandle, SharedString, Stateful, Subscription, TitlebarOptions, Window,
    WindowOptions, actions, canvas, div, point, prelude::*, px,
};
use gpui_component::{
    ActiveTheme as _, Disableable as _, Root, Sizable as _,
    button::{Button, ButtonVariants as _},
    input::{Copy, Cut, InputEvent, InputState, Paste, Redo, SelectAll, Undo},
};
use gpui_kit_assets::IconName;
use objc2::{MainThreadMarker, MainThreadOnly as _, runtime::ProtocolObject, sel};
use objc2_app_kit::{
    NSApplication, NSApplicationPresentationOptions, NSPasteboard, NSPasteboardItem,
    NSPasteboardTypeString, NSWindow, NSWindowOcclusionState,
};
use objc2_foundation::{NSArray, NSData, NSString};
use tokio::sync::{Notify, broadcast, mpsc, oneshot};

use crate::address_prefix::{self, Prefix};
use crate::alerts::{AgentOpen, AgentTabs, Alert, FirstTab, WindowVisibility};

pub use self::engine_host::host as host_workspace;
pub use self::menu_bar::{EndpointSource, StatusMenu, open_browser, open_settings, run_app};
pub use self::passwords::{Authenticate, LoginStore};
use self::sidebar_hint::{Place, hinted};
#[doc(hidden)]
pub use self::site_signin::export as export_site_cookies;
use self::{
    activity::ActivityUi,
    address_suggestions::AddressUi,
    control::Kind,
    history::{HistoryReply, HistoryUi},
    idle::{MemoryPressure, NativePages, OpenNotes},
    notes::NotesPanel,
    page_slot::{FocusMonitor, PageSlot, chrome_has_focus, chrome_view, focus_chrome},
    pairing::{PairingCommand, PairingUi},
    recording::RecordingUi,
    sessions::{SessionCommand, SessionsUi},
    show::{GuestSlot, Showing},
    watch::{
        FrameSlot, InputMonitor, PageKeys, Stream, WatchStart, WatchUpdate, WatchView, Watching,
    },
};
#[cfg(test)]
use crate::NotesAction;
use crate::history::Change;
use crate::launch::{daemon_next_to_shell, ensure_service};
use crate::search::{search_engine, search_url, submission_url};
use crate::ui::address::{AddressFacts, Destination, address_input, submitted_address};
use crate::ui::servers::ServerId;
use crate::ui::settings::agents::{AgentApps, agent_apps};
use crate::ui::toolbar::{self, Travel};
use crate::ui::{
    self,
    pairing::{PairingAsk, PairingUpdate},
    settings::Restart,
};
use crate::usage::Reading;
use crate::watched_input::disconnect_message;
use crate::{
    AGENT_CURSOR_FILE, Action, ActionError, DevServers, Frame, Load, PickerState, Session,
    SessionEvent, TabCommand, TabRow, Tabs, interface_size, sidebar_collapsed, sidebar_width,
};
use clast_browser_kit::sleep::{IdleTabs, Sweep};
use clast_browser_kit::tabs::TabChange;

actions!(
    shell,
    [
        FocusAddress,
        FocusPage,
        NewTab,
        NewWebKitTab,
        NewChromiumTab,
        OpenInOtherEngine,
        CloseTab,
        ImportSiteSignIn,
        CopyWorkspaceToken,
        ManageApprovedAgents,
        InspectPage,
        ToggleInspection,
        ToggleSidebar,
        LargerInterface,
        SmallerInterface,
        DefaultInterface,
        ToggleUsage,
        OpenSettings,
        ToggleHistory,
        PickAgain,
        Quit
    ]
);

/// The margin between the window's frame and the page's rounded card.
const PAGE_INSET: f32 = 8.;
const WINDOW_TITLE: &str = "Clast Browser";

/// How long a window without its service waits before it tries to connect
/// again. Each failure doubles it, up to [`CONNECT_AGAIN_WITHIN`].
const CONNECT_AGAIN_AFTER: Duration = Duration::from_secs(1);
const CONNECT_AGAIN_WITHIN: Duration = Duration::from_secs(60);

/// How long a window that connects waits for when its workspace was made.
const LIST_WITHIN: Duration = Duration::from_secs(5);

const INSPECT_HINT: &str = "Inspection is on for this tab. In Safari, choose Develop → Inspect Apps and Devices, then this page. No Develop menu? Turn on Safari Settings → Advanced → Show features for web developers.";

enum Update {
    /// The agents' workspace token, when known, for Copy Workspace Token,
    /// and the window's workspace id with when it was made. The connection
    /// always sends its host; a test without views sends none.
    Ready(
        Frame,
        Option<Arc<AppKitHost>>,
        Option<String>,
        Option<(String, Option<u64>)>,
    ),
    Changed(Frame),
    Pairing(PairingUpdate),
    PairedTabOpened {
        tab: Tab,
        grant: String,
        name: String,
    },
    Selected(Frame),
    /// An agent's `select_tab` changed the shown tab: focus stays put.
    SelectedByAgent(Frame),
    /// The first tab an approved agent opened in this window.
    OpenedByAgent {
        frame: Frame,
        show: bool,
    },
    Finished(Frame, Option<String>),
    /// The Add of the note written on this tab was answered.
    NoteAddFinished(Tab, Frame, Option<String>),
    NoteEditFinished(Frame, Option<String>),
    NoteGroupFinished(Frame, Option<String>),
    ViewChanged(Option<Tab>),
    /// The person signed in on the tab's page (#102).
    SignedIn(Tab, SignIn),
    /// The tab's page shows a login form (#102).
    LoginForm(Tab, LoginForm),
    /// The page of one of the window's own tabs wants to save or read files.
    File(FileEvent, FileAnswers),
    /// The same of a tab of the agent's session with this id.
    AgentFile(String, FileEvent, watch::ToSession),
    WorkspaceRejected(&'static str, Option<oneshot::Sender<()>>),
    /// The connection was lost, or another try to connect failed. The window
    /// tries again for as long as something reads its commands.
    Disconnected(String),
    /// The service's effective settings; `None` when it did not answer.
    Settings(Option<Vec<clast_browser_sdk::settings::Setting>>),
    /// Every workspace as the service lists it; `None` when it did not answer.
    Sessions(Option<Vec<clast_browser_sdk::SessionInfo>>),
    /// The service answered this change, with why it failed.
    SessionChange(crate::sessions::Change, Option<String>),
    /// The history for the History view's search, or why the change or the
    /// read failed.
    History(Result<Vec<clast_browser_sdk::HistoryEntry>, String>),
    /// What the browser and each session cost; `None` when it did not answer.
    Stats(Option<(clast_browser_sdk::Stats, Reading)>),
    Usage(Reading),
    /// The service stopped for a restart; the window connects again.
    Restarting,
    /// The service refused to restart, with its reason (other sessions).
    RestartRefused(String),
    /// A watched tab's stream, for the watch that owns the slot.
    Watch(Arc<FrameSlot>, WatchUpdate),
    /// That tab's notes.
    WatchNotes(Arc<FrameSlot>, crate::watched_notes::Update),
    Personal(personal::Reply),
    /// The description a personal Chromium tab's page links to.
    SearchLink(Tab, clast_browser_view::personal::SearchLink),
    /// The connection's Copy for Agent worker (#565).
    ShareReady(share::Sharing),
    /// A Copy for Agent reply, from the worker of connection `.0`.
    Share(u64, share::ShareReply),
}

/// Why the page of `tab` did not load. An address that is a download did not
/// fail: the window asks where to save it.
fn load_error(tab: &TabRow) -> Option<&String> {
    let error = tab.navigation_error.as_ref();
    error.filter(|why| !why.ends_with(DOWNLOAD_STARTED))
}

/// A stats read in flight; dropping it cancels the read, so no figure from
/// an ended connection arrives after it.
struct StatsRead(tokio::task::JoinHandle<()>);

impl Drop for StatsRead {
    fn drop(&mut self) {
        self.0.abort();
    }
}

enum Command {
    Discover,
    Record(recording::Request),
    Browser(Action),
    Pairing(PairingCommand),
    SelectOpenedTab {
        tab: Tab,
        show: bool,
    },
    /// Undo an agent's first-tab selection the window declined: the
    /// session selects `tab` again, and the window keeps what it shows,
    /// a watched page included.
    KeepSelection(Tab),
    /// Read the service's effective settings for the settings view.
    Settings,
    Sessions(SessionCommand),
    /// Change the history if asked, then read it for the search `text`.
    History {
        change: Change,
        text: Option<String>,
        reply: HistoryReply,
    },
    /// Start or stop watching a headless tab (#9).
    Watch(WatchStart),
    /// Answer the files of a session whose tab this app shows as its own view.
    WatchFiles(watch::FilesStart),
    WatchNotes(watch::NotesStart),
    /// Restart the service so startup settings apply, then reconnect.
    Restart,
    /// Connect now rather than after the wait.
    Connect,
}

impl From<Action> for Command {
    fn from(action: Action) -> Self {
        Self::Browser(action)
    }
}

/// The window's tabs by address, and which one it showed, kept until the
/// window connects again: a service that started since has none of them.
#[derive(Debug, Default, PartialEq)]
struct Reopen {
    urls: Vec<String>,
    active: Option<usize>,
}

impl Reopen {
    fn of(open: &Tabs) -> Self {
        let tabs = open.tabs();
        Self {
            urls: tabs.iter().map(|tab| tab.url.clone()).collect(),
            active: open
                .active()
                .and_then(|active| tabs.iter().position(|tab| tab.tab == active.tab)),
        }
    }

    /// Opens the tabs again in order and shows the one that was shown. Each
    /// loads its exact address, which may be one the address bar refuses
    /// (an agent's `data:` page). A page that fails to load leaves its tab
    /// open on the error.
    async fn run(&self, session: &mut Session) -> Result<(), ActionError> {
        let mut opened = Vec::with_capacity(self.urls.len());
        for url in &self.urls {
            session.act(Action::Tab(TabCommand::Open(None))).await?;
            let tab = session.tabs().active().expect("an opened tab").tab.clone();
            if url != "about:blank" {
                let load = Load::Address(url.clone());
                match session.tabs.load(tab.clone(), load).await {
                    Ok(()) | Err(Error::Service(_)) => {}
                    Err(error) => return Err(error.into()),
                }
            }
            opened.push(tab);
        }
        if let Some(tab) = self.active.and_then(|i| opened.get(i)) {
            session
                .act(Action::Tab(TabCommand::Select(tab.clone())))
                .await?;
        }
        Ok(())
    }
}

/// Lets agents ask to join this window, marked when it is on the person's
/// profile.
async fn advertise(requests: &mut Client, profile: bool) -> clast_browser_sdk::Result<()> {
    if profile {
        requests.browser().set_profile_joinable(WINDOW_TITLE).await
    } else {
        requests.browser().set_joinable(Some(WINDOW_TITLE)).await
    }
}

/// What a connection leaves for the next one.
struct Left {
    commands: mpsc::Receiver<Command>,
    reopen: Reopen,
    /// Why the connection failed; `None` when the person restarts the service.
    error: Option<String>,
}

/// Waits until the window should try to connect again: for `wait`, or until
/// the person asks for it. `None` once the window is gone. What it was asked
/// before names tabs of the old workspace, whose ids the next one reuses.
async fn connect_again(
    mut commands: mpsc::Receiver<Command>,
    wait: Duration,
) -> Option<mpsc::Receiver<Command>> {
    let asked = async {
        loop {
            match commands.recv().await {
                Some(Command::Connect) => return true,
                Some(_) => {}
                None => return false,
            }
        }
    };
    let open = tokio::time::timeout(wait, asked).await.unwrap_or(true);
    open.then_some(commands)
}

/// Runs one connection to the service until the window closes, the
/// connection fails, or the person restarts the service.
async fn drive(
    endpoint: Endpoint,
    token: Option<String>,
    host: AppKitHost,
    mut actions: mpsc::Receiver<Command>,
    updates: mpsc::Sender<Update>,
    timeout: Duration,
    mut reopen: Reopen,
) -> Option<Left> {
    async fn run(
        endpoint: Endpoint,
        token: Option<String>,
        mut host: AppKitHost,
        actions: &mut mpsc::Receiver<Command>,
        updates: &mpsc::Sender<Update>,
        timeout: Duration,
        reopen: &mut Reopen,
    ) -> Result<Option<()>, ActionError> {
        let mut view_events = host.take_view_events().expect("new host receiver");
        let (file_answers, mut file_events) = host.answer_files();
        let mut session = Session::connect(&endpoint).await?;
        let fresh = session.tabs().active().is_none() && session.tabs().browser_exit().is_none();
        let profile = host
            .store_id()
            .is_some_and(|store| profile::is_profile_store(&store));
        let host = Arc::new(host);
        let pages = Arc::new(NativePages(host.clone()));
        session.tabs.set_host(pages.clone());
        if fresh {
            reopen.run(&mut session).await?;
        }
        advertise(session.tabs.requests(), profile).await?;
        if updates
            .send(Update::Pairing(PairingUpdate::Profile(profile)))
            .await
            .is_err()
        {
            return Ok(None);
        }
        let workspace = match session.tabs.requests().role() {
            Role::Workspace { workspace }
            | Role::Host { workspace, .. }
            | Role::Feature { workspace }
            | Role::Tab { workspace, .. }
            | Role::App { workspace } => Some(workspace.clone()),
            Role::Owner | Role::Pairing | Role::Unknown => None,
        };
        let workspace = match workspace {
            Some(id) => {
                // The window comes up without it when the service is slow.
                let listed = tokio::time::timeout(LIST_WITHIN, endpoint.list_sessions()).await;
                let listed = listed.ok().and_then(Result::ok).unwrap_or_default();
                let own = listed.iter().find(|session| session.id == id);
                let made = own.map(|session| session.created_ms);
                Some((id, made))
            }
            None => None,
        };
        if updates
            .send(Update::Ready(
                session.frame(),
                Some(host.clone()),
                token.clone(),
                workspace,
            ))
            .await
            .is_err()
        {
            return Ok(None);
        }
        let pressure = Arc::new(Notify::new());
        let _pressure = (!timeout.is_zero()).then(|| MemoryPressure::new(pressure.clone()));
        let interval = (timeout / 4).clamp(Duration::from_millis(25), Duration::from_secs(5));
        let mut timer = tokio::time::interval(interval);
        timer.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        let mut idle = IdleTabs::new(timeout);
        let mut sweep: Option<Sweep> = None;
        // A view event reaches the shell before the service records it, so a
        // usage read right after can miss it; the next idle tick reads again.
        let mut usage_stale = false;
        // Ends with this connection: dropping it unwatches.
        let mut _watch: Option<Stream> = None;
        // Copy for Agent's worker, which ends with this connection too.
        let (socket, share_token) = session.tabs.access();
        let (sharing, _share_worker) = share::start(socket, share_token, updates.clone());
        if updates.send(Update::ShareReady(sharing)).await.is_err() {
            return Ok(None);
        }
        // The requests the profile host holds for the person, shown now and
        // again whenever they change.
        let mut signins = site_signin::requests();
        signins.mark_changed();
        // A stats read samples CPU for a second, so it runs beside the
        // loop, one at a time, and ends with this connection.
        let mut stats: Option<StatsRead> = None;
        let (clip_done, mut finished_clips) = mpsc::unbounded_channel::<Tab>();
        let service = session
            .tabs
            .requests()
            .peer_pid()
            .and_then(crate::usage::Process::identify);
        loop {
            let tabs = session.tabs();
            *reopen = Reopen::of(tabs);
            let active = tabs.active().map(|tab| tab.tab.clone());
            idle.observe(tabs.tabs(), active.as_ref(), Instant::now());
            let idle_check = !timeout.is_zero() && sweep.is_none();
            let update = tokio::select! {
                Some(tab) = finished_clips.recv() => {
                    if let Some(annotation) = session.notes.annotations.get_mut(&tab.0) {
                        annotation.recording_finished();
                        session.rearm_annotation(&tab).await?;
                    }
                    Update::Changed(session.frame())
                }
                Ok(()) = signins.changed() => {
                    let waiting = signins.borrow_and_update().clone();
                    Update::Pairing(PairingUpdate::SigninRequests(waiting))
                }
                action = actions.recv() => {
                    let action = match action {
                        None => return Ok(None),
                        Some(Command::Browser(action)) => action,
                        Some(Command::Discover) => {
                            session.refresh_dev_servers();
                            continue;
                        }
                        Some(Command::SelectOpenedTab { tab, show }) => {
                            if !session.select_now(&tab) {
                                // The operation's event can reach the host
                                // before the engine's regular TabOpened.
                                session.relist().await?;
                                if !session.select_now(&tab) {
                                    continue;
                                }
                            }
                            sweep = None;
                            let frame = session.frame();
                            if updates.send(Update::OpenedByAgent { frame, show }).await.is_err() {
                                return Ok(None);
                            }
                            continue;
                        }
                        Some(Command::KeepSelection(tab)) => {
                            session.select_now(&tab);
                            continue;
                        }
                        Some(Command::Restart) => {
                            // The service ends this workspace with it, so
                            // the next connection opens the tabs again.
                            let message = match endpoint.stop_service().await {
                                Ok(()) => {
                                    // Sent during the stop, they name tabs of
                                    // the old workspace, whose ids the new one
                                    // reuses for other tabs.
                                    while actions.try_recv().is_ok() {}
                                    return Ok(Some(()));
                                }
                                Err(Error::Service(error)) => error.message,
                                Err(error) => error.to_string(),
                            };
                            if updates.send(Update::RestartRefused(message)).await.is_err() {
                                return Ok(None);
                            }
                            continue;
                        }
                        // It is connected already.
                        Some(Command::Connect) => continue,
                        Some(Command::Settings) => {
                            let running = endpoint.settings().await.ok();
                            if updates.send(Update::Settings(running)).await.is_err() {
                                return Ok(None);
                            }
                            continue;
                        }
                        Some(Command::History { change, text, reply }) => {
                            if !history::answer(&endpoint, change, text, reply, updates).await {
                                return Ok(None);
                            }
                            continue;
                        }
                        Some(Command::Sessions(SessionCommand::Stats)) => {
                            if stats.as_ref().is_none_or(|read| read.0.is_finished()) {
                                let (endpoint, updates) = (endpoint.clone(), updates.clone());
                                stats = Some(StatsRead(tokio::spawn(async move {
                                    let read = crate::usage::sample_stats(&endpoint, service).await.ok();
                                    let _ = updates.send(Update::Stats(read)).await;
                                })));
                            }
                            continue;
                        }
                        Some(Command::Sessions(command)) => {
                            if matches!(command, SessionCommand::Refresh)
                                && updates.send(Update::Usage(crate::usage::sample(service))).await.is_err()
                            {
                                return Ok(None);
                            }
                            if !command.run(&endpoint, updates).await {
                                return Ok(None);
                            }
                            continue;
                        }
                        Some(Command::Record(request)) => {
                            request.start(&endpoint, &mut session, clip_done.clone()).await;
                            continue;
                        }
                        Some(Command::Watch(start)) => {
                            _watch = Some(Stream::start(&endpoint, start, updates.clone()));
                            continue;
                        }
                        Some(Command::WatchFiles(start)) => {
                            tokio::spawn(start.run(endpoint.clone(), updates.clone()));
                            continue;
                        }
                        Some(Command::WatchNotes(start)) => {
                            start.run(&endpoint, updates.clone());
                            continue;
                        }
                        Some(Command::Pairing(action)) => {
                            let update = match action.run(session.tabs.requests(), &endpoint).await {
                                Ok(Some(update)) => Update::Pairing(update),
                                Ok(None) => continue,
                                Err(Error::Service(error)) => {
                                    Update::Finished(session.frame(), Some(error.message))
                                }
                                Err(error) => return Err(error.into()),
                            };
                            if updates.send(update).await.is_err() {
                                return Ok(None);
                            }
                            continue;
                        }
                    };
                    let selected_from_chrome = matches!(action, Action::Tab(TabCommand::Select(_)));
                    let adding_note = match &action {
                        Action::Notes(crate::NotesAction::Queue { tab, .. }) => Some(tab.clone()),
                        _ => None,
                    };
                    let editing_note = matches!(&action, Action::Notes(action) if action.submits_edit());
                    let grouping_notes = matches!(&action, Action::Notes(action) if action.changes_group());
                    if matches!(
                        action,
                        Action::Tab(
                            TabCommand::Open(_) | TabCommand::Select(_) | TabCommand::Close(_)
                        )
                    ) {
                        sweep = None;
                    }
                    let error = match session.act(action).await {
                        Ok(()) => None,
                        Err(ActionError::Sdk(Error::Service(body))) if grouping_notes => {
                            Some(body.message)
                        }
                        Err(
                            error @ (ActionError::InvalidAddress
                            | ActionError::Unsupported(_)
                            | ActionError::Sdk(Error::Service(_))),
                        ) => Some(error.to_string()),
                        Err(error) => return Err(error),
                    };
                    let frame = session.frame();
                    if let Some(tab) = adding_note {
                        Update::NoteAddFinished(tab, frame, error)
                    } else if editing_note {
                        Update::NoteEditFinished(frame, error)
                    } else if grouping_notes {
                        Update::NoteGroupFinished(frame, error)
                    } else if selected_from_chrome && error.is_none() {
                        Update::Selected(frame)
                    } else {
                        Update::Finished(frame, error)
                    }
                }
                event = session.recv() => {
                    let event = event?;
                    if let SessionEvent::Browser(event) = &event {
                        if matches!(event, Event::NoteChanged { .. } | Event::NoteGroupChanged { .. }) {
                            sweep = None;
                        }
                        // The agents' pointer is not the person's: it goes
                        // when they take the tab. The host does not hear of it.
                        if let Event::TakenOver { tab } = event {
                            host.clear_agent_cursor(&Tab(tab.clone()));
                        }
                        // Nor, from an older service, that the agent's grant ended.
                        if let Event::TabAgent { tab, agent: None } = event
                            && !host.ends_agent_cursors()
                        {
                            host.clear_agent_cursor(&Tab(tab.clone()));
                        }
                        if matches!(event, Event::Lagged { .. }) {
                            // The stream cannot replay pending joins. End them before
                            // subscribing again so nobody waits on a lost prompt.
                            session.tabs.requests().browser().set_joinable(None).await?;
                            session.apply_event(event).await?;
                            advertise(session.tabs.requests(), profile).await?;
                            if updates.send(Update::Pairing(PairingUpdate::ClearRequests)).await.is_err() {
                                return Ok(None);
                            }
                        } else {
                            session.apply_event(event).await?;
                        }
                    }
                    match event {
                        SessionEvent::Browser(Event::JoinRequested { request, name, project, own_space, role }) => {
                            Update::Pairing(PairingUpdate::Requested { request, name, project, own_space, role })
                        }
                        SessionEvent::Browser(Event::JoinEnded { request, .. }) => {
                            Update::Pairing(PairingUpdate::Ended(request))
                        }
                        SessionEvent::Browser(Event::Joined { name, project, own_space, .. }) => {
                            Update::Pairing(PairingUpdate::Joined { name, project, own_space })
                        }
                        SessionEvent::Browser(Event::PairedTabOpened { tab, grant, name }) => {
                            Update::PairedTabOpened { tab: Tab(tab), grant, name }
                        }
                        SessionEvent::Browser(Event::TabOpened { .. } | Event::TabClosed { .. }) => {
                            if updates.send(Update::Changed(session.frame())).await.is_err() {
                                return Ok(None);
                            }
                            session.refresh_usage().await?;
                            Update::Changed(session.frame())
                        }
                        // Both reconcile the tab list without per-tab events. A failed
                        // count after a browser exit keeps the old footer, not the session.
                        SessionEvent::Browser(Event::Lagged { .. } | Event::BrowserExited { .. }) => {
                            if updates.send(Update::Changed(session.frame())).await.is_err() {
                                return Ok(None);
                            }
                            let _ = session.refresh_usage().await;
                            Update::Changed(session.frame())
                        }
                        _ => Update::Changed(session.frame()),
                    }
                }
                Some(event) = file_events.recv() => Update::File(event, file_answers.clone()),
                event = view_events.recv() => match event {
                    Ok(view @ (ViewEvent::Ready(_) | ViewEvent::Slept(_))) => {
                        let (tab, asleep) = match view {
                            ViewEvent::Ready(tab) => (tab, false),
                            ViewEvent::Slept(tab) => (tab, true),
                            ViewEvent::Attached
                            | ViewEvent::Select(..)
                            | ViewEvent::SignedIn(..)
                            | ViewEvent::LoginForm(..) => {
                                unreachable!("matched above")
                            }
                        };
                        session.set_tab_asleep(&tab, asleep);
                        // A woken tab restarts its idle clock; a sleeping one is
                        // skipped by the sweep, so touching it is harmless.
                        idle.touched(&tab, Instant::now());
                        if updates.send(Update::ViewChanged(Some(tab))).await.is_err() {
                            return Ok(None);
                        }
                        // Waking and sleeping change the loaded tab count.
                        session.refresh_usage().await?;
                        usage_stale = true;
                        Update::Changed(session.frame())
                    }
                    // The service refused it already while the person holds a
                    // tab or picks; the host waits for the mount this causes.
                    Ok(ViewEvent::Select(tab, until)) => {
                        // A request the agent already got view_not_mounted
                        // for changes nothing. The person may also have taken
                        // a tab or started a pick since the service checked:
                        // leave their window, and the request times out.
                        if Instant::now() >= until
                            || session
                            .tabs()
                            .tabs()
                            .iter()
                            .any(|t| {
                                t.held_by_you
                                    || matches!(
                                        session.notes.picker(&t.tab),
                                        Some(PickerState::Picking | PickerState::Cancelling)
                                    )
                            })
                        {
                            continue;
                        }
                        // No await between the checks and the switch.
                        if !session.select_now(&tab) {
                            // A tab closed meanwhile: the request times out.
                            continue;
                        }
                        sweep = None;
                        Update::SelectedByAgent(session.frame())
                    }
                    Ok(ViewEvent::SignedIn(tab, sign_in)) => Update::SignedIn(tab, sign_in),
                    Ok(ViewEvent::LoginForm(tab, form)) => Update::LoginForm(tab, form),
                    Ok(ViewEvent::Attached) | Err(broadcast::error::RecvError::Lagged(_)) => Update::ViewChanged(None),
                    Err(broadcast::error::RecvError::Closed) => {
                        return Err(Error::Protocol("The workspace host disconnected.".into()).into());
                    }
                },
                () = Sweep::wait(sweep.as_mut()), if sweep.is_some() => {
                    sweep = None;
                    continue;
                },
                pressure = async {
                    tokio::select! {
                        _ = pressure.notified() => true,
                        _ = timer.tick() => false,
                    }
                }, if idle_check => {
                    if std::mem::take(&mut usage_stale) {
                        let _ = session.refresh_usage().await;
                        if updates.send(Update::Changed(session.frame())).await.is_err() {
                            return Ok(None);
                        }
                    }
                    let now = Instant::now();
                    let tabs = session.tabs().tabs();
                    for tab in tabs {
                        if let Some(at) = host.agent_acted_at(&tab.tab) {
                            idle.agent_acted(&tab.tab, at);
                        }
                    }
                    let candidates = idle.candidates(tabs, now, pressure);
                    idle.attempted(&candidates, now);
                    sweep = Sweep::start(pages.clone(), OpenNotes::new(&endpoint), candidates, now);
                    continue;
                },
            };
            if active.as_ref() != session.tabs().active().map(|tab| &tab.tab) {
                sweep = None;
            }
            if updates.send(update).await.is_err() {
                return Ok(None);
            }
        }
    }
    let ended = run(
        endpoint,
        token,
        host,
        &mut actions,
        &updates,
        timeout,
        &mut reopen,
    )
    .await;
    let error = match ended {
        Ok(Some(())) => {
            let _ = updates.send(Update::Restarting).await;
            None
        }
        Ok(None) => return None,
        Err(ActionError::Sdk(error)) => Some(disconnect_message(&error)),
        Err(error) => Some(error.to_string()),
    };
    Some(Left {
        commands: actions,
        reopen,
        error,
    })
}

/// What the prompt for an agent's login fill shows, for native checks.
#[doc(hidden)]
#[derive(Debug, Clone, PartialEq)]
pub struct LoginFillPrompt {
    pub agent: String,
    pub site: String,
    pub project: Option<String>,
    pub usernames: Vec<String>,
    /// The scope of an earlier approval that already covers the fill.
    pub approved: Option<SigninScope>,
    /// What the fill puts in: a password, or the username of a first step.
    pub field: clast_browser_sdk::LoginField,
}

/// The native chrome inside the window's GPUI root.
pub struct Shell {
    personal: personal::Ui,
    frame: Frame,
    address_ui: AddressUi,
    home: Option<home::Home>,
    home_ui: home::HomeUi,
    search_links: search_link::Asked,
    focus: FocusHandle,
    sidebar: crate::ui::sidebar::SidebarView,
    /// The settings view, while it is open.
    settings: Option<settings::SettingsUi>,
    cookie_import: settings::ImportProgress,
    password_import: settings::ImportProgress,
    history: Option<HistoryUi>,
    site_import_fixture: Option<site_import::Source>,
    page: PageSlot,
    notes: NotesPanel,
    notes_visible: bool,
    notes_scroll: Option<ScrollHandle>,
    note_editors: HashMap<String, annotation::Composer>,
    viewer: Option<viewer::OpenViewer>,
    recording: RecordingUi,
    activity: ActivityUi,
    usage: usage::UsageUi,
    pairing: PairingUi,
    agent_tabs: AgentTabs,
    wake_on_selection: bool,
    focus_page_on_mount: bool,
    page_should_have_focus: bool,
    page_had_focus_on_mouse_down: bool,
    /// Whether AppKit gives the keys to the page on screen, when that is a
    /// personal WebKit tab or an agent's that this app hosts.
    native_page_has_keys: bool,
    form_keys: servers::FormKeys,
    workspace_token: Option<String>,
    actions: mpsc::Sender<Command>,
    /// From the watched tab of a server, whose stream is no part of the
    /// connection to this computer's service.
    server_updates: mpsc::Sender<Update>,
    connected: bool,
    /// From the Restart browser click until the window is ready again or
    /// the restart is refused: no action may name a tab of the old
    /// workspace, whose ids the new one reuses.
    restarting: bool,
    /// While the service is away, until the person chooses Try again.
    offers_connect: bool,
    error: Option<String>,
    /// The last error about a watched tab, and the server it is on, or about
    /// something else that the person asked of a server.
    watch_error: Option<(Option<ServerId>, String)>,
    notice: Option<String>,
    /// Copy for Agent's worker on the current connection (#565).
    sharing: Option<share::Sharing>,
    /// The tab whose code the share notice tells the person to paste.
    share_notice_tab: Option<Tab>,
    menus_show_inspectable: bool,
    retry_workspace: Option<oneshot::Sender<()>>,
    /// Where the sidebar setting is saved; `None` keeps it for this launch.
    preferences: Option<PathBuf>,
    sidebar_collapsed: bool,
    sessions: SessionsUi,
    servers: Option<servers::ServersUi>,
    /// The headless tab shown live in the page area, if any (#9).
    watching: Option<Watching>,
    unfinished: watch::Unfinished,
    /// The backstage tab shown live in the page area, if any (#23).
    showing: Option<Showing>,
    /// The offer to save the login the person just used on a tab (#102).
    save_offer: Option<save_offer::PendingOffer>,
    /// Each tab's offer to fill a saved login into its login form (#102).
    fill_offers: Vec<fill_offer::PendingFill>,
    /// The Keychain logins and never-saved sites the offers read and write.
    logins: LoginStore,
    /// The agents' environment in place of the process's, for tests.
    agents_env: Option<crate::agents::Env>,
    agents: Entity<AgentApps>,
    guest: GuestSlot,
    watch_view: WatchView,
    /// Where the window is, for the next one.
    window_frame: Option<window::Remembered>,
    /// The watched page's text input (#14).
    page_keys: Entity<PageKeys>,
    /// A request's session, when that was made, and its tab, to show once the
    /// session list allows it (#11).
    reveal: Option<(String, Option<u64>, crate::alerts::Target)>,
    /// The window's own workspace id, once connected.
    workspace: Option<String>,
    /// When that was made, if the service said.
    workspace_made: Option<u64>,
    /// The expanded sidebar's width in points.
    sidebar_width: f32,
    /// The window's content size at the last draw.
    viewport: Option<gpui::Size<gpui::Pixels>>,
    /// The interface size the traffic lights were last placed for.
    lights_size: u32,
    /// The pointer's x and the width when a sidebar resize started.
    sidebar_resize: Option<(gpui::Pixels, f32)>,
    drag_window: bool,
    /// The update check beside the settings gear.
    updates: Entity<crate::update::Updates>,
    _focus_monitor: Option<FocusMonitor>,
    _history_buttons: Option<InputMonitor>,
    _window_activation: Subscription,
    _focus_lost: Subscription,
    _window_closed: Subscription,
    _backstage_hosts: Subscription,
    _updates_changed: Subscription,
}

impl Shell {
    fn new(
        window: &mut Window,
        cx: &mut Context<Self>,
        actions: mpsc::Sender<Command>,
        updates: mpsc::Receiver<Update>,
        preferences: Option<PathBuf>,
    ) -> Self {
        theme::set_interface_size(preferences.as_deref().map_or(100, interface_size), cx);
        let address_ui = AddressUi::new(window, cx);
        let entity = cx.entity().downgrade();
        let focus_monitor = FocusMonitor::new(window, cx.to_async(), move |window, cx, escape| {
            entity
                .update(cx, |shell, cx| {
                    if shell.viewer.is_some() {
                        if escape {
                            shell.close_viewer(window, cx);
                        }
                        return escape;
                    }
                    if escape && shell.usage.open {
                        shell.toggle_usage(window, cx);
                        return true;
                    }
                    if shell.page.has_focus(window) {
                        shell.reset_address_edit(cx);
                        shell.page_should_have_focus = true;
                        shell.focus.focus(window, cx);
                    }
                    let native = shell.private_webkit_view().or_else(|| shell.guest.page());
                    shell.native_page_has_keys =
                        native.is_some_and(|page| page_slot::has_focus_within(window, &page));
                    false
                })
                .unwrap_or(false)
        });
        let history_buttons =
            history_buttons::monitor(window, cx.entity().downgrade(), cx.to_async());
        let window_activation = cx.observe_window_activation(window, |shell, window, cx| {
            if !window.is_window_active() {
                shell.reset_address_edit(cx);
            }
            shell.report_focus(window, cx);
        });
        // A focused field that goes, such as the editor of a saved note, takes
        // the focus along: no shortcut or menu entry of the window works then.
        let focus_lost = cx.on_focus_lost(window, |shell, window, cx| {
            if shell.viewer.is_none() {
                shell.focus.focus(window, cx);
            }
        });
        let window_id = window.window_handle().window_id();
        let shell = cx.weak_entity();
        let window_closed = cx.on_window_closed(move |cx, closed| {
            if closed == window_id {
                let _ = shell.update(cx, |shell, _| shell.stop_showing());
            }
        });
        let backstage_hosts = cx.observe_global::<engine_host::Backstaged>(|shell, cx| {
            shell.show_woken(cx);
            if shell
                .showing
                .as_ref()
                .is_some_and(|showing| !showing.live(cx))
            {
                shell.stop_showing();
                cx.notify();
            }
        });
        let (server_updates, from_servers) = mpsc::channel(32);
        for mut updates in [updates, from_servers] {
            cx.spawn_in(window, async move |shell, cx| {
                while let Some(update) = updates.recv().await {
                    if cx
                        .update(|window, cx| {
                            shell.update(cx, |shell, cx| shell.update(update, window, cx))
                        })
                        .is_err()
                    {
                        break;
                    }
                }
            })
            .detach();
        }
        cx.spawn(async move |shell, cx| {
            loop {
                if shell
                    .update(cx, |shell, cx| {
                        shell.refresh_sessions();
                        // Age out the gauge even if the connection stops answering.
                        shell.usage.view.update(cx, |view, cx| view.age(cx));
                    })
                    .is_err()
                {
                    break;
                }
                cx.background_executor()
                    .timer(crate::sessions::POLL_EVERY)
                    .await;
            }
        })
        .detach();
        let updates = settings::app_updates(cx);
        let updates_changed = cx.observe(&updates, |_, _, cx| cx.notify());
        let cursor_settings = preferences
            .as_deref()
            .map(|dir| dir.join(AGENT_CURSOR_FILE));
        let guest = GuestSlot::new(cursor_settings.clone());
        let page = PageSlot::new(cursor_settings);
        let watch_view = WatchView::default();
        let page_keys = cx.new(|cx| PageKeys::new(watch_view.keys(), window, cx));
        Self {
            personal: personal::Ui::new(window, cx),
            frame: Frame::default(),
            address_ui,
            home: None,
            home_ui: home::HomeUi::load(preferences.as_deref(), window, cx),
            search_links: search_link::Asked::default(),
            focus: cx.focus_handle(),
            sidebar: Self::new_sidebar(window, cx),
            settings: None,
            cookie_import: settings::ImportProgress::default(),
            password_import: settings::ImportProgress::default(),
            history: None,
            site_import_fixture: None,
            page,
            notes: NotesPanel::new(cx),
            notes_visible: false,
            notes_scroll: None,
            note_editors: HashMap::new(),
            viewer: None,
            recording: RecordingUi::new(cx),
            activity: ActivityUi::default(),
            usage: usage::UsageUi::load(preferences.as_deref(), window, cx),
            pairing: PairingUi::new(cx),
            agent_tabs: AgentTabs::default(),
            wake_on_selection: false,
            focus_page_on_mount: false,
            page_should_have_focus: false,
            page_had_focus_on_mouse_down: false,
            native_page_has_keys: false,
            form_keys: servers::FormKeys::default(),
            workspace_token: None,
            actions,
            server_updates,
            connected: false,
            restarting: false,
            offers_connect: false,
            error: None,
            watch_error: None,
            notice: None,
            sharing: None,
            share_notice_tab: None,
            menus_show_inspectable: false,
            retry_workspace: None,
            sidebar_collapsed: preferences.as_deref().is_some_and(sidebar_collapsed),
            sidebar_width: sidebar::clamp_width(
                preferences
                    .as_deref()
                    .and_then(sidebar_width)
                    .unwrap_or(sidebar::SIDEBAR_WIDTH),
            ),
            viewport: None,
            lights_size: 100,
            sidebar_resize: None,
            servers: servers::ServersUi::new(preferences.clone(), window, cx),
            sessions: SessionsUi::new(
                preferences
                    .as_deref()
                    .is_some_and(crate::sessions::section_open),
                window,
                cx,
            ),
            watching: None,
            unfinished: watch::Unfinished::default(),
            showing: None,
            save_offer: None,
            fill_offers: Vec::new(),
            logins: LoginStore::shell(),
            agents_env: None,
            agents: agent_apps(cx),
            guest,
            watch_view,
            page_keys,
            reveal: None,
            workspace: None,
            workspace_made: None,
            window_frame: preferences
                .clone()
                .map(|dir| window::Remembered::new(dir, window, cx)),
            preferences,
            drag_window: false,
            updates,
            _focus_monitor: focus_monitor,
            _history_buttons: history_buttons,
            _window_activation: window_activation,
            _focus_lost: focus_lost,
            _window_closed: window_closed,
            _backstage_hosts: backstage_hosts,
            _updates_changed: updates_changed,
        }
    }

    /// The service tab summaries and current selection.
    pub fn frame(&self) -> &Frame {
        &self.frame
    }

    /// The notice, unless it is one for the strip above a personal page.
    fn notice_bar(&self) -> Option<String> {
        self.notice.clone().filter(|_| !self.notice_in_strip())
    }

    /// The strip above a page that is not one of the window's own.
    fn strip(&self) -> Option<String> {
        let Some(watch) = &self.watching else {
            return self.showing.as_ref().map(|s| s.banner.clone());
        };
        let personal = self.personal_tab();
        let access = personal.and_then(|tab| self.personal.access(tab));
        let has = access.map(|access| match access.held {
            true => (crate::PERSONAL_HELD, "You have control."),
            false if self.annotating_watched() => (crate::PERSONAL_ANNOTATED, "The agent waits."),
            false if personal.is_some_and(|tab| self.personal.agents(tab).len() > 1) => {
                (crate::PERSONAL_SHARED_MORE, "Several agents have this tab.")
            }
            false => (crate::PERSONAL_SHARED, "An agent has this tab."),
        });
        if let Some(wrong) = self.page_wrong() {
            // Who has the tab stays in view, and leaves room for the rest.
            return Some(match has {
                Some((_, brief)) => format!("{brief} {wrong}"),
                None => wrong.to_owned(),
            });
        }
        let said = (watch.waiting.as_deref())
            .or(self.personal_notice())
            .or(has.map(|(full, _)| full));
        Some(said.unwrap_or(&watch.banner).to_owned())
    }

    /// What the strip says went wrong on the personal page below it.
    fn page_wrong(&self) -> Option<&str> {
        let watch = self.watching.as_ref()?;
        let trouble = watch.trouble.as_deref().filter(|_| watch.waiting.is_none());
        watch.crashed.then_some(crate::PERSONAL_CRASHED).or(trouble)
    }

    /// The line above the page, for native checks.
    #[doc(hidden)]
    pub fn notice(&self) -> Option<&str> {
        self.notice.as_deref()
    }

    /// The question the save offer asks, for native checks.
    #[doc(hidden)]
    pub fn save_offer(&self) -> Option<String> {
        self.shown_save_offer()
            .map(crate::logins::SaveOffer::question)
    }

    /// Answers the save offer with Not now, for native checks.
    #[doc(hidden)]
    pub fn decline_save_offer(&mut self, cx: &mut Context<Self>) {
        self.answer_save_offer(save_offer::Answer::NotNow, cx);
    }

    /// Answers the save offer with Never for this site, for native checks.
    #[doc(hidden)]
    pub fn never_save_offer(&mut self, cx: &mut Context<Self>) {
        self.answer_save_offer(save_offer::Answer::Never, cx);
    }

    /// The question the fill offer asks and the usernames it offers, for
    /// native checks.
    #[doc(hidden)]
    pub fn fill_offer(&self) -> Option<(String, Vec<String>)> {
        self.shown_fill_offer()
            .map(|offer| (offer.question(), offer.usernames.clone()))
    }

    /// Answers the fill offer with a username, or Not now, for native checks.
    #[doc(hidden)]
    pub fn answer_fill(&mut self, username: Option<&str>, cx: &mut Context<Self>) {
        if let Some(serial) = self.shown_fill_serial() {
            self.answer_fill_offer(serial, username, cx);
        }
    }

    /// Reads and changes the agents in `env` instead of the process's, for
    /// native checks: they never run the person's agent CLIs.
    #[doc(hidden)]
    pub fn use_agents_env(&mut self, env: crate::agents::Env) {
        self.agents_env = Some(env);
    }

    /// Reads and writes logins in `store` instead of the person's, for
    /// native checks.
    #[doc(hidden)]
    pub fn use_login_store(&mut self, store: LoginStore) {
        // Agents' fills read the same store.
        passwords::fill_from(&store);
        self.logins = store;
    }

    /// The credential an SDK client can use to join this window's workspace.
    pub fn workspace_token(&self) -> Option<&str> {
        self.workspace_token.as_deref()
    }

    /// The join request the prompt shows: the agent's name and reported
    /// project.
    pub fn join_request(&self, cx: &App) -> Option<(String, Option<String>)> {
        self.pairing(cx).shown_request()
    }

    /// Answers the shown join request with Allow (the default scope) or
    /// Deny, for native checks.
    #[doc(hidden)]
    pub fn answer_join(&mut self, allow: bool, cx: &mut Context<Self>) {
        let view = self.pairing.view.clone();
        let answer = view.update(cx, |view, cx| {
            view.answer(view.shown_join_id()?, allow, None, cx)
        });
        self.ask_pairing(answer, cx);
    }

    /// Picks the project's own space or this window in the shown join
    /// request, for native checks.
    #[doc(hidden)]
    pub fn choose_join_space(&mut self, own_space: bool, cx: &mut Context<Self>) {
        self.pairing.view.update(cx, |view, cx| {
            if let Some(request) = view.shown_join_id() {
                view.pick_space(request, own_space, cx);
            }
        });
    }

    /// The site sign-in request the prompt shows: the agent's workspace, the
    /// site and the project it reported.
    pub fn signin_request(&self, cx: &App) -> Option<(String, String, Option<String>)> {
        self.pairing(cx).shown_signin()
    }

    /// The login fill request the prompt shows: the agent's name, the site,
    /// the project it reported, the saved logins to pick from, and the scope
    /// an earlier approval already gives it.
    #[doc(hidden)]
    pub fn login_fill_request(&self, cx: &App) -> Option<LoginFillPrompt> {
        let (shown, fill) = self.pairing(cx).shown_fill()?;
        Some(LoginFillPrompt {
            agent: fill.name.clone(),
            site: shown.site.clone(),
            project: shown.project.clone(),
            usernames: fill.usernames.clone(),
            approved: fill.approved,
            field: fill.field,
        })
    }

    /// Picks one of the login fill request's saved logins as its buttons do,
    /// for native checks.
    #[doc(hidden)]
    pub fn pick_fill_login(&mut self, username: &str, cx: &mut Context<Self>) {
        self.pairing.view.update(cx, |view, cx| {
            if let Some(request) = view.shown_signin_id() {
                view.pick_login(request, username, cx);
            }
        });
    }

    /// Answers the shown site sign-in or login fill request with `scope`, or
    /// denies it with none, for native checks. A fill gets the login picked.
    #[doc(hidden)]
    pub fn answer_signin(&mut self, scope: Option<SigninScope>, cx: &mut Context<Self>) {
        let view = self.pairing(cx);
        let shown = view.shown_signin_id();
        let answer = shown.and_then(|request| view.answer_signin(request, scope));
        self.ask_pairing(answer, cx);
    }

    /// Opens Manage Approved Agents, for native checks.
    #[doc(hidden)]
    pub fn open_approved_agents(&mut self, cx: &mut Context<Self>) {
        self.manage_approved_agents(cx);
    }

    /// The site sign-in approvals Manage Approved Agents lists, once read.
    pub fn site_signins(&self, cx: &App) -> Option<Vec<SigninEntry>> {
        self.pairing(cx).site_signins().map(<[_]>::to_vec)
    }

    /// Revokes a site sign-in approval as the list's button does, for
    /// native checks.
    #[doc(hidden)]
    pub fn revoke_site_signin(&mut self, approval: &str, cx: &mut Context<Self>) {
        self.ask_pairing(Some(PairingAsk::RevokeSignin(approval.to_owned())), cx);
    }

    /// The persistent store of the person's profile, when this window uses
    /// it, for native checks.
    #[doc(hidden)]
    pub fn profile_store(&self) -> Option<StoreId> {
        self.page.host.as_ref()?.store_id()
    }

    /// The address the toolbar shows: the watched tab's, or the address
    /// field's current value, including unsubmitted edits.
    pub fn address_text(&self, cx: &App) -> SharedString {
        if self.personal_tab().is_some() {
            return self.personal.address.read(cx).value();
        }
        match self.watched_url() {
            Some(url) => url.to_owned().into(),
            None => self.address_ui.view.read(cx).text(cx),
        }
    }

    /// The load state the toolbar shows beside the address, if any. A
    /// streamed tab's is not known.
    pub fn load_state(&self) -> Option<&'static str> {
        let page = match &self.showing {
            Some(showing) => showing.page.as_ref(),
            None => self.own_page(),
        };
        let page = page.filter(|tab| tab.url != "about:blank")?;
        Some(match page {
            tab if tab.loading => "Loading",
            tab if load_error(tab).is_some() => "Failed",
            _ => "Loaded",
        })
    }

    /// Whether the address field currently has keyboard focus in the shell.
    pub fn address_has_focus(&self, window: &Window, cx: &App) -> bool {
        if self.personal_tab().is_some() {
            return self
                .personal
                .address
                .read(cx)
                .focus_handle(cx)
                .is_focused(window);
        }
        self.address_ui.view.read(cx).has_focus(window, cx)
    }

    #[cfg(test)]
    fn own_address_input(&self, cx: &App) -> Entity<InputState> {
        self.address_ui.view.read(cx).input().clone()
    }

    /// Whether this tab has a saved still in place of a live view.
    pub fn tab_is_asleep(&self, tab: &Tab) -> bool {
        self.page
            .host
            .as_ref()
            .is_some_and(|host| host.last_look(tab).is_some())
    }

    /// Where the agent cursor is shown over the page, if it is.
    pub fn agent_cursor(&self) -> Option<AgentCursorState> {
        self.page.host.as_ref()?.agent_cursor()
    }

    /// The settings the agent cursor draws with (`agent-cursor.json` as
    /// last read), once its overlay exists.
    pub fn agent_cursor_settings(&self) -> Option<clast_browser_cursor::Settings> {
        self.page.host.as_ref()?.agent_cursor_settings()
    }

    /// Whether the tab sidebar is collapsed to its rail.
    pub fn sidebar_is_collapsed(&self) -> bool {
        self.sidebar_collapsed
    }

    /// Whether the settings view is open in place of the tabs.
    pub fn settings_are_open(&self) -> bool {
        self.settings_open()
    }

    /// Release a tab's native view while retaining its service state.
    pub fn sleep_tab(
        &self,
        tab: &Tab,
    ) -> Option<impl Future<Output = clast_browser_view::Result<Vec<u8>>> + Send + 'static> {
        Some(self.page.host.as_ref()?.sleep(tab))
    }

    fn can_act(&self) -> bool {
        self.connected && !self.restarting
    }

    /// Drops everything tied to the connection; `None` while connecting
    /// again after a restart, which keeps the restart in progress until the
    /// window is ready or fails.
    fn disconnect(&mut self, error: Option<String>, window: &mut Window, cx: &mut Context<Self>) {
        self.recording.stop(cx);
        // A restart or a lost connection ends every share and its code.
        self.sharing = None;
        self.drop_share_notice(None);
        if error.is_some() {
            self.restarting = false;
            self.show_restart(Restart::Idle, cx);
        }
        self.connected = false;
        self.retry_workspace = None;
        self.sessions.waking = None;
        self.sessions
            .view
            .update(cx, |view, cx| view.disconnect(cx));
        // The next workspace reuses tab ids; an offer must not follow one.
        self.save_offer = None;
        self.own_pages_gone();
        self.fill_offers.clear();
        self.reset_address_edit(cx);
        self.workspace_token = None;
        self.page.unmount();
        self.page.host = None;
        // A later connection is a new workspace, whose tab ids name other
        // pages: inspection allowed here must not follow an id there.
        self.page.retain_inspectable(|_| false);
        let unsent = self.notes.view.read(cx).unsent_edit(cx);
        self.unfinished.lose_edit(unsent);
        self.notes = NotesPanel::new(cx);
        // The window keeps the last frame, and the panel lists its notes.
        self.notes.sync(&self.frame, &self.frame, cx);
        self.notes_visible = false;
        self.note_editors.clear();
        self.pairing.view.update(cx, |view, cx| view.disconnect(cx));
        self.agent_tabs = AgentTabs::default();
        self.workspace = None;
        self.workspace_made = None;
        // A restarted service gives their ids to other sessions.
        self.personal.workspaces.clear();
        self.disconnect_usage(window, cx);
        // The connection's end took the stream with it, and the sessions
        // list that offered a backstage tab. A server's tab goes on.
        if self.personal_tab().is_none() && self.watched_server().is_none() {
            self.keep_unfinished_note(cx);
            self.watching = None;
            self.watch_view.clear();
        }
        self.stop_showing();
        for tab in self.frame.tabs.tabs_mut() {
            tab.held_by_you = false;
        }
        self.error = error;
    }

    fn send(&mut self, action: impl Into<Command>, cx: &mut Context<Self>) -> bool {
        if !self.can_act() {
            return false;
        }
        let action = action.into();
        // An action on the window's page (choosing a tab, the address bar,
        // Back, Reload, the picker…) shows that page again first.
        if let Command::Browser(action) = &action
            && !matches!(action, Action::Wake(_) | Action::Tab(TabCommand::Close(_)))
        {
            self.stop_watching(cx);
        }
        if let Err(error) = self.actions.try_send(action) {
            self.error = Some(
                match error {
                    mpsc::error::TrySendError::Full(_) => {
                        "The browser is handling too many actions. Try again."
                    }
                    mpsc::error::TrySendError::Closed(_) => "The browser connection closed.",
                }
                .into(),
            );
            cx.notify();
            return false;
        }
        self.error = None;
        cx.notify();
        true
    }

    fn report_focus(&self, window: &Window, cx: &mut Context<Self>) {
        if self.connected
            && window.is_window_active()
            && let Err(mpsc::error::TrySendError::Full(command)) =
                self.actions.try_send(PairingCommand::Focused.into())
        {
            let actions = self.actions.clone();
            cx.spawn(async move |_, _| {
                let _ = actions.send(command).await;
            })
            .detach();
        }
    }

    fn submit_address(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.personal_tab().is_some() {
            return;
        }
        let Some(text) = self
            .address_ui
            .view
            .update(cx, |view, cx| view.submitted_text(window, cx))
        else {
            return;
        };
        if let Some(url) = self.selected_site(cx) {
            self.open_tile(&url, window, cx);
            return;
        }
        let destination = self.address_ui.view.update(cx, |view, cx| {
            view.destination(text, self.preferences.as_deref(), cx)
        });
        if !matches!(destination, Destination::Pick(_)) {
            self.address_ui.hide_suggestions();
            cx.notify();
        }
        match destination {
            Destination::Prefixed { prefix, text, chip } => {
                if !self.submit_prefixed_address(prefix, &text, window, cx) {
                    self.address_ui
                        .view
                        .update(cx, |view, cx| view.refused(chip, cx));
                }
            }
            Destination::Url { url, text } => self.submit_address_url(url, &text, window, cx),
            Destination::Invalid(error) => {
                self.error = Some(error);
                self.address_ui
                    .view
                    .update(cx, |view, cx| view.focus(false, window, cx));
            }
            Destination::Pick(suggestion) => self.act_on_suggestion(&suggestion, false, window, cx),
        }
    }

    /// Returns whether the text went where the prefix points.
    fn submit_prefixed_address(
        &mut self,
        prefix: Prefix,
        text: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        let text = text.trim();
        if let Prefix::Search(engine) = &prefix {
            if text.is_empty() {
                return false;
            }
            let url = search_url(&engine.url, text);
            if let Some(tab) = self.personal_tab().cloned() {
                return self.go_personal(tab, url, window, cx);
            }
            self.submit_address_url(url, text, window, cx);
            return true;
        }
        if prefix == Prefix::Settings {
            if let Some(hit) = crate::settings_search::find(text).first() {
                self.restore_address(window, cx);
                self.jump_to_setting(hit.entry, window, cx);
            } else if text.is_empty() {
                self.restore_address(window, cx);
                self.show_settings(window, cx);
            } else {
                self.error = Some("No matching settings.".into());
                cx.notify();
                return false;
            }
            return true;
        }
        let url = if text.is_empty() {
            None
        } else {
            match submission_url(text, &search_engine(self.preferences.as_deref())) {
                Ok(url) => Some(url),
                Err(error) => {
                    self.error = Some(error.to_string());
                    cx.notify();
                    return false;
                }
            }
        };
        if prefix == Prefix::Chromium {
            if !self.open_personal_url(url, cx) {
                return false;
            }
            self.restore_address(window, cx);
            self.focus.focus(window, cx);
            true
        } else if let Some(url) = url {
            self.open_webkit_url(url, window, cx)
        } else {
            self.open_webkit_tab(cx)
        }
    }

    fn open_webkit_url(
        &mut self,
        url: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        if self.home.as_ref().is_some_and(|home| home.opening)
            || !self.control(&Kind::Window, TabCommand::Open(Some(url)), window, cx)
        {
            return false;
        }
        if let Some(home) = &mut self.home {
            home.opening = true;
        } else {
            self.focus_page(window, cx);
        }
        true
    }

    fn submit_address_url(
        &mut self,
        url: String,
        value: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let go = if self.home_visible() {
            if self.home.as_ref().is_some_and(|home| home.opening) {
                return;
            }
            if personal::prefers_chromium(self.preferences.as_deref()) {
                self.open_personal_url(Some(url), cx);
                return;
            }
            if self.open_webkit_url(url, window, cx) {
                self.address_ui
                    .view
                    .update(cx, |view, _| view.submitted(value));
            }
            return;
        } else if let Some(tab) = self.frame.active() {
            TabCommand::Load(tab.tab.clone(), Load::Address(url))
        } else {
            return;
        };
        if self.control(&Kind::Window, go, window, cx) {
            self.address_ui
                .view
                .update(cx, |view, _| view.submitted(value));
            self.focus_page(window, cx);
        }
    }

    fn focus_address(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.personal_tab().is_some() {
            self.watch_view.blur();
            focus_chrome(window);
            self.personal.address.update(cx, |state, cx| {
                state.focus(window, cx);
                state.select_all(window, cx);
            });
            return;
        }
        if self.connected && (self.home.is_some() || self.frame.active().is_some()) {
            // The field is the window's own page's: that page shows again.
            self.stop_watching(cx);
            self.page_should_have_focus = false;
            self.focus_page_on_mount = false;
            focus_chrome(window);
            self.address_ui
                .view
                .update(cx, |view, cx| view.focus(true, window, cx));
        }
    }

    fn focus_page(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.focus_private_webkit() {
            self.focus.focus(window, cx);
            self.restore_personal_address(window, cx);
            return;
        }
        if self.personal_tab().is_some() {
            focus_chrome(window);
            let focus = self.page_keys.read(cx).focus.clone();
            focus.focus(window, cx);
            self.watch_view.focus_page();
            self.restore_personal_address(window, cx);
            return;
        }
        if self.connected && self.frame.active().is_some() {
            self.page_should_have_focus = true;
            self.focus.focus(window, cx);
            self.focus_page_on_mount = !self.page.has_focus(window) && !self.page.focus();
        }
    }

    /// Open or close WebKit's Web Inspector docked in the window. Where this
    /// macOS has none, let Safari's Web Inspector attach instead.
    fn inspect_page(&mut self, cx: &mut Context<Self>) {
        let Some(tab) = self.frame.active().map(|tab| tab.tab.clone()) else {
            return;
        };
        match self.page.toggle_inspector(&tab) {
            Ok(()) => self.notice = None,
            Err(ViewError::InspectorUnavailable) => return self.set_inspection(true, cx),
            Err(error) => self.inspection_failed(&error),
        }
        cx.notify();
    }

    fn toggle_inspection(&mut self, cx: &mut Context<Self>) {
        let enabled = self
            .frame
            .active()
            .is_some_and(|tab| self.page.is_inspectable(&tab.tab));
        self.set_inspection(!enabled, cx);
    }

    fn set_inspection(&mut self, enabled: bool, cx: &mut Context<Self>) {
        let Some(tab) = self.frame.active().map(|tab| tab.tab.clone()) else {
            return;
        };
        match self.page.set_inspectable(&tab, enabled) {
            Ok(()) => self.notice = enabled.then(|| INSPECT_HINT.into()),
            Err(error) => self.inspection_failed(&error),
        }
        self.sync_menus(cx);
        cx.notify();
    }

    fn inspection_failed(&mut self, error: &ViewError) {
        self.notice = None;
        self.error = Some(match error {
            ViewError::InspectorUnavailable => "This version of macOS cannot inspect pages.".into(),
            error => error.to_string(),
        });
    }

    /// AppKit menus hold their checked state, so rebuild them when the
    /// active tab's inspection setting changes.
    fn sync_menus(&mut self, cx: &App) {
        let inspectable = self
            .frame
            .active()
            .is_some_and(|tab| self.page.is_inspectable(&tab.tab));
        if inspectable != self.menus_show_inspectable {
            self.menus_show_inspectable = inspectable;
            install_menus(cx, inspectable);
        }
    }

    fn paired_tab_opened(
        &mut self,
        tab: Tab,
        grant: String,
        name: &str,
        window: &Window,
        cx: &mut Context<Self>,
    ) {
        let Some(workspace) = self.workspace.clone() else {
            return;
        };
        let native = chrome_view(window).and_then(|view| view.window());
        let visibility = native
            .as_deref()
            .map_or(WindowVisibility::Unavailable, window_visibility);
        let setting = AgentOpen::read(self.preferences.as_deref());
        let Some(first) = self.agent_tabs.opened(grant, setting, visibility) else {
            return;
        };
        if first == FirstTab::Quiet {
            return;
        }

        let workspace = (workspace, self.workspace_made);
        menu_bar::post_alert(cx, Alert::visible_tab(workspace, tab.0.clone(), name));
        if first == FirstTab::Notify || self.personal_tab().is_some() {
            return;
        }
        let show = first == FirstTab::ShowAndSelect;
        if let Err(mpsc::error::TrySendError::Full(command)) = self
            .actions
            .try_send(Command::SelectOpenedTab { tab, show })
        {
            let actions = self.actions.clone();
            cx.spawn(async move |_, _| {
                let _ = actions.send(command).await;
            })
            .detach();
        }
    }

    fn update(&mut self, update: Update, window: &mut Window, cx: &mut Context<Self>) {
        let ready = matches!(&update, Update::Ready(..));
        let selected_from_chrome = matches!(&update, Update::Selected(_));
        let selected_by_agent = matches!(
            &update,
            Update::SelectedByAgent(_) | Update::OpenedByAgent { .. }
        );
        let show = matches!(&update, Update::OpenedByAgent { show: true, .. });
        // Opening the first tab or closing the active one can change the
        // selection behind Home. Only an explicit selection or a completed
        // navigation should replace the person's draft.
        let keep_home = self.home_visible()
            && matches!(
                &update,
                Update::Changed(_) | Update::OpenedByAgent { show: false, .. }
            );
        if selected_from_chrome || selected_by_agent {
            self.wake_on_selection = true;
        }
        let frame = match update {
            Update::Personal(reply) => return self.personal_reply(reply, window, cx),
            Update::SearchLink(tab, link) => return self.personal_search_link(&tab, &link, cx),
            Update::Ready(frame, host, token, workspace) => {
                self.connected = true;
                if std::mem::take(&mut self.offers_connect) {
                    self.error = None;
                }
                self.report_focus(window, cx);
                if let Some(host) = host {
                    self.page.attach(host);
                }
                self.workspace_token = token;
                (self.workspace, self.workspace_made) = match workspace {
                    Some((id, made)) => (Some(id), made),
                    None => (None, None),
                };
                self.refresh_sessions();
                self.reconnected(cx);
                // A History view opened while connecting or restarting could
                // not read yet; `reconnected` ends the restart first.
                self.refresh_history(cx);
                frame
            }
            Update::Changed(frame) | Update::Selected(frame) | Update::SelectedByAgent(frame) => {
                frame
            }
            Update::OpenedByAgent { frame, .. } => {
                // The person may have come to the window while the selection
                // went round the session task: keep their tab and leave them
                // the notification.
                let native = chrome_view(window).and_then(|view| view.window());
                let in_use = native.as_deref().is_none_or(|native| {
                    window_visibility(native) == WindowVisibility::Unavailable
                });
                if (in_use || self.personal_tab().is_some() || (!show && self.home_visible()))
                    && let Some(previous) = self.frame.active().map(|tab| tab.tab.clone())
                {
                    self.wake_on_selection = false;
                    self.send(Command::KeepSelection(previous), cx);
                    return;
                }
                // Settings and History cover the page the agent's tab needs.
                self.settings = None;
                self.history = None;
                self.stop_watching(cx);
                frame
            }
            Update::PairedTabOpened { tab, grant, name } => {
                self.paired_tab_opened(tab, grant, &name, window, cx);
                return;
            }
            Update::Pairing(update) => {
                let requested = match &update {
                    PairingUpdate::Requested { request, .. } => Some(*request),
                    _ => None,
                };
                // The person may have revoked the tab's agent in the list.
                if let PairingUpdate::Grants(grants) = &update
                    && let Some(tab) = &self.share_notice_tab
                    && !crate::shares_tab(grants, tab)
                {
                    self.share_ended();
                }
                let view = self.pairing.view.clone();
                if let Some(error) = view.update(cx, |view, cx| view.update(update, cx)) {
                    self.error = Some(error);
                }
                self.sync_joins(requested, window, cx);
                cx.notify();
                return;
            }
            Update::Finished(frame, error) => {
                if error.is_some() {
                    if let Some(home) = &mut self.home {
                        home.opening = false;
                    }
                    self.error = error;
                }
                frame
            }
            Update::NoteAddFinished(tab, frame, error) => {
                if let Some(editor) = self.note_editors.get_mut(&tab.0) {
                    editor.settle(false);
                }
                if error.is_some() {
                    self.error = error;
                }
                frame
            }
            Update::NoteEditFinished(frame, error) => {
                self.notes
                    .view
                    .update(cx, |view, cx| view.finish_edit(error, cx));
                frame
            }
            Update::NoteGroupFinished(frame, error) => {
                self.notes
                    .view
                    .update(cx, |view, cx| view.finish_group(error, cx));
                frame
            }
            Update::ViewChanged(tab) => {
                if tab
                    .as_ref()
                    .is_none_or(|tab| self.frame.active().is_some_and(|active| active.tab == *tab))
                {
                    self.focus_page_on_mount |= self.page_should_have_focus;
                    self.wake_selected_tab(cx);
                }
                cx.notify();
                return;
            }
            Update::SignedIn(tab, sign_in) => {
                self.offer_to_save(tab, &sign_in);
                cx.notify();
                return;
            }
            Update::LoginForm(tab, form) => {
                self.note_login_form(&tab, &form, cx);
                self.offer_to_fill(tab, &form);
                cx.notify();
                return;
            }
            Update::File(event, answers) => {
                let answers = personal::Answers::Page(answers);
                self.page_file(Kind::Window, event, answers, window, cx);
                return;
            }
            Update::AgentFile(session, event, task) => {
                let answers = personal::Answers::Session(task);
                self.page_file(Kind::Agent(session), event, answers, window, cx);
                return;
            }
            Update::Sessions(list) => {
                self.set_sessions(list, cx);
                return;
            }
            Update::SessionChange(change, error) => {
                self.session_changed(&change, error, cx);
                return;
            }
            Update::Usage(reading) => {
                if self.connected {
                    self.record_usage(reading, cx);
                }
                return;
            }
            Update::Stats(stats) => {
                // A read that finished as its connection ended belongs to
                // no connection now.
                if !self.connected {
                    return;
                }
                self.show_stats(stats, cx);
                return;
            }
            Update::History(entries) => {
                self.set_history(entries, cx);
                return;
            }
            Update::ShareReady(sharing) => {
                self.sharing = Some(sharing);
                self.watch_note_agents();
                return;
            }
            Update::Share(conn, reply) => return self.share_reply(conn, reply, window, cx),
            Update::Settings(running) => {
                self.show_running_settings(running, window, cx);
                return;
            }
            Update::WorkspaceRejected(message, retry) => {
                self.retry_workspace = retry;
                self.error = Some(message.into());
                cx.notify();
                return;
            }
            Update::RestartRefused(message) => {
                self.restart_refused(message, cx);
                cx.notify();
                return;
            }
            Update::Restarting => {
                self.close_viewer(window, cx);
                self.disconnect(None, window, cx);
                self.sync_joins(None, window, cx);
                cx.notify();
                return;
            }
            Update::Disconnected(error) => {
                self.offers_connect = !self.actions.is_closed();
                if self.connected || self.restarting {
                    self.close_viewer(window, cx);
                    self.disconnect(Some(error), window, cx);
                    self.sync_joins(None, window, cx);
                } else {
                    // Another try failed. What the person does meanwhile, such
                    // as help on a server, goes on.
                    let away = "Not connected to the browser service";
                    self.error = Some(format!("{away}: {error}"));
                }
                cx.notify();
                return;
            }
            Update::WatchNotes(slot, update) => {
                return self.watched_notes_update(&slot, update, cx);
            }
            Update::Watch(slot, update) => {
                // Keys go to the driven page, through the window's input
                // method ([`PageKeys`]): no field of the window looks
                // focused meanwhile.
                // A click answered after the person moved on to another
                // field leaves the focus where they put it.
                let landed = matches!(
                    update,
                    WatchUpdate::Driving | WatchUpdate::Clicked | WatchUpdate::Dialog(..)
                );
                if landed
                    && self.viewer.is_none()
                    && self.watch_view.page_has_keys()
                    && self
                        .watching
                        .as_ref()
                        .is_some_and(|watch| Arc::ptr_eq(&watch.slot, &slot))
                {
                    focus_chrome(window);
                    let focus = self.page_keys.read(cx).focus.clone();
                    focus.focus(window, cx);
                    self.watch_view.keys_given();
                    self.restore_personal_address(window, cx);
                }
                if self.watch_update(&slot, update, cx) {
                    cx.notify();
                }
                return;
            }
        };
        let selected =
            self.frame.active().map(|tab| &tab.tab) != frame.active().map(|tab| &tab.tab);
        // Explicit WebKit actions already leave Chromium in send(). A
        // background selection change must not take the person's keyboard.
        let personal = self.personal_tab().is_some();
        // Nor does a new connection end the watch of a server's tab.
        let keep_server = ready && self.watched_server().is_some();
        if selected && !personal && !keep_home && !keep_server {
            self.reset_address_edit(cx);
            self.stop_watching(cx);
        }
        let url_changed =
            self.frame.active().map(|tab| &tab.url) != frame.active().map(|tab| &tab.url);
        // OpenUrl selects a blank WebKit tab before its first URL arrives.
        // A submitted destination should take focus even on that first frame.
        let submitted_from_home = self.home.as_ref().is_some_and(|home| home.opening);
        let leaving_home = !keep_home
            && (selected || selected_from_chrome || selected_by_agent)
            && self.home.take().is_some();
        if leaving_home || (self.home.is_none() && (selected || url_changed)) {
            self.sync_address(frame.active(), selected || leaving_home, window, cx);
        }
        if selected
            && !personal
            && let Some(active) = frame.active()
            && let Some(index) = frame.tabs().iter().position(|tab| tab.tab == active.tab)
        {
            self.sidebar.scroll_to_tab(index, cx);
        }
        if selected {
            self.recording.stop_local(cx);
        }
        if selected && !personal {
            self.close_viewer(window, cx);
        }
        self.note_editors
            .retain(|id, _| frame.notes().annotations.contains_key(id));
        let (drafted, lost) = self.notes.sync(&self.frame, &frame, cx);
        self.notes_visible |= drafted;
        self.unfinished.lose_edit(lost);
        self.watch_note_agents();
        let before: Vec<Tab> = self
            .frame
            .tabs()
            .iter()
            .map(|tab| tab.tab.clone())
            .collect();
        if let Some(tab) = self.share_notice_tab.clone() {
            let agent = |frame: &Frame| {
                let row = frame.tabs().iter().find(|row| row.tab == tab);
                row.is_some_and(|row| row.agent.is_some())
            };
            if agent(&self.frame) && !agent(&frame) {
                self.share_ended();
            }
        }
        self.frame = frame;
        self.sync_share_notice();
        self.look_for_search_links(cx);
        if (ready || selected)
            && !personal
            && !keep_home
            && self.frame.active().is_none()
            && self.frame.browser_exit_message().is_none()
        {
            self.start_home(None, cx);
            if self.home_visible() {
                self.focus_address(window, cx);
            }
        }
        self.drop_save_offer_of_closed_tab();
        self.drop_fill_offers_of_closed_tabs(&before);
        // Closing a tab revokes its code: the paste notice goes with it.
        if let Some(tab) = self.share_notice_tab.clone()
            && !self.frame.tabs().iter().any(|row| row.tab == tab)
        {
            self.drop_share_notice(Some(&tab));
        }
        if !selected {
            self.refresh_address_suggestions(window, cx);
        }
        let tabs = self.frame.tabs();
        self.page
            .retain_inspectable(|tab| tabs.iter().any(|live| live.tab == *tab));
        self.sync_menus(cx);
        if selected {
            self.notice = None;
            self.watch_note_agents();
            self.wake_on_selection = self.frame.active().is_some();
            self.page.unmount();
            match self.frame.active() {
                // The person keeps the focus they had, in this window or not.
                _ if personal || keep_home || keep_server => {}
                Some(_) if selected_by_agent => {}
                Some(_) if submitted_from_home || self.page_should_have_focus => {
                    self.focus_page(window, cx);
                }
                Some(tab) if tab.url == "about:blank" => self.focus_address(window, cx),
                Some(_) if selected_from_chrome => {
                    focus_chrome(window);
                    self.focus.focus(window, cx);
                }
                Some(_) => self.focus_page(window, cx),
                None if self.home.is_some() => {}
                None => {
                    self.page_should_have_focus = false;
                    self.focus_page_on_mount = false;
                    focus_chrome(window);
                    self.focus.focus(window, cx);
                }
            }
        }
        self.wake_selected_tab(cx);
        if ready {
            self.started();
        }
        if show
            && let Some(native) = chrome_view(window).and_then(|view| view.window())
            && window_visibility(&native) == WindowVisibility::Hidden
        {
            // A window opened out of sight kept the app in the menu bar.
            cx.set_activation_policy(ActivationPolicy::Regular);
            show_inactive(&native);
        }
        cx.notify();
    }

    fn wake_selected_tab(&mut self, cx: &mut Context<Self>) {
        if self.wake_on_selection
            && let Some(tab) = self.frame.active().map(|tab| tab.tab.clone())
            && self.tab_is_asleep(&tab)
        {
            if !self.frame.shows_new_tab() {
                self.page.present_still(&tab);
            }
            if self.send(Action::Wake(tab), cx) {
                self.wake_on_selection = false;
            }
        }
    }

    fn layout_page(
        &mut self,
        window: &mut Window,
        bounds: Bounds<gpui::Pixels>,
        cx: &mut Context<Self>,
    ) {
        let viewing = self.viewer.is_some();
        if !self
            .guest
            .layout(window, bounds, self.showing.as_mut().filter(|_| !viewing))
        {
            self.stop_showing();
            self.error =
                Some("Could not watch the tab: AppKit input monitoring is unavailable.".into());
            cx.notify();
        }
        let active = self.frame.active().map(|tab| &tab.tab);
        let watching = self.watching.is_some() || self.showing.is_some();
        let covered = self.home.is_some()
            || self.frame.shows_new_tab()
            || self.settings_open()
            || self.history_open()
            || watching;
        let frame = self.shown_frame().filter(|_| !viewing).cloned();
        let drive = self.watch_drive().cloned();
        let driving = self.driving();
        let personal = self.watching.as_ref().is_some_and(|w| w.personal);
        let pointer = self.picker_pointer(window).filter(|_| !viewing);
        // A docked editor takes a strip of the page it is on.
        let annotated = if covered && self.watched_notes().is_none() {
            bounds
        } else {
            self.annotation_page(bounds)
        };
        self.watch_view
            .tell_view(window, bounds, drive.as_ref().filter(|_| personal));
        self.watch_view.layout(
            window,
            annotated,
            frame.as_ref(),
            drive.as_ref(),
            driving,
            pointer,
        );
        self.layout_private_webkit(window, bounds, viewing);
        self.page_keys.update(cx, |keys, _| {
            keys.set_drive(drive.filter(|_| frame.is_some()))
        });
        let covered = covered || viewing;
        let page_bounds = if covered { bounds } else { annotated };
        if let Err(error) = self.page.layout(window, page_bounds, active, covered) {
            self.inspection_failed(&error);
            cx.notify();
        }
        let shown = !covered || (frame.is_some() && self.watched_notes().is_some());
        self.layout_annotation(window, bounds, !shown, cx);
        self.refocus_reply(window, cx);
        // A woken tab may fall back to Safari inspection. This rebuilds the
        // menus only when the checkmark changes.
        self.sync_menus(cx);
        if !viewing && self.page.is_mounted() {
            self.wake_on_selection = false;
            // WebKit can accept first responder for the initial blank view
            // before the destination document can receive keyboard input.
            if self.focus_page_on_mount
                && !covered
                && self
                    .frame
                    .active()
                    .is_some_and(|tab| tab.url != "about:blank")
                && (self.page.has_focus(window) || self.page.focus())
            {
                self.focus_page_on_mount = false;
            }
        }
    }

    fn sync_address(
        &mut self,
        active: Option<&TabRow>,
        selected: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let address = active
            .filter(|tab| tab.url != "about:blank")
            .map_or("", |tab| &tab.url);
        if self.address_ui.view.update(cx, |view, cx| {
            view.sync(address, selected, chrome_has_focus(window), window, cx)
        }) {
            self.address_ui.hide_suggestions();
        }
    }

    /// Puts the active tab's address back after text that did not go to it.
    fn restore_address(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let active = self.frame.active().filter(|_| self.home.is_none()).cloned();
        self.sync_address(active.as_ref(), true, window, cx);
    }

    /// Back, Forward, and Reload or Stop, for the tab the toolbar is about.
    /// What its engine cannot do has no button.
    fn navigation_buttons(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Vec<Stateful<Div>> {
        let target = match self.personal_tab() {
            Some(tab) => Some((Kind::Personal, tab.clone())),
            None => (self.frame.active()).map(|page| (Kind::Window, page.tab.clone())),
        };
        let [back, forward] = self.page_history();
        let shown = self.personal_tab().is_some() || self.own_page().is_some();
        let loading = self.page_row().is_some_and(|row| row.loading);
        let mut buttons = Vec::new();
        for travel in Travel::all(loading) {
            // Without a load, the button stops the one that runs.
            let (available, load) = match travel {
                Travel::Back => (back, Some(Load::Back)),
                Travel::Forward => (forward, Some(Load::Forward)),
                Travel::Reload => (shown, Some(Load::Reload)),
                Travel::Stop => (shown, None),
            };
            let press = target.clone().map(|(kind, tab)| match load {
                Some(load) => (kind, TabCommand::Load(tab, load)),
                None => (kind, TabCommand::Stop(tab)),
            });
            let can = press.as_ref().is_none_or(|(kind, command)| {
                let tabs = self.tabs_of(kind, command.tab(), window, cx);
                command.missing(|need| tabs.supports(need)).is_none()
            });
            if can {
                buttons.push(self.navigation_button(travel, available, press, cx));
            }
        }
        buttons
    }

    fn navigation_button(
        &self,
        travel: Travel,
        available: bool,
        press: Option<(Kind, TabCommand)>,
        cx: &mut Context<Self>,
    ) -> Stateful<Div> {
        let label = travel.label();
        let button = travel
            .button(label, available && self.can_act())
            .on_click(
                cx.listener(move |shell, click: &gpui::ClickEvent, window, cx| {
                    shell.restore_page_after_click(click, window, cx);
                    let Some((kind, command)) = &press else {
                        return;
                    };
                    if *kind == Kind::Window || shell.personal_tab() == command.tab() {
                        shell.control(kind, command.clone(), window, cx);
                    }
                }),
            );
        hinted(
            SharedString::from(format!("{label}-hint")),
            label,
            Place::Toolbar,
            button,
        )
        .debug_selector(|| format!("toolbar-{label}"))
    }

    fn address_field(&self, cx: &mut Context<Self>) -> AnyElement {
        let active = self.own_page();
        let watched = self.watched_url();
        let url = self
            .personal_tab()
            .and_then(|tab| self.personal.page(tab))
            .and_then(|page| page.row.as_ref().map(|row| row.url.as_str()))
            .or(watched)
            .or_else(|| active.map(|tab| tab.url.as_str()))
            .unwrap_or_default();
        if self.personal_tab().is_some() {
            return address_input(&self.personal.address, url).into_any_element();
        }
        let facts = AddressFacts {
            url: url.to_owned().into(),
            watched: watched.is_some(),
            load_state: self.load_state(),
            has_room: self.toolbar_has_room(),
            enabled: self.connected && (active.is_some() || self.home.is_some()),
        };
        self.address_ui.view.update(cx, |view, _| view.show(facts));
        self.address_ui.view.clone().into_any_element()
    }

    fn new_tab_page(&self, cx: &mut Context<Self>) -> impl IntoElement + use<> {
        let panel = div()
            .id("new-tab-dev-servers")
            .size_full()
            .overflow_y_scroll()
            .flex()
            .flex_col()
            .gap_4()
            .p_5()
            .child(
                div().flex().items_center().gap_2().child("WebKit").child(
                    Button::new("new-tab-chromium")
                        .small()
                        .label(if self.personal.opening {
                            "Starting Chromium…"
                        } else {
                            "New Chromium tab · Personal profile"
                        })
                        .disabled(!self.can_act() || self.personal.opening)
                        .on_click(cx.listener(|shell, _, _, cx| shell.open_personal(cx))),
                ),
            )
            .child(div().text_lg().child("Local dev servers"));
        let projects = match self.frame.dev_servers() {
            DevServers::Loading => return panel.child("Looking for local dev servers…"),
            DevServers::Unavailable => return panel.child("Local dev servers are unavailable."),
            DevServers::Available(projects) if projects.is_empty() => {
                return panel.child("No local dev servers found.");
            }
            DevServers::Available(projects) => projects,
        };
        panel.children(projects.iter().enumerate().map(|(group, project)| {
            div()
                .flex()
                .flex_col()
                .gap_2()
                .child(
                    project
                        .project
                        .clone()
                        .unwrap_or_else(|| "Other ports".into()),
                )
                .children(project.servers.iter().enumerate().map(|(row, entry)| {
                    let url = entry.url.clone();
                    div()
                        .flex()
                        .flex_wrap()
                        .items_center()
                        .gap_2()
                        .child(
                            Button::new(format!("dev-server-{group}-{row}"))
                                .small()
                                .label(entry.label.clone())
                                .tooltip(entry.url.clone())
                                .disabled(!self.can_act())
                                .on_click(cx.listener(move |shell, _, window, cx| {
                                    if let Some(action) = shell.frame.dev_server_action(&url)
                                        && shell.send(action, cx)
                                    {
                                        shell.focus_page(window, cx);
                                    }
                                })),
                        )
                        .child(if entry.up { "Up" } else { "Down" })
                        .when_some(entry.reported_worktree.clone(), |row, path| {
                            row.child(
                                div()
                                    .min_w_0()
                                    .truncate()
                                    .child(format!("Reported worktree: {path}")),
                            )
                        })
                }))
        }))
    }

    fn restore_page_after_click(
        &mut self,
        click: &gpui::ClickEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if click.mouse_position().is_some()
            && std::mem::take(&mut self.page_had_focus_on_mouse_down)
        {
            self.focus_page(window, cx);
        }
    }

    /// The connection waits for it while the workspace is another window's.
    fn fresh_workspace_button(&self, cx: &mut Context<Self>) -> Option<impl IntoElement + use<>> {
        self.retry_workspace.as_ref()?;
        let button = Button::new("open-fresh-workspace")
            .small()
            .label("Open Fresh Hosted Workspace")
            .on_click(cx.listener(|shell, _, _, cx| shell.open_fresh_workspace(cx)));
        Some(
            div()
                .flex_shrink_0()
                .debug_selector(|| "open-fresh-workspace".to_owned())
                .child(button),
        )
    }

    fn connect_button(&self, cx: &mut Context<Self>) -> Option<impl IntoElement + use<>> {
        let button = Button::new("connect-now")
            .small()
            .label("Try again")
            .on_click(cx.listener(|shell, _, _, cx| shell.connect_now(cx)));
        self.offers_connect.then(|| {
            div()
                .flex_shrink_0()
                .debug_selector(|| "connect-now".to_owned())
                .child(button)
        })
    }

    fn connect_now(&mut self, cx: &mut Context<Self>) {
        self.offers_connect = false;
        self.error = self
            .actions
            .try_send(Command::Connect)
            .err()
            .map(|_| "The browser connection closed.".into());
        cx.notify();
    }

    fn open_fresh_workspace(&mut self, cx: &mut Context<Self>) {
        if let Some(retry) = self.retry_workspace.take() {
            self.error = retry
                .send(())
                .err()
                .map(|()| "The browser connection closed.".into());
            cx.notify();
        }
    }
}

async fn connect_workspace(
    mut endpoint: Endpoint,
    runtime: &tokio::runtime::Handle,
    updates: &mpsc::Sender<Update>,
) -> Result<Option<(Endpoint, Option<String>, AppKitHost)>, String> {
    let probe = endpoint.clone();
    runtime
        .spawn(async move { ensure_service(&probe, daemon_next_to_shell).await })
        .await
        .map_err(|error| error.to_string())?
        .map_err(|error| error.to_string())?;
    loop {
        let resolve = endpoint.clone();
        let tokens = runtime
            .spawn(async move { resolve.hosted_workspace().await })
            .await
            .map_err(|error| error.to_string())?
            .map_err(|error| error.to_string())?;
        let mtm = MainThreadMarker::new().expect("AppKit startup runs on the main thread");
        // The person's windows share the profile's store (#94).
        let probe = endpoint.clone();
        let store = runtime
            .spawn(async move { profile::store(&probe).await })
            .await
            .map_err(|error| error.to_string())?;
        // Only a window on the profile fills saved logins for agents.
        let saved = store
            .filter(profile::is_profile_store)
            .map(|_| Arc::new(passwords::FillableLogins) as Arc<dyn SavedLogins>);
        let result = runtime
            .spawn(AppKitHost::connect_with_logins(
                mtm,
                &endpoint.socket,
                &tokens.host_token,
                endpoint.state_dir.as_deref(),
                store,
                saved,
            ))
            .await
            .map_err(|error| error.to_string())?;
        let message = match result {
            Ok(host) => {
                endpoint.host_token = Some(tokens.host_token);
                endpoint.token.clone_from(&tokens.token);
                return Ok(Some((endpoint, tokens.token, host)));
            }
            Err(ViewError::Service(Error::Service(error)))
                if error.code == ErrorCode::HostTaken =>
            {
                "Another Clast Browser window is using this workspace."
            }
            Err(ViewError::Service(Error::Service(error)))
                if error.code == ErrorCode::Forbidden =>
            {
                "This token is not a hosted workspace's host token."
            }
            Err(error) => return Err(error.to_string()),
        };
        let (retry, requested) = oneshot::channel();
        let update =
            Update::WorkspaceRejected(message, endpoint.state_dir.is_some().then_some(retry));
        if updates.send(update).await.is_err() || requested.await.is_err() {
            return Ok(None);
        }
        endpoint.token = None;
        endpoint.host_token = None;
    }
}

fn copy_token(board: &NSPasteboard, token: &str) {
    let item = NSPasteboardItem::new();
    let empty = NSData::new();
    // SAFETY: AppKit's string pasteboard type is a process-lifetime constant.
    let string_type = unsafe { NSPasteboardTypeString };
    item.setString_forType(&NSString::from_str(token), string_type);
    for kind in [
        "org.nspasteboard.ConcealedType",
        "org.nspasteboard.TransientType",
    ] {
        item.setData_forType(&empty, &NSString::from_str(kind));
    }
    board.clearContents();
    board.writeObjects(&NSArray::from_slice(&[ProtocolObject::from_ref(&*item)]));
}

fn install_menus(cx: &App, inspectable: bool) {
    // AppKit needs menu equivalents when WebKit owns the first responder.
    cx.set_menus([
        Menu::new("Clast Browser").items([
            MenuItem::action("Settings…", OpenSettings),
            MenuItem::separator(),
            MenuItem::action("Quit Clast Browser", Quit),
        ]),
        Menu::new("File").items([
            MenuItem::action("New Tab", NewTab),
            MenuItem::action("New WebKit Tab", NewWebKitTab),
            MenuItem::action("New Chromium Tab", NewChromiumTab),
            MenuItem::action("Open in Other Engine…", OpenInOtherEngine),
            MenuItem::action("Close Tab", CloseTab),
            MenuItem::action("Import This Site's Sign-in from Chrome", ImportSiteSignIn),
            MenuItem::separator(),
            MenuItem::action("Manage Approved Agents", ManageApprovedAgents),
            MenuItem::action("Copy Workspace Token", CopyWorkspaceToken),
        ]),
        Menu::new("History").items([MenuItem::action("Show History", ToggleHistory)]),
        Menu::new("Edit").items([
            MenuItem::os_action("Undo", Undo, OsAction::Undo),
            MenuItem::os_action("Redo", Redo, OsAction::Redo),
            MenuItem::separator(),
            MenuItem::os_action("Cut", Cut, OsAction::Cut),
            MenuItem::os_action("Copy", Copy, OsAction::Copy),
            MenuItem::os_action("Paste", Paste, OsAction::Paste),
            MenuItem::os_action("Select All", SelectAll, OsAction::SelectAll),
        ]),
        Menu::new("View").items([
            MenuItem::action("Focus Address Bar", FocusAddress),
            MenuItem::action("Focus Page", FocusPage),
            MenuItem::action("Toggle Sidebar", ToggleSidebar),
            MenuItem::separator(),
            MenuItem::action("Larger Interface", LargerInterface),
            MenuItem::action("Smaller Interface", SmallerInterface),
            MenuItem::action("Default Interface Size", DefaultInterface),
            MenuItem::separator(),
            MenuItem::action("Resource Usage", ToggleUsage),
            MenuItem::action("Pick Again for Reply", PickAgain),
            MenuItem::separator(),
            MenuItem::action("Developer Tools", InspectPage),
            MenuItem::action("Allow Safari Inspection", ToggleInspection).checked(inspectable),
        ]),
    ]);
    connect_undo_menu();
}

fn connect_undo_menu() {
    let mtm = MainThreadMarker::new().expect("AppKit menus run on the main thread");
    let edit = NSApplication::sharedApplication(mtm)
        .mainMenu()
        .and_then(|menu| menu.itemWithTitle(&NSString::from_str("Edit")))
        .and_then(|item| item.submenu())
        .expect("shell Edit menu");
    // GPUI maps its Undo and Redo OS actions to its own menu dispatcher.
    // WebKit exposes these actions through AppKit's responder chain.
    for (title, selector) in [("Undo", sel!(undo:)), ("Redo", sel!(redo:))] {
        let item = edit.itemWithTitle(&NSString::from_str(title)).expect(title);
        // SAFETY: A nil target asks AppKit to resolve the standard action.
        unsafe {
            item.setTarget(None);
            item.setAction(Some(selector));
        }
    }
}

impl Render for Shell {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        self.viewport = Some(window.viewport_size());
        let notes_panel = self.prepare_notes_panel(window, cx);
        if self.home_visible() {
            self.sync_home(cx);
        }
        if self.lights_size != theme::interface_size() {
            self.lights_size = theme::interface_size();
            let center = theme::ui(toolbar::HEIGHT / 2.);
            window.set_traffic_light_position(point(px(14.), center - px(7.)));
        }
        let navigation = self.navigation_buttons(window, cx);
        // The inspector and a load error are the own page's.
        let active = self.own_page();
        let chromium = self.personal_tab();
        let error = self
            .error
            .clone()
            .or_else(|| active.and_then(load_error).cloned());
        let theme = cx.theme().clone();
        let shell = cx.entity().downgrade();
        let page_keys = self.watching.is_some().then(|| self.page_keys.clone());
        // In the focus tree, so the watched page's text input sees its blur.
        let page_keys_focus = self.page_keys.read(cx).focus.clone();
        div()
            .size_full()
            .flex()
            .bg(theme.background)
            .text_color(theme.foreground)
            .text_size(theme::ui(theme::TEXT_SM))
            .track_focus(&self.focus)
            // Modal input must not dispatch shell shortcuts or reset focus
            // to the page when a viewer control receives a mouse press.
            .when(self.viewer.is_none(), |root| {
                root.key_context("BrowserShell")
                    // Settings and History draw neither, so the keys stay.
                    .when(!self.settings_open() && !self.history_open(), |frame| {
                        frame
                            .on_action(cx.listener(|shell, _: &FocusAddress, window, cx| {
                                shell.focus_address(window, cx)
                            }))
                            .on_action(cx.listener(|shell, _: &FocusPage, window, cx| {
                                shell.focus_page(window, cx)
                            }))
                    })
                    // Without a known agents' token (only CLAST_BROWSER_HOST_TOKEN
                    // was set) the item has no handler, so the menu shows it disabled.
                    .when(
                        chromium.is_none() && self.workspace_token.is_some(),
                        |frame| {
                            frame.on_action(cx.listener(|shell, _: &CopyWorkspaceToken, _, _| {
                                if let Some(token) = &shell.workspace_token {
                                    copy_token(&NSPasteboard::generalPasteboard(), token);
                                }
                            }))
                        },
                    )
                    .when(self.connected, |frame| {
                        frame.on_action(cx.listener(|shell, _: &ManageApprovedAgents, _, cx| {
                            shell.manage_approved_agents(cx);
                        }))
                    })
                    .capture_any_mouse_down(cx.listener(|shell, _, window, cx| {
                        // Native page clicks are delivered directly to WebKit. A
                        // click in GPUI chrome returns native input to GPUI.
                        shell.remember_keys(window, cx);
                        shell.page_had_focus_on_mouse_down = shell.page_should_have_focus;
                        shell.page_should_have_focus = false;
                        shell.focus_page_on_mount = false;
                        focus_chrome(window);
                        shell.focus.focus(window, cx);
                    }))
                    .on_action(cx.listener(|shell, _: &NewTab, window, cx| {
                        shell.show_home(window, cx);
                    }))
                    .on_action(cx.listener(|shell, _: &NewWebKitTab, _, cx| {
                        shell.open_webkit_tab(cx);
                    }))
                    .on_action(
                        cx.listener(|shell, _: &NewChromiumTab, _, cx| shell.open_personal(cx)),
                    )
                    .on_action(cx.listener(|shell, _: &OpenInOtherEngine, window, cx| {
                        shell.confirm_other_engine(window, cx);
                    }))
                    .on_action(
                        cx.listener(|shell, _: &CloseTab, window, cx| {
                            shell.close_shown(window, cx)
                        }),
                    )
                    .when(chromium.is_none(), |frame| {
                        frame.on_action(cx.listener(|shell, _: &ImportSiteSignIn, _, cx| {
                            shell.import_site_sign_in(cx);
                        }))
                    })
                    // Without a handler, AppKit shows the inspection menu items disabled.
                    .when(self.connected && active.is_some(), |frame| {
                        frame
                            .on_action(
                                cx.listener(|shell, _: &InspectPage, _, cx| shell.inspect_page(cx)),
                            )
                            .on_action(cx.listener(|shell, _: &ToggleInspection, _, cx| {
                                shell.toggle_inspection(cx)
                            }))
                    })
                    .when(self.is_replying(cx), |frame| {
                        frame.on_action(cx.listener(|shell, _: &PickAgain, _, cx| {
                            shell.pick_again(cx);
                        }))
                    })
                    .on_action(
                        cx.listener(|shell, _: &ToggleSidebar, _, cx| shell.toggle_sidebar(cx)),
                    )
                    .on_action(cx.listener(|shell, _: &LargerInterface, _, cx| {
                        shell.step_interface_size(true, cx);
                    }))
                    .on_action(cx.listener(|shell, _: &SmallerInterface, _, cx| {
                        shell.step_interface_size(false, cx);
                    }))
                    .on_action(cx.listener(|shell, _: &DefaultInterface, _, cx| {
                        shell.set_interface_size(100, cx);
                    }))
                    .on_action(cx.listener(|shell, _: &ToggleUsage, window, cx| {
                        shell.toggle_usage(window, cx)
                    }))
                    .capture_key_down(cx.listener(
                        |shell, event: &gpui::KeyDownEvent, window, cx| {
                            shell.remember_keys(window, cx);
                            if shell.usage.open && event.keystroke.key == "escape" {
                                shell.toggle_usage(window, cx);
                                cx.stop_propagation();
                            }
                        },
                    ))
                    .on_action(cx.listener(|shell, _: &OpenSettings, window, cx| {
                        shell.show_settings(window, cx);
                    }))
                    .on_action(cx.listener(|shell, _: &ToggleHistory, window, cx| {
                        shell.toggle_history(window, cx);
                    }))
            })
            // A resize keeps the pointer's events while it crosses the page.
            .on_mouse_move(cx.listener(|shell, event: &gpui::MouseMoveEvent, _, cx| {
                shell.resize_sidebar(event, cx);
            }))
            .on_mouse_up(
                gpui::MouseButton::Left,
                cx.listener(|shell, _, _, cx| shell.finish_sidebar_resize(cx)),
            )
            .child(self.sidebar(cx))
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .h_full()
                    .flex()
                    .flex_col()
                    .map(|column| {
                        if self.settings_open() {
                            return column.child(self.settings_header(cx));
                        }
                        if self.history_open() {
                            return column.child(self.history_header(cx));
                        }
                        column.child(
                            self.toolbar_strip("toolbar", cx)
                                .gap(theme::ui(toolbar::GAP))
                                .children(navigation)
                                .child(
                                    div()
                                        .id("address")
                                        .flex_1()
                                        .min_w_0()
                                        .mx_1()
                                        .relative()
                                        // Selecting text in the field must not move the window.
                                        .on_mouse_down(gpui::MouseButton::Left, |_, _, cx| {
                                            cx.stop_propagation()
                                        })
                                        .child(self.address_field(cx))
                                        .when(self.address_suggestions_visible(cx), |field| {
                                            field.child(AddressUi::anchor(cx))
                                        }),
                                )
                                // Left of the others, which stay at their place from the right.
                                .when(self.toolbar_has_room(), |bar| {
                                    bar.child(self.usage_button(cx))
                                })
                                .when(chromium.is_none(), |bar| {
                                    bar.child(self.activity_button(cx))
                                        .child(self.control_button(cx))
                                        .when_some(
                                            self.frame.active().filter(|entry| {
                                                self.watching.is_none()
                                                    && self
                                                        .frame
                                                        .notes()
                                                        .target(&entry.tab)
                                                        .is_some()
                                            }),
                                            |bar, entry| {
                                                bar.child(self.record_button(entry.tab.clone(), cx))
                                            },
                                        )
                                        .when_some(
                                            self.watching
                                                .as_ref()
                                                .filter(|watch| self.records(watch, cx)),
                                            |bar, watch| bar.child(self.clip_picker(watch, cx)),
                                        )
                                })
                                .when(self.takes_notes(), |bar| {
                                    bar.child(self.picker_button(cx))
                                        .child(self.notes_button(cx))
                                }),
                        )
                    })
                    .when_some(self.recording.bar(cx), |column, bar| column.child(bar))
                    .when(self.usage.open, |column| {
                        column.child(self.usage_details(cx))
                    })
                    .when_some(self.request_banners(cx), |frame, banners| {
                        frame.child(banners)
                    })
                    .child(self.pairing.view.clone())
                    .when_some(error, |frame, error| {
                        frame.child(
                            div()
                                .flex()
                                .items_center()
                                .gap_3()
                                .px_4()
                                .py_2()
                                .text_sm()
                                .text_color(theme.danger)
                                .bg(theme.muted)
                                .child(div().flex_1().min_w_0().child(error))
                                .children(self.fresh_workspace_button(cx))
                                .children(self.connect_button(cx)),
                        )
                    })
                    .children(self.lost_notes(cx))
                    .when_some(self.notice_bar(), |frame, notice| {
                        frame.child(
                            div()
                                .px_4()
                                .py_2()
                                .text_sm()
                                .text_color(theme.muted_foreground)
                                .bg(theme.muted)
                                .child(notice),
                        )
                    })
                    .when_some(self.frame.browser_exit_message(), |frame, message| {
                        frame.child(
                            div()
                                .px_4()
                                .py_2()
                                .text_sm()
                                .text_color(theme.muted_foreground)
                                .child(message),
                        )
                    })
                    .when_some(self.strip(), |frame, banner| {
                        let full = banner.clone();
                        frame.child(
                            div()
                                .id("watch-banner")
                                .flex()
                                .items_center()
                                .justify_between()
                                .gap_2()
                                .px_4()
                                .py_1()
                                .text_sm()
                                .text_color(match self.page_wrong() {
                                    Some(_) => theme.danger,
                                    None => theme.muted_foreground,
                                })
                                // Its text alone has the hint, not the room beside it.
                                .child(
                                    div().flex().flex_1().min_w_0().child(
                                        div()
                                            .id("watch-banner-text")
                                            .min_w_0()
                                            .truncate()
                                            .tooltip(move |window, cx| {
                                                let place = sidebar_hint::Place::Toolbar;
                                                sidebar_hint::build(&full, None, place, window, cx)
                                            })
                                            .child(banner),
                                    ),
                                )
                                .children(self.file_strip(cx))
                                .child(
                                    div()
                                        .flex()
                                        .flex_shrink_0()
                                        .gap_1()
                                        .when(chromium.is_none() && self.driving(), |buttons| {
                                            buttons.child(
                                                Button::new("hand-back-watched")
                                                    .ghost()
                                                    .xsmall()
                                                    .label("Hand back")
                                                    .on_click(cx.listener(|shell, _, _, cx| {
                                                        shell.hand_back_watched(cx);
                                                    })),
                                            )
                                        })
                                        .child(
                                            Button::new("stop-watching")
                                                .ghost()
                                                .xsmall()
                                                .label(
                                                    if chromium.is_some()
                                                        && self.frame.active().is_none()
                                                    {
                                                        "New WebKit tab"
                                                    } else if chromium.is_some() {
                                                        "Back to workspace"
                                                    } else {
                                                        "Stop watching"
                                                    },
                                                )
                                                .on_click(cx.listener(|shell, _, _, cx| {
                                                    shell.leave_watch(cx);
                                                })),
                                        ),
                                ),
                        )
                    })
                    .children(self.file_bar(cx))
                    .children(self.save_offer_bar(cx))
                    .children(self.fill_offer_bar(cx))
                    .when(
                        active.is_some() && self.frame.tabs.active_reloaded(),
                        |frame| {
                            frame.child(
                                div()
                                    .px_4()
                                    .py_2()
                                    .text_sm()
                                    .text_color(theme.muted_foreground)
                                    .child("This tab reloaded after sleeping."),
                            )
                        },
                    )
                    .when(!self.connected && self.error.is_none(), |frame| {
                        frame.child(
                            div()
                                .flex()
                                .items_center()
                                .gap_3()
                                .px_4()
                                .py_2()
                                .text_sm()
                                .text_color(theme.muted_foreground)
                                .child(
                                    div()
                                        .flex_1()
                                        .min_w_0()
                                        .child("Connecting to browser service…"),
                                )
                                // Another message can have taken the place of
                                // the one that this answers.
                                .children(self.fresh_workspace_button(cx))
                                .children(self.connect_button(cx)),
                        )
                    })
                    .child(
                        div()
                            .flex()
                            .flex_1()
                            .min_h_0()
                            .p(theme::ui(PAGE_INSET))
                            .gap(theme::ui(PAGE_INSET))
                            .child(
                                div()
                                    .id("page-area")
                                    .when_some(self.page_cursor(), |area, cursor| {
                                        area.cursor(cursor)
                                    })
                                    .track_focus(&page_keys_focus)
                                    .flex_1()
                                    .min_h_0()
                                    .min_w_0()
                                    .rounded(theme::RADIUS_MD)
                                    .bg(theme::SURFACE)
                                    .relative()
                                    // The page stays mounted under the new-tab panel, hidden,
                                    // so an agent's select_tab still sees it in the window.
                                    .child(
                                        canvas(
                                            |_, _, _| (),
                                            move |bounds, (), window, cx| {
                                                if let Some(keys) = page_keys {
                                                    let focus = keys.read(cx).focus.clone();
                                                    let handler =
                                                        ElementInputHandler::new(bounds, keys);
                                                    window.handle_input(&focus, handler, cx);
                                                }
                                                window.defer(cx, move |window, cx| {
                                                    let _ = shell.update(cx, |shell, cx| {
                                                        shell.layout_page(window, bounds, cx);
                                                    });
                                                });
                                            },
                                        )
                                        .absolute()
                                        .top_0()
                                        .left_0()
                                        .size_full(),
                                    )
                                    .when(self.home_visible(), |page| {
                                        page.child(self.home_ui.view.clone())
                                    })
                                    .when(
                                        self.home.is_none()
                                            && self.frame.shows_new_tab()
                                            && self.watched().is_none()
                                            && !self.settings_open()
                                            && !self.history_open(),
                                        |page| page.child(self.new_tab_page(cx)),
                                    )
                                    .when(self.history_open(), |page| {
                                        page.child(self.history_page())
                                    })
                                    .when(self.settings_open(), |page| {
                                        page.child(
                                            self.settings_page(window.viewport_size().height, cx),
                                        )
                                    }),
                            )
                            .when(self.activity.visible, |content| {
                                content.child(self.activity_panel(cx))
                            })
                            .children(notes_panel),
                    ),
            )
            .children(self.viewer.as_ref().map(|open| open.view.clone()))
    }
}

fn window_visibility(window: &NSWindow) -> WindowVisibility {
    let app = NSApplication::sharedApplication(window.mtm());
    let presentation = app.currentSystemPresentationOptions();
    // AppKit knows where a hidden window would land. The active app's
    // presentation flags also catch fullscreen on a different display.
    // The person is using this window: switching its tab under them would
    // take their page away, so they only hear about the agent's tab.
    if (app.isActive() && window.isKeyWindow())
        || !window.isOnActiveSpace()
        || presentation.contains(NSApplicationPresentationOptions::FullScreen)
        || presentation.contains(
            NSApplicationPresentationOptions::HideDock
                | NSApplicationPresentationOptions::HideMenuBar,
        )
    {
        WindowVisibility::Unavailable
    } else if app.isHidden()
        || window.isMiniaturized()
        || !window.isVisible()
        || !window
            .occlusionState()
            .contains(NSWindowOcclusionState::Visible)
    {
        WindowVisibility::Hidden
    } else {
        WindowVisibility::Visible
    }
}

fn show_inactive(window: &NSWindow) {
    let app = NSApplication::sharedApplication(window.mtm());
    if app.isHidden() {
        app.unhideWithoutActivation();
    }
    if window.isMiniaturized() {
        window.deminiaturize(None);
    }
    window.orderFrontRegardless();
}

/// Open the native browser shell and start connecting to the service.
pub fn open_shell(
    cx: &mut gpui::App,
    runtime: &tokio::runtime::Handle,
    endpoint: Result<Endpoint, Error>,
    focus: bool,
) -> gpui::WindowHandle<Root> {
    open_shell_with_idle_timeout(cx, runtime, endpoint, idle::timeout(), focus)
}

/// Opens the shell's window without putting it on screen: agents can join
/// and work in it.
fn open_shell_hidden(
    cx: &mut gpui::App,
    runtime: &tokio::runtime::Handle,
    endpoint: Result<Endpoint, Error>,
) {
    open_window(cx, runtime, endpoint, idle::timeout(), false, false);
}

/// Open the native shell with a specific background tab idle timeout.
pub fn open_shell_with_idle_timeout(
    cx: &mut gpui::App,
    runtime: &tokio::runtime::Handle,
    endpoint: Result<Endpoint, Error>,
    timeout: Duration,
    focus: bool,
) -> gpui::WindowHandle<Root> {
    open_window(cx, runtime, endpoint, timeout, focus, true)
}

fn open_window(
    cx: &mut gpui::App,
    runtime: &tokio::runtime::Handle,
    endpoint: Result<Endpoint, Error>,
    timeout: Duration,
    focus: bool,
    show: bool,
) -> gpui::WindowHandle<Root> {
    let (actions, commands) = mpsc::channel(32);
    let (updates, changes) = mpsc::channel(32);
    let app_runtime = runtime.clone();
    let runtime = runtime.clone();
    let preferences = endpoint
        .as_ref()
        .ok()
        .and_then(|endpoint| endpoint.state_dir.clone());
    // The personal profile belongs to the window, across service restarts.
    let personal = {
        let _entered = runtime.enter();
        let service = endpoint.as_ref().ok().cloned();
        personal::start(preferences.clone(), service, updates.clone())
    };
    cx.spawn(async move |_| {
        let mut endpoint = match endpoint {
            Ok(endpoint) => endpoint,
            Err(error) => {
                drop(commands);
                let _ = updates.send(Update::Disconnected(error.to_string())).await;
                return;
            }
        };
        let (mut commands, mut reopen) = (commands, Reopen::default());
        let mut wait = CONNECT_AGAIN_AFTER;
        loop {
            let error = match connect_workspace(endpoint.clone(), &runtime, &updates).await {
                Ok(Some((connected, token, host))) => {
                    // A service that started since knows none of this
                    // workspace's tokens. Without a state directory there
                    // is no other way in.
                    if endpoint.state_dir.is_some() {
                        (endpoint.token, endpoint.host_token) = (None, None);
                    }
                    let since = Instant::now();
                    let run = drive(
                        connected,
                        token,
                        host,
                        commands,
                        updates.clone(),
                        timeout,
                        reopen,
                    );
                    let left = match runtime.spawn(run).await {
                        Ok(Some(left)) => left,
                        Ok(None) => return,
                        Err(error) => {
                            let _ = updates.send(Update::Disconnected(error.to_string())).await;
                            return;
                        }
                    };
                    (commands, reopen) = (left.commands, left.reopen);
                    // One that fails right after each connection is not
                    // started again every second.
                    if since.elapsed() >= CONNECT_AGAIN_WITHIN {
                        wait = CONNECT_AGAIN_AFTER;
                    }
                    let Some(error) = left.error else { continue };
                    error
                }
                Ok(None) => return,
                Err(error) => error,
            };
            if updates.send(Update::Disconnected(error)).await.is_err() {
                return;
            }
            commands = match runtime.spawn(connect_again(commands, wait)).await {
                Ok(Some(commands)) => commands,
                Ok(None) | Err(_) => return,
            };
            wait = (wait * 2).min(CONNECT_AGAIN_WITHIN);
        }
    })
    .detach();

    if !cx.has_global::<Installed>() {
        install(cx);
        cx.set_global(Installed(app_runtime));
    }
    let (window_bounds, display_id) = window::opening(cx, preferences.as_deref(), focus && show);
    cx.open_window(
        WindowOptions {
            focus,
            show,
            window_bounds: Some(window_bounds),
            display_id,
            titlebar: Some(TitlebarOptions {
                title: Some(WINDOW_TITLE.into()),
                appears_transparent: true,
                // Centered in the sidebar's top strip.
                traffic_light_position: Some(point(px(14.), px(15.))),
            }),
            // The chrome moves the window itself, so AppKit does not delay
            // clicks on toolbar buttons that sit in the title bar area.
            app_owns_titlebar_drag: true,
            ..Default::default()
        },
        |window, cx| {
            let shell = cx.new(|cx| {
                let mut shell = Shell::new(window, cx, actions, changes, preferences);
                shell.personal.connect(personal, cx);
                shell.update_agents_at_start(cx);
                shell
            });
            cx.new(|cx| Root::new(shell, window, cx))
        },
    )
    .expect("open Clast Browser window")
}

/// Marks the app-wide setup done, so a later window does not repeat it.
struct Installed(tokio::runtime::Handle);

impl gpui::Global for Installed {}

fn install(cx: &mut gpui::App) {
    ui::init(cx);
    bind_keys(cx);
    install_menus(cx, false);
    cx.on_action(|_: &Quit, cx| cx.quit());
}

fn bind_keys(cx: &mut gpui::App) {
    cx.bind_keys([
        KeyBinding::new("cmd-l", FocusAddress, Some("BrowserShell")),
        KeyBinding::new("cmd-shift-l", FocusPage, Some("BrowserShell")),
        KeyBinding::new("cmd-t", NewTab, Some("BrowserShell")),
        KeyBinding::new("cmd-,", OpenSettings, Some("BrowserShell")),
        KeyBinding::new("cmd-y", ToggleHistory, Some("BrowserShell")),
        KeyBinding::new("cmd-w", CloseTab, Some("BrowserShell")),
        // macOS's standard Show Sidebar shortcut; ⌘S stays free for saving.
        KeyBinding::new("ctrl-cmd-s", ToggleSidebar, Some("BrowserShell")),
        // ⌘+, ⌘− and ⌘0 stay free for the page's own zoom.
        KeyBinding::new("ctrl-cmd-=", LargerInterface, Some("BrowserShell")),
        KeyBinding::new("ctrl-cmd-+", LargerInterface, Some("BrowserShell")),
        KeyBinding::new("ctrl-cmd--", SmallerInterface, Some("BrowserShell")),
        KeyBinding::new("ctrl-cmd-0", DefaultInterface, Some("BrowserShell")),
        KeyBinding::new("cmd-alt-u", ToggleUsage, Some("BrowserShell")),
        KeyBinding::new("cmd-alt-p", PickAgain, Some("BrowserShell")),
        // gpui-component binds ⌥⌘I to its own element inspector.
        KeyBinding::new("cmd-alt-i", gpui::NoAction, None),
        KeyBinding::new("cmd-alt-i", InspectPage, Some("BrowserShell")),
        KeyBinding::new("cmd-q", Quit, None),
    ]);
}

#[cfg(test)]
fn start_test_service(
    dir: &std::path::Path,
) -> (
    tokio::runtime::Runtime,
    Arc<clast_browser_service::Service>,
    Endpoint,
) {
    start_test_service_with(dir, clast_browser_engine_fake::FakeEngine)
}

#[cfg(test)]
fn start_test_service_with<E: clast_browser_engine::Engine>(
    dir: &std::path::Path,
    engine: E,
) -> (
    tokio::runtime::Runtime,
    Arc<clast_browser_service::Service>,
    Endpoint,
) {
    let runtime = tokio::runtime::Runtime::new().unwrap();
    let endpoint = Endpoint {
        socket: dir.join("browser.sock"),
        state_dir: Some(dir.to_owned()),
        token: None,
        host_token: None,
    };
    let (service, owner) = clast_browser_service::Service::new(engine, dir.join("files"));
    std::fs::write(dir.join("owner-token"), owner).unwrap();
    runtime.block_on(async {
        let listener = tokio::net::UnixListener::bind(&endpoint.socket).unwrap();
        tokio::spawn(service.clone().serve(listener));
    });
    (runtime, service, endpoint)
}

/// A service that restarted and gave the id of a session to another one.
#[cfg(test)]
struct Restarted {
    runtime: tokio::runtime::Runtime,
    endpoint: Endpoint,
    /// The session from before, as it was listed then.
    before: clast_browser_sdk::SessionInfo,
    /// The agent of the one with its id now, and its tab.
    agent: clast_browser_sdk::Client,
    tab: Tab,
    _dir: tempfile::TempDir,
}

#[cfg(test)]
impl Restarted {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let open = async |endpoint: &Endpoint| {
            let mut owner = endpoint.for_person().await.unwrap();
            let grant = owner.create_workspace().await.unwrap();
            let agent = clast_browser_sdk::Client::connect(&endpoint.socket, &grant.token);
            let mut agent = agent.await.unwrap();
            let tab = agent.open_tab(Some("http://fixture.test/a")).await.unwrap();
            let listed = endpoint.list_sessions().await.unwrap().remove(0);
            (listed, agent, tab)
        };
        let (runtime, _, endpoint) = start_test_service(dir.path());
        let (before, ..) = runtime.block_on(open(&endpoint));
        drop(runtime);
        // It gives no id again that its journal or its history still names.
        std::fs::remove_dir_all(dir.path()).unwrap();
        std::fs::create_dir(dir.path()).unwrap();
        // Only the time tells the two sessions apart.
        std::thread::sleep(Duration::from_millis(5));
        let (runtime, _, endpoint) = start_test_service(dir.path());
        let (now, agent, tab) = runtime.block_on(open(&endpoint));
        assert_eq!(now.id, before.id);
        assert_ne!(now.created_ms, before.created_ms);
        Self {
            runtime,
            endpoint,
            before,
            agent,
            tab,
            _dir: dir,
        }
    }

    /// The session goes on, nobody took its tab from the agent, and nobody
    /// else got into it.
    fn is_untouched(&mut self) {
        let Self {
            runtime,
            endpoint,
            before,
            agent,
            tab,
            ..
        } = self;
        runtime.block_on(async {
            let now = endpoint.list_sessions().await.unwrap().remove(0);
            assert_eq!(now.id, before.id);
            assert_eq!(now.state, clast_browser_sdk::SessionState::Active);
            agent.navigate(tab, "http://fixture.test/b").await.unwrap();
            let mut owner = endpoint.for_person().await.unwrap();
            let grants = owner.browser().grants(Some(&before.id)).await.unwrap();
            assert!(grants.is_empty(), "{grants:?}");
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::save_interface_size;
    use crate::sessions::Change;
    use crate::ui::home::Layout;
    use clast_browser_sdk::JoinScope;

    fn choose_list(shell: &Shell, cx: &mut Context<Shell>) {
        shell
            .home_ui
            .view
            .update(cx, |view, cx| view.choose(Layout::List, cx));
    }

    #[test]
    fn workspace_token_is_concealed_and_transient() {
        let board = NSPasteboard::pasteboardWithUniqueName();
        let token = "test-workspace-token";
        copy_token(&board, token);
        let items = board.pasteboardItems().unwrap();
        let item = items.firstObject().unwrap();
        let types = item.types();
        for kind in [
            "org.nspasteboard.ConcealedType",
            "org.nspasteboard.TransientType",
        ] {
            assert!(types.containsObject(&NSString::from_str(kind)));
        }
        // SAFETY: AppKit owns the process-lifetime string type constant.
        let text = item
            .stringForType(unsafe { NSPasteboardTypeString })
            .unwrap();
        assert_eq!(text.to_string(), token);
    }

    fn sessions_list() -> Vec<clast_browser_sdk::SessionInfo> {
        let session = |id: &str, state: &str| {
            serde_json::from_value(serde_json::json!({
                "id": id, "created_ms": 0, "agents": 0, "tabs": 1,
                "provenance": "explicit", "state": state,
            }))
            .unwrap()
        };
        vec![
            session("w1", "active"),
            session("w2", "active"),
            session("w3", "settled"),
        ]
    }

    /// Stats end with their connection: a disconnect clears them, and a read
    /// that lands after it is dropped.
    #[gpui::test]
    fn stats_do_not_outlive_the_connection(cx: &mut gpui::TestAppContext) {
        cx.update(gpui_component::init);
        let window = cx.add_window(|window, cx| {
            let (actions, _) = mpsc::channel(8);
            let (_, updates) = mpsc::channel(1);
            Shell::new(window, cx, actions, updates, None)
        });
        let stats = || {
            let stats = serde_json::json!({"sessions": [], "browser": {"engine": "chromium"}});
            Update::Stats(Some((
                serde_json::from_value(stats).unwrap(),
                crate::usage::sample(None),
            )))
        };
        window
            .update(cx, |shell, window, cx| {
                shell.connected = true;
                shell.update(stats(), window, cx);
                assert!(shell.stats_totals(cx).is_some());
                shell.disconnect(None, window, cx);
                assert_eq!(shell.stats_totals(cx), None, "cleared");
                shell.update(stats(), window, cx);
                assert_eq!(shell.stats_totals(cx), None, "a late read is dropped");
            })
            .unwrap();
    }

    #[gpui::test]
    fn sessions_section_ends_undoes_revives_and_reopens_as_left(cx: &mut gpui::TestAppContext) {
        cx.update(gpui_component::init);
        let dir = tempfile::tempdir().unwrap();
        let open = |cx: &mut gpui::TestAppContext| {
            let preferences = Some(dir.path().to_owned());
            let (actions, commands) = mpsc::channel(8);
            let window = cx.add_window(move |window, cx| {
                let (_, updates) = mpsc::channel(1);
                Shell::new(window, cx, actions, updates, preferences)
            });
            (window, commands)
        };
        let (window, mut commands) = open(cx);
        let counts = Shell::session_counts;
        window
            .update(cx, |shell, window, cx| {
                assert!(!shell.sessions.open, "collapsed by default");
                shell.connected = true;
                shell.update(Update::Sessions(Some(sessions_list())), window, cx);
                assert_eq!(counts(shell, cx), (2, 1));
                let stats = serde_json::from_value(serde_json::json!({"sessions": [
                    {"id": "w1", "tabs": [{"tab": "t1", "loaded": false}]},
                ]}))
                .unwrap();
                shell.update(
                    Update::Stats(Some((stats, crate::usage::sample(None)))),
                    window,
                    cx,
                );
                let card = shell.session_groups(cx).active[0].card.clone();
                assert_eq!(card[..2], ["Tabs: 1", "t1: unloaded"], "{card:?}");

                shell.end_session("w1".into(), cx);
                assert_eq!(counts(shell, cx), (1, 1), "End removes the row");
                shell.undo_end(cx);
                assert_eq!(counts(shell, cx), (2, 1), "Undo brings it back");

                shell.revive_session("w3".into(), cx);
                shell.toggle_sessions(cx);
                assert!(shell.error.is_none());
            })
            .unwrap();
        let mut sent = Vec::new();
        while let Ok(command) = commands.try_recv() {
            let Command::Sessions(command) = command else {
                panic!("only session commands were sent");
            };
            sent.push(match command {
                SessionCommand::Refresh => "refresh".to_owned(),
                SessionCommand::Stats => "stats".to_owned(),
                SessionCommand::Change(Change::End(id), _) => format!("end {id}"),
                SessionCommand::Change(Change::DeleteSpace(id), _) => format!("delete {id}"),
                SessionCommand::Change(Change::CancelEnd(id), _) => format!("cancel_end {id}"),
                SessionCommand::Change(Change::Revive(id), _) => format!("revive {id}"),
            });
        }
        // The window's poll may also have asked for a refresh and stats.
        sent.retain(|command| command != "refresh" && command != "stats");
        assert_eq!(sent, ["end w1", "cancel_end w1", "revive w3"]);

        let (relaunched, _) = open(cx);
        relaunched
            .update(cx, |shell, _, _| {
                assert!(shell.sessions.open, "the section stays open");
            })
            .unwrap();
    }

    #[gpui::test]
    fn the_open_sessions_section_requests_and_displays_stats(cx: &mut gpui::TestAppContext) {
        cx.update(gpui_component::init);
        let (actions, mut commands) = mpsc::channel(16);
        let window = cx.add_window(|window, cx| {
            let (_, updates) = mpsc::channel(1);
            Shell::new(window, cx, actions, updates, None)
        });
        window
            .update(cx, |shell, window, cx| {
                shell.connected = true;
                shell.update(Update::Sessions(Some(sessions_list())), window, cx);
                shell.refresh_sessions();
                assert!(matches!(
                    commands.try_recv(),
                    Ok(Command::Sessions(SessionCommand::Refresh))
                ));
                assert!(
                    commands.try_recv().is_err(),
                    "closed section only refreshes sessions"
                );
                shell.toggle_sessions(cx);
                assert!(matches!(
                    commands.try_recv(),
                    Ok(Command::Sessions(SessionCommand::Refresh))
                ));
                assert!(matches!(
                    commands.try_recv(),
                    Ok(Command::Sessions(SessionCommand::Stats))
                ));
                let stats = serde_json::from_value(serde_json::json!({
                "sessions": [{"id": "w1", "tabs": [{"tab": "t1", "loaded": true,
                    "js_heap_used_bytes": 1_048_576}]}],
                "browser": {"engine": "chromium", "processes": [
                    {"pid": 1, "kind": "browser", "cpu_percent": 2.4, "memory_bytes": 104_857_600}
                ]},
            })).unwrap();
                shell.update(
                    Update::Stats(Some((stats, crate::usage::sample(None)))),
                    window,
                    cx,
                );
                assert_eq!(
                    shell.stats_totals(cx).as_deref(),
                    Some("CPU ≈2% · Memory ≈100 MB")
                );
                let card = shell.session_card("w1", cx).unwrap();
                assert!(
                    card.iter().any(|line| line == "t1: ≈1 MB JS heap"),
                    "{card:?}"
                );
                assert!(
                    !shell
                        .session_card("w2", cx)
                        .unwrap()
                        .iter()
                        .any(|line| line.contains("JS heap"))
                );
            })
            .unwrap();
    }

    #[gpui::test]
    fn opening_a_notification_uses_the_refreshed_sessions(cx: &mut gpui::TestAppContext) {
        cx.update(gpui_component::init);
        let (actions, mut commands) = mpsc::channel(16);
        let window = cx.add_window(|window, cx| {
            let (_, updates) = mpsc::channel(1);
            Shell::new(window, cx, actions, updates, None)
        });
        let listed = |tabs: &[&str]| -> Vec<clast_browser_sdk::SessionInfo> {
            serde_json::from_value(serde_json::json!([{
                "id": "w1", "created_ms": 1, "agents": 1, "tabs": tabs.len(),
                "provenance": "explicit", "state": "active", "mode": "headless",
                "engine": "chromium", "open_tabs": tabs,
                "human_requests": [{"request": "h1", "tab": "t1",
                    "reason": "login", "since_ms": 1}],
            }]))
            .unwrap()
        };
        window
            .update(cx, |shell, window, cx| {
                use crate::alerts::{About, Alerts, Permission, Step, Target, notification_target};
                shell.connected = true;
                let first = listed(&["t1"]);
                let alerts = Alerts::new(Permission::Granted).update(&first);
                let [Step::Notify(alert)] = &alerts[..] else {
                    panic!("expected a notification for the request: {alerts:?}");
                };
                assert!(matches!(&alert.about, About::Request { tab, .. } if tab == "t1"));
                assert!(alert.text.ends_with("needs you: sign in"));
                shell.update(Update::Sessions(Some(first)), window, cx);
                let id = alert.id();
                let (session, target) = notification_target(&id).unwrap();
                shell.reveal_request(session, target, cx);
                assert!(matches!(
                    commands.try_recv(),
                    Ok(Command::Sessions(SessionCommand::Refresh))
                ));
                assert!(shell.watched().is_none(), "awaiting a fresh list");
                shell.update(Update::Sessions(Some(listed(&["t1"]))), window, cx);
                assert_eq!(shell.watched(), Some(("w1", &Tab("t1".into()))));
                assert!(matches!(commands.try_recv(), Ok(Command::Watch(_))));

                shell.reveal_request(("w1", Some(1)), Target::Tab("t2".into()), cx);
                assert!(matches!(
                    commands.try_recv(),
                    Ok(Command::Sessions(SessionCommand::Refresh))
                ));
                assert_eq!(shell.watched(), Some(("w1", &Tab("t1".into()))));
                shell.update(Update::Sessions(Some(listed(&["t1", "t2"]))), window, cx);
                assert_eq!(shell.watched(), Some(("w1", &Tab("t2".into()))));
                assert!(matches!(commands.try_recv(), Ok(Command::Watch(_))));

                shell.stop_watching(cx);
                shell.reveal_request(("w1", Some(1)), Target::Tab("t2".into()), cx);
                shell.update(Update::Sessions(Some(listed(&["t1"]))), window, cx);
                assert!(shell.sessions_open(), "a gone tab opens its session's row");
                assert!(shell.watched().is_none());

                // From before the service restarted, and from an older app: the
                // session that has the id now stays closed.
                for id in ["w1@0/h1", "visible/w1@0/t1", "w1/h1"] {
                    shell.toggle_sessions(cx);
                    shell.reveal_alert(id, cx);
                    shell.update(Update::Sessions(Some(listed(&["t1"]))), window, cx);
                    assert!(shell.watched().is_none(), "{id}");
                    assert!(shell.sessions_open(), "{id} leads to the list");
                }
            })
            .unwrap();
    }

    /// #21: a space is deleted only after the person confirmed it, and its
    /// tab is asked for from the service while no app hosts it.
    #[gpui::test]
    fn a_space_asks_before_it_is_deleted_and_wakes_to_show_a_tab(cx: &mut gpui::TestAppContext) {
        cx.update(gpui_component::init);
        let (actions, mut commands) = mpsc::channel(16);
        let window = cx.add_window(move |window, cx| {
            let (_, updates) = mpsc::channel(1);
            Shell::new(window, cx, actions, updates, None)
        });
        let mut sent = || {
            let mut sent = Vec::new();
            while let Ok(command) = commands.try_recv() {
                match command {
                    Command::Sessions(SessionCommand::Change(change, _)) => {
                        sent.push(match change {
                            Change::End(id) => format!("end {id}"),
                            Change::DeleteSpace(id) => format!("delete {id}"),
                            Change::Revive(id) => format!("revive {id}"),
                            Change::CancelEnd(id) => format!("cancel_end {id}"),
                        })
                    }
                    Command::Watch(_) => sent.push("watch".to_owned()),
                    _ => {}
                }
            }
            sent
        };
        let space = serde_json::json!([{
            "id": "w9", "created_ms": 1, "agents": 0, "tabs": 1, "provenance": "explicit",
            "state": "settled", "mode": "visible", "open_tabs": ["t1"], "space": "/work/shop",
        }]);
        window
            .update(cx, |shell, window, cx| {
                shell.connected = true;
                let listed = serde_json::from_value(space).unwrap();
                shell.update(Update::Sessions(Some(listed)), window, cx);
                shell.end_session("w9".into(), cx);
                assert_eq!(shell.deleting_space(cx), Some("w9"));
                shell.delete_space(false, cx);
                assert_eq!(shell.deleting_space(cx), None);
            })
            .unwrap();
        assert!(sent().is_empty(), "kept");
        window
            .update(cx, |shell, window, cx| {
                let tab = Tab("t1".into());
                let banner = shell.watch_offer("w9", &tab, cx).expect("offered");
                shell.watch_tab("w9".into(), tab.clone(), banner.clone(), cx);
                // A second pick waits for the same revive.
                let other = Tab("t2".into());
                shell.watch_tab("w9".into(), other.clone(), banner.clone(), cx);
                let waking = shell.sessions.waking.as_ref();
                assert!(waking.is_some_and(|(_, tab, _)| *tab == other));
                let revive = Change::Revive("w9".into());
                let failed = Update::SessionChange(revive, Some("no app".into()));
                shell.update(failed, window, cx);
                assert!(shell.sessions.waking.is_none());
                assert!(shell.error.as_deref().unwrap().contains("no app"));

                // Deleted while it wakes: it does not show up afterwards.
                shell.watch_tab("w9".into(), tab, banner, cx);
                shell.end_session("w9".into(), cx);
                shell.delete_space(true, cx);
                assert!(shell.sessions.waking.is_none());
                assert_eq!(shell.session_counts(cx), (0, 0));
            })
            .unwrap();
        assert_eq!(sent(), ["revive w9", "revive w9", "delete w9"]);
        window
            .update(cx, |shell, window, cx| {
                // Undo refused: the space still ends, and Undo stays.
                shell.undo_end(cx);
                assert_eq!(shell.session_counts(cx), (0, 1));
                let undo = Change::CancelEnd("w9".into());
                let failed = Update::SessionChange(undo, Some("busy".into()));
                shell.update(failed, window, cx);
                assert_eq!(shell.session_counts(cx), (0, 0));
                assert!(shell.error.as_deref().unwrap().contains("busy"));
                // The delete itself refused: the row is back.
                let delete = Change::DeleteSpace("w9".into());
                let failed = Update::SessionChange(delete, Some("offline".into()));
                shell.update(failed, window, cx);
                assert_eq!(shell.session_counts(cx), (0, 1));
                assert!(shell.error.as_deref().unwrap().contains("offline"));
            })
            .unwrap();
    }

    /// #14: a dead key's composition left in the watched page is cancelled
    /// there once the window's focus moves to another field.
    #[gpui::test]
    fn leaving_the_watched_page_mid_composition_cancels_it(cx: &mut gpui::TestAppContext) {
        cx.update(gpui_component::init);
        let (actions, mut commands) = mpsc::channel(8);
        let window = cx.add_window(move |window, cx| {
            let (_, updates) = mpsc::channel(1);
            Shell::new(window, cx, actions, updates, None)
        });
        window
            .update(cx, |shell, _, cx| {
                shell.connected = true;
                let banner = "Watching w1 · Chromium".to_owned();
                shell.watch_tab("w1".into(), Tab("t1".into()), banner, cx);
            })
            .unwrap();
        let Ok(Command::Watch(mut start)) = commands.try_recv() else {
            panic!("expected a watch start");
        };
        window
            .update(cx, |shell, window, cx| {
                start.slot.put(watch::Frame {
                    image: Arc::from(&b"png"[..]),
                    css_size: Some([800.0, 600.0]),
                    url: None,
                });
                let frame = WatchUpdate::Frame;
                shell.update(Update::Watch(start.slot.clone(), frame), window, cx);
            })
            .unwrap();
        cx.run_until_parked();
        window
            .update(cx, |shell, window, cx| {
                // An inactive window reports no focus path, so no blur.
                window.activate_window();
                let keys = shell.page_keys.clone();
                keys.read(cx).focus.clone().focus(window, cx);
                keys.update(cx, |keys, cx| {
                    keys.replace_and_mark_text_in_range(None, "^", None, window, cx);
                });
            })
            .unwrap();
        cx.run_until_parked();
        window
            .update(cx, |shell, window, cx| {
                shell
                    .own_address_input(cx)
                    .read(cx)
                    .focus_handle(cx)
                    .focus(window, cx);
            })
            .unwrap();
        cx.run_until_parked();
        assert_eq!(
            start.drive.try_recv(),
            Ok(watch::DriveCommand::CancelComposition)
        );
    }

    #[gpui::test]
    fn leaving_personal_chromium_opens_webkit_only_when_missing(cx: &mut gpui::TestAppContext) {
        cx.update(gpui_component::init);
        let (actions, mut commands) = mpsc::channel(2);
        let window = cx.add_window(move |window, cx| {
            let (_, updates) = mpsc::channel(1);
            Shell::new(window, cx, actions, updates, None)
        });
        window
            .update(cx, |shell, _, cx| {
                shell.connected = true;
                shell.watching = Some(Watching::personal(Tab("chromium".into())).0);
                shell.leave_watch(cx);
                assert!(matches!(
                    commands.try_recv(),
                    Ok(Command::Browser(Action::Tab(TabCommand::Open(None))))
                ));
                shell.frame.opened(Tab("webkit".into()));
                shell.watching = Some(Watching::personal(Tab("chromium".into())).0);
                shell.leave_watch(cx);
                assert!(shell.personal_tab().is_none());
                assert!(commands.try_recv().is_err());
            })
            .unwrap();
    }

    /// #904: Escape goes to the page, not through the window, so the pick's end
    /// takes away what the window said while it ran.
    #[gpui::test]
    fn a_pick_that_ends_takes_its_error_with_it(cx: &mut gpui::TestAppContext) {
        cx.update(gpui_component::init);
        let (actions, _commands) = mpsc::channel(2);
        let window = cx.add_window(move |window, cx| {
            let (_, updates) = mpsc::channel(1);
            Shell::new(window, cx, actions, updates, None)
        });
        window
            .update(cx, |shell, _, cx| {
                let watch = Watching::personal(Tab("chromium".into())).0;
                let slot = watch.slot.clone();
                let tab = watch.notes.tab.clone().expect("a tab that takes notes");
                shell.watching = Some(watch);
                let mut answer = |picks: bool, error: Option<&str>| {
                    let mut frame = crate::Frame::default();
                    if picks {
                        let bounds = clast_browser_sdk::Bounds {
                            x: 1.,
                            y: 1.,
                            width: 9.,
                            height: 9.,
                        };
                        frame.notes.pick_for_test(&tab, bounds, false);
                    }
                    let update = crate::watched_notes::Update {
                        frame,
                        error: error.map(Into::into),
                        done: crate::watched_notes::Done::Other,
                    };
                    shell.watched_notes_update(&slot, update, cx);
                    shell.error.clone()
                };
                let told = Some("The page opened a dialog.".to_owned());
                assert_eq!(answer(true, told.as_deref()), told);
                assert_eq!(answer(true, None), told, "the pick still runs");
                assert_eq!(answer(false, None), None);
                // One that no pick left behind stays.
                assert_eq!(answer(false, told.as_deref()), told);
                assert_eq!(answer(false, None), told);
            })
            .unwrap();
    }

    /// #9: a watch shows only its own stream's newest frame, and ends when
    /// the person acts on a window tab or the stream ends. Stopping needs
    /// no queued command.
    #[gpui::test]
    fn watching_a_headless_tab_shows_its_frames_until_a_window_tab_is_chosen(
        cx: &mut gpui::TestAppContext,
    ) {
        cx.update(gpui_component::init);
        let (actions, mut commands) = mpsc::channel(8);
        let window = cx.add_window(move |window, cx| {
            let (_, updates) = mpsc::channel(1);
            Shell::new(window, cx, actions, updates, None)
        });
        let started = |commands: &mut mpsc::Receiver<Command>| match commands.try_recv() {
            Ok(Command::Watch(start)) => start,
            _ => panic!("expected a watch start"),
        };
        let stopped = |start: &mut WatchStart| {
            matches!(
                start.stop.try_recv(),
                Err(oneshot::error::TryRecvError::Closed)
            )
        };
        let (t1, t2) = (Tab("t1".into()), Tab("t2".into()));
        let banner = "Watching w1 · Chromium".to_owned();
        window
            .update(cx, |shell, _, cx| {
                shell.connected = true;
                shell.watch_tab("w1".into(), t1.clone(), banner.clone(), cx);
                shell.watch_tab("w1".into(), t1.clone(), banner.clone(), cx);
                assert_eq!(shell.watched(), Some(("w1", &t1)));
            })
            .unwrap();
        let mut start = started(&mut commands);
        assert_eq!((start.session.as_str(), &start.tab), ("w1", &t1));
        assert!(commands.try_recv().is_err(), "watching it again is a no-op");
        let slot = start.slot.clone();
        window
            .update(cx, |shell, _, cx| {
                // Waking a sleeping window tab is no choice of the person's.
                shell.send(Action::Wake(t2.clone()), cx);
                assert_eq!(shell.watched(), Some(("w1", &t1)));
            })
            .unwrap();
        assert!(!stopped(&mut start));
        assert!(matches!(
            commands.try_recv(),
            Ok(Command::Browser(Action::Wake(_)))
        ));
        let frame = |image: &'static [u8]| watch::Frame {
            image: Arc::from(image),
            css_size: Some([800.0, 600.0]),
            url: None,
        };
        window
            .update(cx, |shell, window, cx| {
                assert!(slot.put(frame(b"old")));
                assert!(!slot.put(frame(b"new")), "replaced, not queued");
                shell.update(Update::Watch(slot.clone(), WatchUpdate::Frame), window, cx);
                assert_eq!(shell.watched_frame().map(|png| &png[..]), Some(&b"new"[..]));

                let stale = Arc::new(FrameSlot::default());
                stale.put(frame(b"stale"));
                shell.update(Update::Watch(stale, WatchUpdate::Frame), window, cx);
                assert_eq!(shell.watched_frame().map(|png| &png[..]), Some(&b"new"[..]));

                // #10: the person's first input took the tab; Hand back
                // tells the stream and the watch goes on.
                assert!(!shell.driving());
                shell.update(
                    Update::Watch(slot.clone(), WatchUpdate::Driving),
                    window,
                    cx,
                );
                assert!(shell.driving());
                shell.hand_back_watched(cx);
                assert!(!shell.driving());
                assert_eq!(shell.watched(), Some(("w1", &t1)));
                shell.update(
                    Update::Watch(slot.clone(), WatchUpdate::Driving),
                    window,
                    cx,
                );
                let refused = WatchUpdate::DriveFailed("Someone else controls this tab.".into());
                shell.update(Update::Watch(slot.clone(), refused), window, cx);
                assert!(!shell.driving());
                assert_eq!(
                    shell.error.as_deref(),
                    Some("Someone else controls this tab.")
                );
                shell.update(
                    Update::Watch(slot.clone(), WatchUpdate::Driving),
                    window,
                    cx,
                );
                assert_eq!(shell.error, None, "the next input reached it");

                shell.send(Action::Tab(TabCommand::Select(t2.clone())), cx);
                assert_eq!(shell.watched(), None);
            })
            .unwrap();
        assert!(stopped(&mut start), "choosing a window tab unwatches");
        assert_eq!(start.drive.try_recv(), Ok(watch::DriveCommand::HandBack));
        assert!(matches!(
            commands.try_recv(),
            Ok(Command::Browser(Action::Tab(TabCommand::Select(_))))
        ));

        // Reload acts on the window's page, so that page shows again first.
        window
            .update(cx, |shell, _, cx| {
                shell.watch_tab("w1".into(), t1.clone(), banner.clone(), cx);
                shell.send(Action::Tab(TabCommand::Load(t2.clone(), Load::Reload)), cx);
                assert_eq!(shell.watched(), None);
            })
            .unwrap();
        assert!(stopped(&mut started(&mut commands)));
        assert!(matches!(
            commands.try_recv(),
            Ok(Command::Browser(Action::Tab(TabCommand::Load(
                _,
                Load::Reload
            ))))
        ));

        // #408: a history button moves the tab it was pressed over, or
        // none if another is on screen when it comes up.
        let back = history_buttons::Direction::Back;
        let pressed = window
            .update(cx, |shell, window, cx| {
                shell.frame.opened(t2.clone());
                shell.frame.tabs.select(&t2);
                shell.frame.tabs.tab_mut(&t2.0).unwrap().can_go_back = true;
                let pressed = shell.on_screen().expect("the window's page shows");
                shell.watch_tab("w1".into(), t1.clone(), banner.clone(), cx);
                shell.move_in_history(back, &pressed, window, cx);
                pressed
            })
            .unwrap();
        let mut start = started(&mut commands);
        assert!(start.drive.try_recv().is_err(), "another tab was moved");
        window
            .update(cx, |shell, window, cx| {
                shell.stop_watching(cx);
                shell.move_in_history(back, &pressed, window, cx);
            })
            .unwrap();
        assert!(matches!(
            commands.try_recv(),
            Ok(Command::Browser(Action::Tab(TabCommand::Load(tab, Load::Back)))) if tab == t2
        ));

        window
            .update(cx, |shell, window, cx| {
                shell.watch_tab("w1".into(), t2.clone(), banner.clone(), cx);
                let ended = WatchUpdate::Ended("The watched tab closed.".into());
                let slot = shell.watching.as_ref().unwrap().slot.clone();
                shell.update(Update::Watch(slot, ended), window, cx);
                assert_eq!(shell.watched(), None);
                assert_eq!(shell.error.as_deref(), Some("The watched tab closed."));
            })
            .unwrap();
    }

    /// #234: a watched tab's address stands in the toolbar, never the
    /// window's own, whose address and state come back afterwards.
    #[gpui::test]
    fn the_toolbar_shows_the_address_of_the_page_on_screen(cx: &mut gpui::TestAppContext) {
        cx.update(gpui_component::init);
        let (actions, _commands) = mpsc::channel(8);
        let window = cx.add_window(move |window, cx| {
            let (_, updates) = mpsc::channel(1);
            Shell::new(window, cx, actions, updates, None)
        });
        let own = Tab("t1".into());
        let frame = |url: &str| {
            let mut frame = Frame::default();
            frame.opened(Tab("t1".into()));
            frame.tabs.tab_mut("t1").unwrap().url = url.into();
            frame
        };
        let toolbar = |shell: &Shell, cx: &App| {
            let on_screen = shell.own_page().map(|tab| tab.tab.clone());
            (
                shell.address_text(cx).to_string(),
                shell.load_state(),
                on_screen,
            )
        };
        window
            .update(cx, |shell, window, cx| {
                shell.connected = true;
                shell.update(Update::Changed(frame("https://own.test/")), window, cx);
                let shown = (
                    "https://own.test/".into(),
                    Some("Loaded"),
                    Some(own.clone()),
                );
                assert_eq!(toolbar(shell, cx), shown);

                let banner = "Watching w1 · Chromium".to_owned();
                shell.watch_tab("w1".into(), Tab("t1".into()), banner.clone(), cx);
                assert_eq!(toolbar(shell, cx), (String::new(), None, None));
                let slot = shell.watching.as_ref().unwrap().slot.clone();
                for url in ["https://shop.test/", "https://shop.test/login"] {
                    slot.put(watch::Frame {
                        image: Arc::from(&b"png"[..]),
                        css_size: None,
                        url: Some(url.into()),
                    });
                    shell.update(Update::Watch(slot.clone(), WatchUpdate::Frame), window, cx);
                    assert_eq!(toolbar(shell, cx), (url.into(), None, None));
                }
                // The own tab navigates meanwhile.
                shell.update(Update::Changed(frame("https://own.test/2")), window, cx);
                let shown = ("https://shop.test/login".into(), None, None);
                assert_eq!(toolbar(shell, cx), shown);

                shell.stop_watching(cx);
                let shown = (
                    "https://own.test/2".into(),
                    Some("Loaded"),
                    Some(own.clone()),
                );
                assert_eq!(toolbar(shell, cx), shown);

                // ⌘L edits the own page's address, so that page shows again.
                shell.watch_tab("w1".into(), Tab("t1".into()), banner, cx);
                shell.focus_address(window, cx);
                assert_eq!(toolbar(shell, cx), shown);
            })
            .unwrap();
    }

    #[gpui::test]
    fn collapsed_sidebar_reopens_collapsed(cx: &mut gpui::TestAppContext) {
        cx.update(gpui_component::init);
        let dir = tempfile::tempdir().unwrap();
        let open = |cx: &mut gpui::TestAppContext| {
            let preferences = Some(dir.path().to_owned());
            cx.add_window(move |window, cx| {
                let (actions, _) = mpsc::channel(1);
                let (_, updates) = mpsc::channel(1);
                Shell::new(window, cx, actions, updates, preferences)
            })
        };
        let first = open(cx);
        first
            .update(cx, |shell, _, cx| {
                assert!(!shell.sidebar_collapsed);
                shell.toggle_sidebar(cx);
                assert!(shell.error.is_none());
            })
            .unwrap();
        let relaunched = open(cx);
        relaunched
            .update(cx, |shell, _, cx| {
                assert!(shell.sidebar_collapsed, "the choice survives a relaunch");
                shell.toggle_sidebar(cx);
            })
            .unwrap();
        open(cx)
            .update(cx, |shell, _, _| assert!(!shell.sidebar_collapsed))
            .unwrap();
    }

    #[test]
    fn every_shell_icon_is_embedded() {
        use gpui::AssetSource as _;
        // An icon missing from the asset source renders as nothing.
        for icon in [
            IconName::Activity,
            IconName::ArrowLeft,
            IconName::ArrowRight,
            IconName::Bot,
            IconName::CircleUser,
            IconName::Close,
            IconName::Globe,
            IconName::Hand,
            IconName::House,
            IconName::KeyRound,
            IconName::Lock,
            IconName::Moon,
            IconName::PanelLeftClose,
            IconName::PanelLeftOpen,
            IconName::Plus,
            IconName::RefreshCw,
            IconName::Square,
            IconName::SquareMousePointer,
            IconName::StickyNote,
        ] {
            assert!(
                matches!(ui::ShellAssets.load(&icon.path()), Ok(Some(_))),
                "{icon:?} is not embedded"
            );
        }
    }

    #[gpui::test]
    fn interface_size_scales_the_chrome_and_survives_a_relaunch(cx: &mut gpui::TestAppContext) {
        cx.update(gpui_component::init);
        cx.update(theme::install);
        cx.update(bind_keys);
        let dir = tempfile::tempdir().unwrap();
        let preferences = Some(dir.path().to_owned());
        let reopened = preferences.clone();
        let (shell, window) = cx.add_window_view(move |window, cx| {
            let (actions, _) = mpsc::channel(1);
            let (_, updates) = mpsc::channel(1);
            Shell::new(window, cx, actions, updates, preferences)
        });
        window.update(|window, cx| {
            let focus = shell.read(cx).focus.clone();
            focus.focus(window, cx);
        });
        window.run_until_parked();
        let width =
            |window: &mut gpui::VisualTestContext| window.read(|cx| shell.read(cx).sidebar_width());
        assert_eq!(width(window), 200.);

        for _ in 0..9 {
            window.simulate_keystrokes("ctrl-cmd-=");
        }
        assert_eq!(width(window), 300., "stops at the largest size");
        assert_eq!(interface_size(dir.path()), 150);
        let font = window.read(|cx| cx.theme().font_size);
        assert_eq!(font, px(19.5), "the component library's controls follow");

        // A drag keeps the edge under the pointer at any size.
        let edge = point(px(300.), px(300.));
        let left = Some(gpui::MouseButton::Left);
        window.simulate_mouse_down(edge, gpui::MouseButton::Left, gpui::Modifiers::none());
        window.simulate_mouse_move(edge + point(px(60.), px(0.)), left, gpui::Modifiers::none());
        assert_eq!(width(window), 360.);
        window.simulate_mouse_up(edge, gpui::MouseButton::Left, gpui::Modifiers::none());

        // The smallest default window keeps its toolbar.
        window.simulate_resize(gpui::size(px(700.), px(640.)));
        window.run_until_parked();
        assert_eq!(width(window).round(), 160., "leaves 360 points of 150%");
        window.simulate_resize(gpui::size(px(1920.), px(1080.)));
        window.run_until_parked();
        assert_eq!(width(window), 360., "the chosen width comes back");

        for _ in 0..9 {
            window.simulate_keystrokes("ctrl-cmd--");
        }
        assert_eq!(interface_size(dir.path()), 80, "stops at the smallest size");
        assert_eq!(width(window), 192.);
        window.simulate_keystrokes("ctrl-cmd-0");
        assert_eq!(interface_size(dir.path()), 100);
        assert_eq!(width(window), 240.);
        window.read(|cx| assert!(shell.read(cx).error.is_none()));

        save_interface_size(dir.path(), 125).unwrap();
        let (relaunched, window) = cx.add_window_view(move |window, cx| {
            let (actions, _) = mpsc::channel(1);
            let (_, updates) = mpsc::channel(1);
            Shell::new(window, cx, actions, updates, reopened)
        });
        assert_eq!(window.read(|cx| relaunched.read(cx).sidebar_width()), 300.);
        window.update(|_, cx| theme::set_interface_size(100, cx));
    }

    #[gpui::test]
    fn an_interface_size_that_is_not_saved_says_why_once(cx: &mut gpui::TestAppContext) {
        cx.update(gpui_component::init);
        cx.update(theme::install);
        let dir = tempfile::tempdir().unwrap();
        let preferences = Some(dir.path().to_owned());
        let (shell, cx) = cx.add_window_view(move |window, cx| {
            let (actions, _) = mpsc::channel(1);
            let (_, updates) = mpsc::channel(1);
            Shell::new(window, cx, actions, updates, preferences)
        });
        // Nothing can be written over a folder.
        let file = dir.path().join("shell-interface-size");
        std::fs::create_dir(&file).unwrap();
        cx.update(|window, cx| {
            shell.update(cx, |shell, cx| {
                assert!(shell.show_settings(window, cx));
                shell.select_settings_section(crate::settings::Section::Appearance, cx);
                shell.set_interface_size(110, cx);
                assert_eq!(shell.error, None, "the row says why");
                assert!(shell.interface_size_error(cx).is_some());
                shell.select_settings_section(crate::settings::Section::Tabs, cx);
                std::fs::remove_dir(&file).unwrap();
                shell.set_interface_size(100, cx);
                assert_eq!(shell.interface_size_error(cx), None, "saved since");
                std::fs::remove_file(&file).unwrap();
                std::fs::create_dir(&file).unwrap();
                shell.set_interface_size(125, cx);
                assert!(shell.error.take().unwrap().contains("interface size"));
                assert_eq!(shell.interface_size_error(cx), None, "not twice");
                shell.toggle_settings(window, cx);
                shell.set_interface_size(150, cx);
                assert!(shell.error.take().unwrap().contains("interface size"));
            });
        });
        cx.update(|_, cx| theme::set_interface_size(100, cx));
    }

    #[gpui::test]
    fn dragged_sidebar_width_survives_a_relaunch(cx: &mut gpui::TestAppContext) {
        cx.update(gpui_component::init);
        let dir = tempfile::tempdir().unwrap();
        fn open<'a>(
            cx: &'a mut gpui::TestAppContext,
            dir: &std::path::Path,
        ) -> (Entity<Shell>, &'a mut gpui::VisualTestContext) {
            let preferences = Some(dir.to_owned());
            cx.add_window_view(move |window, cx| {
                let (actions, _) = mpsc::channel(1);
                let (_, updates) = mpsc::channel(1);
                Shell::new(window, cx, actions, updates, preferences)
            })
        }
        let (shell, window) = open(cx, dir.path());
        window.run_until_parked();
        let edge = point(px(sidebar::SIDEBAR_WIDTH), px(300.));
        let left = Some(gpui::MouseButton::Left);
        window.simulate_mouse_down(edge, gpui::MouseButton::Left, gpui::Modifiers::none());
        window.simulate_mouse_move(edge + point(px(60.), px(0.)), left, gpui::Modifiers::none());
        assert_eq!(window.read(|cx| shell.read(cx).sidebar_width()), 260.);
        // Far past the limit, then released over the page.
        let page = edge + point(px(600.), px(0.));
        window.simulate_mouse_move(page, left, gpui::Modifiers::none());
        window.simulate_mouse_up(page, gpui::MouseButton::Left, gpui::Modifiers::none());
        assert_eq!(window.read(|cx| shell.read(cx).sidebar_width()), 420.);
        window.read(|cx| assert!(shell.read(cx).error.is_none()));

        let (relaunched, window) = open(cx, dir.path());
        assert_eq!(
            window.read(|cx| relaunched.read(cx).sidebar_width()),
            420.,
            "the width survives a relaunch"
        );
        window.update(|_, cx| relaunched.update(cx, |shell, cx| shell.toggle_sidebar(cx)));
        assert_eq!(
            window.read(|cx| relaunched.read(cx).sidebar_width()),
            sidebar::RAIL_WIDTH,
            "a collapsed sidebar is a rail whatever its width"
        );
    }

    #[gpui::test]
    fn the_sidebar_rail_keeps_tabs_without_labels_or_sessions(cx: &mut gpui::TestAppContext) {
        cx.update(gpui_component::init);
        let (shell, cx) = cx.add_window_view(|window, cx| {
            let (actions, _) = mpsc::channel(1);
            let (_, updates) = mpsc::channel(1);
            let mut shell = Shell::new(window, cx, actions, updates, None);
            shell.frame.opened(Tab("own".into()));
            shell
        });
        for expanded in [true, false, true] {
            cx.run_until_parked();
            assert!(cx.debug_bounds("tab-own").is_some());
            assert_eq!(cx.debug_bounds("tab-label").is_some(), expanded);
            assert_eq!(cx.debug_bounds("sessions-section").is_some(), expanded);
            shell.update(cx, |shell, cx| shell.toggle_sidebar(cx));
        }
    }

    #[gpui::test]
    fn settings_row_accepts_clicks_beyond_the_icon(cx: &mut gpui::TestAppContext) {
        cx.update(gpui_component::init);
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path().to_owned();
        let (shell, cx) = cx.add_window_view(move |window, cx| {
            let (actions, _) = mpsc::channel(1);
            let (_, updates) = mpsc::channel(1);
            let mut shell = Shell::new(window, cx, actions, updates, Some(home.clone()));
            shell.use_agents_env(crate::agents::Env {
                path: home.clone().into_os_string(),
                link: home.join("clast-browser"),
                home,
                bundled: None,
            });
            shell
        });
        for width in [sidebar::SIDEBAR_WIDTH, sidebar::RAIL_WIDTH] {
            cx.run_until_parked();
            let y = cx.update(|window, _| window.viewport_size().height) - px(18.);
            cx.simulate_click(point(px(width - 10.), y), gpui::Modifiers::none());
            assert!(cx.read(|cx| shell.read(cx).settings_are_open()), "{width}");
            cx.run_until_parked();
            assert!(cx.debug_bounds("settings-Tabs").is_some());
            assert!(cx.debug_bounds("new-tab-hint").is_none());
            assert!(cx.debug_bounds("sessions-section").is_none());
            cx.simulate_click(point(px(10.), y), gpui::Modifiers::none());
            assert!(!cx.read(|cx| shell.read(cx).settings_are_open()));
            cx.run_until_parked();
            assert!(cx.debug_bounds("settings-Tabs").is_none());
            assert!(cx.debug_bounds("new-tab-hint").is_some());
            assert_eq!(
                cx.debug_bounds("sessions-section").is_some(),
                width == sidebar::SIDEBAR_WIDTH
            );
            cx.update(|_, cx| shell.update(cx, |shell, cx| shell.toggle_sidebar(cx)));
        }

        // While a check is running, keyboard navigation skips the busy
        // update row and reaches Back to tabs.
        cx.update(|window, cx| {
            shell.update(cx, |shell, cx| {
                shell.updates.update(cx, |updates, _| {
                    updates.installed = crate::update::Build::installed("0.1.0-alpha.2+633078a");
                    updates.start().unwrap();
                });
                assert!(shell.show_settings(window, cx));
            });
        });
        cx.run_until_parked();
        cx.update(|window, cx| {
            window.blur(cx);
            window.focus_next(cx);
            window.draw(cx).clear(cx);
        });
        let keystroke = gpui::Keystroke::parse("enter").unwrap();
        cx.simulate_event(gpui::KeyDownEvent {
            keystroke: keystroke.clone(),
            is_held: false,
            prefer_character_input: false,
        });
        cx.simulate_event(gpui::KeyUpEvent { keystroke });
        assert!(!cx.read(|cx| shell.read(cx).settings_are_open()));
    }

    #[gpui::test]
    fn shortcut_toggles_the_sidebar(cx: &mut gpui::TestAppContext) {
        cx.update(|cx| {
            gpui_component::init(cx);
            cx.bind_keys([KeyBinding::new(
                "ctrl-cmd-s",
                ToggleSidebar,
                Some("BrowserShell"),
            )]);
        });
        let (shell, cx) = cx.add_window_view(|window, cx| {
            let (actions, _) = mpsc::channel(1);
            let (_, updates) = mpsc::channel(1);
            Shell::new(window, cx, actions, updates, None)
        });
        cx.update(|window, cx| {
            let focus = shell.read(cx).focus.clone();
            focus.focus(window, cx);
        });
        cx.simulate_keystrokes("ctrl-cmd-s");
        assert!(cx.read(|cx| shell.read(cx).sidebar_collapsed));
    }

    #[gpui::test]
    fn rejected_workspace_can_request_a_fresh_one(cx: &mut gpui::TestAppContext) {
        cx.update(gpui_component::init);
        let (shell, cx) = cx.add_window_view(|window, cx| {
            let (actions, _) = mpsc::channel(1);
            let (_, updates) = mpsc::channel(1);
            Shell::new(window, cx, actions, updates, None)
        });
        let (retry, mut requested) = oneshot::channel();
        let reason = "Another Clast Browser window is using this workspace.";
        cx.update(|window, cx| {
            shell.update(cx, |shell, cx| {
                shell.update(Update::WorkspaceRejected(reason, Some(retry)), window, cx);
                assert_eq!(shell.error.as_deref(), Some(reason));
            });
        });
        cx.run_until_parked();
        assert!(cx.debug_bounds("open-fresh-workspace").is_some());
        // As after a message about a server's tab that is over.
        shell.update(cx, |shell, cx| {
            shell.error = None;
            cx.notify();
        });
        cx.run_until_parked();
        let button = cx.debug_bounds("open-fresh-workspace").unwrap().center();
        cx.simulate_click(button, gpui::Modifiers::none());
        assert!(cx.read(|cx| shell.read(cx).error.is_none()));
        assert_eq!(requested.try_recv(), Ok(()));
        assert!(cx.debug_bounds("open-fresh-workspace").is_none());
    }

    /// The window says that the service is away for as long as it is, and
    /// another failed try takes nothing from the person.
    #[gpui::test]
    #[cfg(debug_assertions)]
    fn a_window_without_its_service_offers_to_connect(cx: &mut gpui::TestAppContext) {
        cx.update(gpui_component::init);
        let (actions, mut commands) = mpsc::channel(8);
        let (shell, cx) = cx.add_window_view(|window, cx| {
            let (_, updates) = mpsc::channel(1);
            Shell::new(window, cx, actions, updates, None)
        });
        let mut frame = Frame::default();
        frame.opened(Tab("t1".into()));
        frame.usage = Some(clast_browser_sdk::Usage {
            loaded_tabs: 1,
            unloaded_tabs: 0,
            max_loaded_tabs: None,
        });
        let update = |cx: &mut gpui::VisualTestContext, update: Update| {
            cx.update(|window, cx| shell.update(cx, |shell, cx| shell.update(update, window, cx)));
            cx.run_until_parked();
        };
        update(cx, Update::Ready(frame.clone(), None, None, None));
        assert!(cx.debug_bounds("usage-dot").is_some());
        assert!(cx.debug_bounds("connect-now").is_none());

        update(cx, Update::Disconnected("stopped".into()));
        assert!(cx.debug_bounds("usage-dot").is_none());
        assert!(cx.debug_bounds("connect-now").is_some());
        shell.update(cx, |shell, _| shell.notes_visible = true);
        update(cx, Update::Disconnected("not found".into()));
        cx.read(|cx| {
            let shell = shell.read(cx);
            let error = shell.error.as_deref();
            assert_eq!(
                error,
                Some("Not connected to the browser service: not found")
            );
            assert!(shell.notes_visible, "what is open stays");
        });

        while commands.try_recv().is_ok() {}
        let button = cx.debug_bounds("connect-now").unwrap().center();
        cx.simulate_click(button, gpui::Modifiers::none());
        assert!(matches!(commands.try_recv(), Ok(Command::Connect)));
        assert!(cx.read(|cx| shell.read(cx).error.is_none()));
        assert!(cx.debug_bounds("connect-now").is_none());

        update(cx, Update::Disconnected("not found".into()));
        assert!(cx.debug_bounds("connect-now").is_some());
        update(cx, Update::Ready(frame, None, None, None));
        assert!(cx.read(|cx| shell.read(cx).error.is_none()));
        assert!(cx.debug_bounds("connect-now").is_none());

        // Nothing tries again once the connection's task is gone.
        drop(commands);
        update(cx, Update::Disconnected("panicked".into()));
        assert!(cx.debug_bounds("connect-now").is_none());
    }

    #[tokio::test]
    async fn a_window_connects_again_after_the_wait_or_when_asked_until_it_closes() {
        let (actions, commands) = mpsc::channel(8);
        actions.send(Command::Restart).await.unwrap();
        let soon = Duration::from_millis(1);
        let mut commands = connect_again(commands, soon).await.expect("waited");
        assert!(
            commands.try_recv().is_err(),
            "nothing for the old workspace"
        );

        let long = Duration::from_secs(3600);
        actions.send(Command::Settings).await.unwrap();
        actions.send(Command::Connect).await.unwrap();
        let commands = connect_again(commands, long).await.expect("asked");

        drop(actions);
        assert!(connect_again(commands, long).await.is_none());
    }

    #[test]
    fn a_restart_keeps_the_tabs_in_order_and_the_shown_one() {
        let mut tabs = Tabs::default();
        for (id, url) in [
            ("t1", "https://a.test/"),
            ("t2", "about:blank"),
            ("t3", "https://c.test/x"),
        ] {
            tabs.opened(Tab(id.into()));
            tabs.tab_mut(id).unwrap().url = url.into();
        }
        tabs.select(&Tab("t3".into()));
        assert_eq!(
            Reopen::of(&tabs),
            Reopen {
                urls: vec![
                    "https://a.test/".into(),
                    "about:blank".into(),
                    "https://c.test/x".into()
                ],
                active: Some(2),
            }
        );
        assert_eq!(Reopen::of(&Tabs::default()), Reopen::default());
    }

    /// Restart browser asks the drive loop once, says it is restarting
    /// until the window is connected again, and shows a refusal with the
    /// sessions it names.
    #[gpui::test]
    fn restart_browser_waits_for_the_service_and_shows_a_refusal(cx: &mut gpui::TestAppContext) {
        cx.update(gpui_component::init);
        let dir = tempfile::tempdir().unwrap();
        let (actions, mut commands) = mpsc::channel(8);
        let preferences = Some(dir.path().to_owned());
        let window = cx.add_window(move |window, cx| {
            let (_, updates) = mpsc::channel(1);
            Shell::new(window, cx, actions, updates, preferences)
        });
        window
            .update(cx, |shell, window, cx| {
                shell.connected = true;
                shell.toggle_settings(window, cx);
                assert!(matches!(commands.try_recv(), Ok(Command::Settings)));

                shell.restart_browser(cx);
                shell.restart_browser(cx);
                assert!(matches!(commands.try_recv(), Ok(Command::Restart)));
                assert!(commands.try_recv().is_err(), "one restart at a time");
                let view = shell.settings.as_ref().unwrap().view.clone();
                assert_eq!(view.read(cx).restart, Restart::Running);
                // A tab action now could reach the restarted service, whose
                // tab ids name other tabs.
                assert!(!shell.send(Action::Tab(TabCommand::Open(None)), cx));
                assert!(commands.try_recv().is_err());

                let refusal = "sessions keep the service running: w2".to_owned();
                shell.update(Update::RestartRefused(refusal.clone()), window, cx);
                assert_eq!(view.read(cx).restart, Restart::Refused(refusal));
                assert!(shell.connected, "a refusal keeps the connection");
                assert!(
                    shell.send(Action::Tab(TabCommand::Open(None)), cx),
                    "and the window acts again"
                );
                assert!(matches!(
                    commands.try_recv(),
                    Ok(Command::Browser(Action::Tab(TabCommand::Open(None))))
                ));

                let inspected = Tab("t2".into());
                shell.page.set_inspectable(&inspected, true).unwrap();
                assert!(shell.page.is_inspectable(&inspected));
                shell.restart_browser(cx);
                assert!(matches!(commands.try_recv(), Ok(Command::Restart)));
                shell.update(Update::Restarting, window, cx);
                assert!(!shell.connected);
                assert!(shell.error.is_none(), "restarting is not an error");
                assert!(
                    !shell.page.is_inspectable(&inspected),
                    "t2 names another page after the restart"
                );
                assert_eq!(view.read(cx).restart, Restart::Running);

                // A service that does not come back ends the restart with
                // its error, so the button works again.
                shell.update(Update::Disconnected("no service".into()), window, cx);
                assert_eq!(view.read(cx).restart, Restart::Idle);
                assert_eq!(shell.error.as_deref(), Some("no service"));
            })
            .unwrap();
    }

    #[gpui::test]
    fn full_action_queue_reports_the_dropped_action(cx: &mut gpui::TestAppContext) {
        cx.update(gpui_component::init);
        let (actions, mut commands) = mpsc::channel(1);
        let window = cx.add_window(|window, cx| {
            let (_, updates) = mpsc::channel(1);
            Shell::new(window, cx, actions, updates, None)
        });
        window
            .update(cx, |shell, _, cx| {
                shell.connected = true;
                assert!(shell.send(Action::Tab(TabCommand::Open(None)), cx));
                assert!(!shell.send(Action::Tab(TabCommand::Open(None)), cx));
                assert!(shell.error.as_deref().unwrap().contains("Try again"));
                assert!(matches!(
                    commands.try_recv(),
                    Ok(Command::Browser(Action::Tab(TabCommand::Open(None))))
                ));
                assert!(shell.send(Action::Tab(TabCommand::Open(None)), cx));
                assert!(shell.error.is_none());
            })
            .unwrap();
    }

    #[gpui::test]
    #[cfg(debug_assertions)]
    fn join_prompt_sends_allow_and_clears_when_the_request_ends(cx: &mut gpui::TestAppContext) {
        cx.update(gpui_component::init);
        let (actions, mut commands) = mpsc::channel(1);
        let (shell, cx) = cx.add_window_view(|window, cx| {
            let (_, updates) = mpsc::channel(1);
            Shell::new(window, cx, actions, updates, None)
        });
        assert!(cx.debug_bounds("allow-join").is_none());
        cx.update(|window, cx| {
            shell.update(cx, |shell, cx| {
                shell.connected = true;
                shell.update(
                    Update::Pairing(PairingUpdate::Requested {
                        request: 7,
                        name: "MCP agent".into(),
                        project: None,
                        own_space: false,
                        role: Default::default(),
                    }),
                    window,
                    cx,
                );
            });
        });
        cx.run_until_parked();
        let allow = cx.debug_bounds("allow-join").expect("join prompt appears");
        // A request with no project is offered only "this time".
        assert!(cx.debug_bounds("allow-join-project").is_none());
        cx.simulate_click(allow.center(), gpui::Modifiers::none());
        assert!(matches!(
            commands.try_recv(),
            Ok(Command::Pairing(PairingCommand::Ask(PairingAsk::Answer {
                request: 7,
                allow: true,
                scope: None,
                own_space: false,
                ..
            })))
        ));
        cx.update(|window, cx| {
            shell.update(cx, |shell, cx| {
                shell.update(Update::Pairing(PairingUpdate::Ended(7)), window, cx);
            });
        });
        cx.run_until_parked();
        assert!(cx.debug_bounds("allow-join").is_none());
    }

    /// #161: a site sign-in request shows its workspace, site and project;
    /// the answer goes to the profile host, and the prompt goes when the
    /// request does.
    #[gpui::test]
    fn every_interface_size_stays_in_a_narrow_window(cx: &mut gpui::TestAppContext) {
        cx.update(gpui_component::init);
        cx.update(theme::install);
        let dir = tempfile::tempdir().unwrap();
        save_interface_size(dir.path(), 150).unwrap();
        let preferences = Some(dir.path().to_owned());
        let (shell, cx) = cx.add_window_view(move |window, cx| {
            let (actions, _) = mpsc::channel(1);
            let (_, updates) = mpsc::channel(1);
            Shell::new(window, cx, actions, updates, preferences)
        });
        cx.simulate_resize(gpui::size(px(700.), px(640.)));
        cx.update(|window, cx| {
            window.set_rem_size(cx.theme().font_size);
            shell.update(cx, |shell, cx| {
                assert!(shell.show_settings(window, cx));
                shell.select_settings_section(crate::settings::Section::Appearance, cx);
            });
        });
        cx.run_until_parked();
        for selector in [
            "interface-size-80",
            "interface-size-90",
            "interface-size-100",
            "interface-size-110",
            "interface-size-125",
            "interface-size-150",
        ] {
            let button = cx.debug_bounds(selector).expect(selector);
            assert!(button.right() <= px(700.), "{selector}: {button:?}");
        }

        // The gauge has no room here, so its panel closes itself.
        cx.update(|window, cx| {
            shell.update(cx, |shell, cx| {
                shell.toggle_settings(window, cx);
                shell.toggle_usage(window, cx);
            });
        });
        cx.run_until_parked();
        assert!(cx.debug_bounds("usage-gauge").is_none());
        let close = cx.debug_bounds("close-usage").expect("a way to close");
        cx.simulate_click(close.center(), gpui::Modifiers::none());
        assert!(cx.debug_bounds("usage-details").is_none());
        cx.update(|_, cx| theme::set_interface_size(100, cx));
    }

    /// The question must stay readable when its buttons need the whole row.
    #[gpui::test]
    fn signin_prompt_keeps_its_question_at_the_largest_size(cx: &mut gpui::TestAppContext) {
        cx.update(gpui_component::init);
        cx.update(theme::install);
        let (shell, cx) = cx.add_window_view(|window, cx| {
            let (actions, _) = mpsc::channel(1);
            let (_, updates) = mpsc::channel(1);
            Shell::new(window, cx, actions, updates, None)
        });
        cx.simulate_resize(gpui::size(px(960.), px(640.)));
        cx.update(|window, cx| {
            theme::set_interface_size(150, cx);
            window.set_rem_size(cx.theme().font_size);
            shell.update(cx, |shell, cx| {
                shell.connected = true;
                let request = crate::ui::pairing::SigninRequest {
                    request: 4,
                    workspace: "w1".into(),
                    site: "example.com".into(),
                    project: Some("/work/app".to_owned()),
                    fill: None,
                };
                shell.update(
                    Update::Pairing(PairingUpdate::SigninRequests(vec![request])),
                    window,
                    cx,
                );
            });
        });
        cx.run_until_parked();
        let question = cx.debug_bounds("signin-project").expect("the prompt shows");
        assert!(question.size.width >= px(360.), "{question:?}");
        assert!(question.right() <= px(960.), "{question:?}");
        cx.update(|_, cx| theme::set_interface_size(100, cx));
    }

    #[gpui::test]
    #[cfg(debug_assertions)]
    fn signin_prompt_answers_the_request_it_shows(cx: &mut gpui::TestAppContext) {
        cx.update(gpui_component::init);
        let (actions, mut commands) = mpsc::channel(2);
        let (shell, cx) = cx.add_window_view(|window, cx| {
            let (_, updates) = mpsc::channel(1);
            Shell::new(window, cx, actions, updates, None)
        });
        let waiting = |request, project: Option<&str>| crate::ui::pairing::SigninRequest {
            request,
            workspace: "w1".into(),
            site: "example.com".into(),
            project: project.map(str::to_owned),
            fill: None,
        };
        cx.update(|window, cx| {
            shell.update(cx, |shell, cx| {
                shell.connected = true;
                let requests = vec![waiting(4, Some("/work/app")), waiting(5, None)];
                shell.update(
                    Update::Pairing(PairingUpdate::SigninRequests(requests)),
                    window,
                    cx,
                );
                assert_eq!(
                    shell.signin_request(cx),
                    Some((
                        "w1".to_owned(),
                        "example.com".to_owned(),
                        Some("/work/app".to_owned())
                    ))
                );
                shell.answer_signin(Some(SigninScope::Project), cx);
                shell.answer_signin(None, cx);
            });
        });
        // The prompt stays until the profile host takes the request away.
        assert!(matches!(
            commands.try_recv(),
            Ok(Command::Pairing(PairingCommand::Ask(
                PairingAsk::AnswerSignin {
                    request: 4,
                    scope: Some(SigninScope::Project),
                    username: None,
                }
            )))
        ));
        cx.update(|window, cx| {
            shell.update(cx, |shell, cx| {
                shell.update(
                    Update::Pairing(PairingUpdate::SigninRequests(vec![waiting(5, None)])),
                    window,
                    cx,
                );
                assert_eq!(shell.signin_request(cx).unwrap().2, None);
                shell.update(
                    Update::Pairing(PairingUpdate::SigninRequests(Vec::new())),
                    window,
                    cx,
                );
                assert_eq!(shell.signin_request(cx), None);
            });
        });
    }

    /// An in-process service whose profile host is the app's own `serve`,
    /// and the owner's connection to it.
    fn start_profile_host<E: clast_browser_engine::Engine>(
        dir: &std::path::Path,
        engine: E,
    ) -> (
        tokio::runtime::Runtime,
        Arc<clast_browser_service::Service>,
        Endpoint,
        clast_browser_sdk::Client,
    ) {
        let (runtime, service, endpoint) = start_test_service_with(dir, engine);
        service.set_auto_allow_join(false);
        let owner = runtime.block_on(async {
            let profile = endpoint.attach_profile().await.unwrap();
            // A refusal never reads the store.
            let store = StoreId::parse(&"1".repeat(32)).unwrap();
            tokio::spawn(site_signin::serve(profile, store));
            endpoint.journal().await.unwrap()
        });
        (runtime, service, endpoint, owner)
    }

    /// Shows in `window` the requests the profile host holds, as its
    /// connection does.
    fn show_requests(
        cx: &mut gpui::TestAppContext,
        window: gpui::WindowHandle<Shell>,
        runtime: &tokio::runtime::Runtime,
    ) {
        let mut waiting = site_signin::requests();
        let requests = runtime.block_on(async {
            let held = waiting.wait_for(|requests| !requests.is_empty());
            let held = tokio::time::timeout(std::time::Duration::from_secs(5), held).await;
            held.expect("the host holds the request").unwrap().clone()
        });
        window
            .update(cx, |shell, window, cx| {
                shell.connected = true;
                let update = Update::Pairing(PairingUpdate::SigninRequests(requests));
                shell.update(update, window, cx);
            })
            .unwrap();
    }

    /// Refuses at the window's prompt and hands the answer to the host, as
    /// the connection does.
    fn refuse(
        cx: &mut gpui::TestAppContext,
        window: gpui::WindowHandle<Shell>,
        commands: &mut mpsc::Receiver<Command>,
        runtime: &tokio::runtime::Runtime,
        endpoint: &Endpoint,
        owner: &mut clast_browser_sdk::Client,
    ) {
        window
            .update(cx, |shell, _, cx| shell.answer_signin(None, cx))
            .unwrap();
        let answer = std::iter::from_fn(|| commands.try_recv().ok())
            .find_map(|command| match command {
                Command::Pairing(answer @ PairingCommand::Ask(PairingAsk::AnswerSignin { .. })) => {
                    Some(answer)
                }
                _ => None,
            })
            .expect("the window answers the prompt");
        runtime.block_on(answer.run(owner, endpoint)).unwrap();
    }

    /// #161: the profile host passes a login fill's agent, site, project and
    /// saved logins to the prompt, which waits for the person. A refusal
    /// there reaches the agent, for a fill and for a site sign-in. One test,
    /// because the host's waiting requests are the process's.
    #[gpui::test]
    fn a_profile_hosts_prompt_waits_and_a_refusal_reaches_the_agent(cx: &mut gpui::TestAppContext) {
        use clast_browser_engine_fake::{CookieEngine, FakeJars, FakeLogins, LoginEngine};
        use clast_browser_sdk::{Client, ErrorCode, Event, LoginField};

        cx.update(gpui_component::init);
        let (actions, mut commands) = mpsc::channel(8);
        let window = cx.add_window(|window, cx| {
            let (_, updates) = mpsc::channel(1);
            Shell::new(window, cx, actions, updates, None)
        });

        let dir = tempfile::tempdir().unwrap();
        let logins = FakeLogins::default();
        logins.save("https://example.test", "example.test", "ada", "secret");
        let (runtime, _service, endpoint, mut owner) =
            start_profile_host(dir.path(), LoginEngine(logins));
        let (mut agent, tab, field) = runtime.block_on(async {
            let grant = owner.create_workspace().await.unwrap();
            let client = |token| Client::connect(&endpoint.socket, token);
            let mut host = client(&grant.host_token).await.unwrap();
            let joins = client(&grant.host_token).await.unwrap();
            let mut joins = joins.subscribe().await.unwrap();
            host.browser()
                .set_profile_joinable("Clast Browser")
                .await
                .unwrap();
            let (socket, workspace) = (endpoint.socket.clone(), grant.workspace);
            let joining = tokio::spawn(async move {
                let mut pairing = Client::pair(&socket).await.unwrap();
                pairing
                    .request_join_from(&workspace, "Fill agent", Some("/work/app"))
                    .await
                    .unwrap()
            });
            let request = loop {
                if let Some(Event::JoinRequested { request, .. }) = joins.next().await.unwrap() {
                    break request;
                }
            };
            host.browser()
                .allow_join(request, JoinScope::ThisTime)
                .await
                .unwrap();
            let mut agent = client(&joining.await.unwrap().token).await.unwrap();
            let page = "https://example.test/login";
            let tab = agent.open_tab(Some(page)).await.unwrap();
            let text = agent.snapshot(&tab).await.unwrap().content.text;
            let field = text.split("[ref=").nth(1).unwrap();
            let field = field.split(']').next().unwrap().to_owned();
            (agent, tab, field)
        });
        let filling = runtime.spawn(async move { agent.signin().fill_login(&tab, &field).await });
        show_requests(cx, window, &runtime);
        let shown = window
            .update(cx, |shell, _, cx| shell.login_fill_request(cx))
            .unwrap();
        assert_eq!(
            shown,
            Some(LoginFillPrompt {
                agent: "Fill agent".into(),
                site: "example.test".into(),
                project: Some("/work/app".into()),
                usernames: vec!["ada".into()],
                approved: None,
                field: LoginField::Password,
            })
        );
        assert!(!filling.is_finished(), "the fill was answered unasked");
        refuse(cx, window, &mut commands, &runtime, &endpoint, &mut owner);
        let refused = runtime.block_on(filling).unwrap().unwrap_err();
        assert_eq!(refused.code(), Some(ErrorCode::SigninDenied));
        // Ends the first host before the next registers.
        drop(runtime);

        // A site sign-in needs an engine that copies cookies.
        let dir = tempfile::tempdir().unwrap();
        let (runtime, _service, endpoint, mut owner) =
            start_profile_host(dir.path(), CookieEngine(FakeJars::default()));
        let (workspace, mut agent) = runtime.block_on(async {
            let grant = owner.create_workspace().await.unwrap();
            let agent = Client::connect(&endpoint.socket, &grant.token).await;
            (grant.workspace, agent.unwrap())
        });
        let asking = runtime.spawn(async move {
            agent
                .signin()
                .request_site_signin("example.test", None)
                .await
        });
        show_requests(cx, window, &runtime);
        let shown = window
            .update(cx, |shell, _, cx| shell.signin_request(cx))
            .unwrap();
        assert_eq!(shown, Some((workspace, "example.test".to_owned(), None)));
        assert!(!asking.is_finished(), "the request was answered unasked");
        refuse(cx, window, &mut commands, &runtime, &endpoint, &mut owner);
        let denied = runtime.block_on(asking).unwrap().unwrap_err();
        assert_eq!(denied.code(), Some(ErrorCode::SigninDenied));
    }

    /// #105: the prompt shows the reported project and offers to approve
    /// it for good.
    #[gpui::test]
    #[cfg(debug_assertions)]
    fn join_prompt_shows_the_project_and_approves_it_always(cx: &mut gpui::TestAppContext) {
        cx.update(gpui_component::init);
        let (actions, mut commands) = mpsc::channel(1);
        let (shell, cx) = cx.add_window_view(|window, cx| {
            let (_, updates) = mpsc::channel(1);
            Shell::new(window, cx, actions, updates, None)
        });
        cx.update(|window, cx| {
            shell.update(cx, |shell, cx| {
                shell.connected = true;
                shell.update(Update::Pairing(PairingUpdate::Profile(true)), window, cx);
                let requested = PairingUpdate::Requested {
                    request: 8,
                    name: "MCP agent".into(),
                    project: Some("/work/app".into()),
                    own_space: false,
                    role: Default::default(),
                };
                shell.update(Update::Pairing(requested), window, cx);
            });
        });
        cx.run_until_parked();
        assert!(cx.debug_bounds("join-project").is_some());
        // #21: the person puts the agent in its project's own space, which
        // needs macOS 14.
        let space = cx.debug_bounds("join-space");
        let offered = space.is_some();
        assert_eq!(offered, profile::available());
        if let Some(space) = space {
            cx.simulate_click(space.center(), gpui::Modifiers::none());
            cx.run_until_parked();
        }
        let always = cx
            .debug_bounds("allow-join-project")
            .expect("a request with a project can be approved for it");
        cx.simulate_click(always.center(), gpui::Modifiers::none());
        assert!(matches!(
            commands.try_recv(),
            Ok(Command::Pairing(PairingCommand::Ask(PairingAsk::Answer {
                request: 8,
                allow: true,
                scope: Some(JoinScope::Project),
                own_space,
                ..
            }))) if own_space == offered
        ));
    }

    #[gpui::test]
    fn a_first_paired_tab_on_an_unavailable_window_does_not_select_later_tabs(
        cx: &mut gpui::TestAppContext,
    ) {
        cx.update(gpui_component::init);
        let (actions, mut commands) = mpsc::channel(4);
        let (shell, cx) = cx.add_window_view(|window, cx| {
            let (_, updates) = mpsc::channel(1);
            Shell::new(window, cx, actions, updates, None)
        });
        cx.update(|window, cx| {
            shell.update(cx, |shell, cx| {
                shell.workspace = Some("workspace".into());
                shell.frame.opened(Tab("original".into()));
                let mut frame = shell.frame.clone();
                for tab in ["first", "second"] {
                    let tab = Tab(tab.into());
                    frame.opened(tab.clone());
                    shell.update(Update::Changed(frame.clone()), window, cx);
                    shell.update(
                        Update::PairedTabOpened {
                            tab,
                            grant: "grant".into(),
                            name: "MCP agent".into(),
                        },
                        window,
                        cx,
                    );
                }
                assert_eq!(shell.frame.tabs().len(), 3);
                assert_eq!(shell.frame.active().unwrap().tab.0, "original");
                assert_eq!(
                    shell.agent_tabs.opened(
                        "grant".into(),
                        AgentOpen::ShowInactive,
                        WindowVisibility::Hidden
                    ),
                    None
                );
            });
        });
        assert!(commands.try_recv().is_err(), "no selection was queued");
    }

    #[gpui::test]
    #[cfg(debug_assertions)]
    fn usage_gauge_opens_from_keyboard_and_stops_detail_reads_on_escape(
        cx: &mut gpui::TestAppContext,
    ) {
        cx.update(gpui_component::init);
        cx.update(bind_keys);
        let (actions, mut commands) = mpsc::channel(16);
        let (shell, cx) = cx.add_window_view(|window, cx| {
            let (_, updates) = mpsc::channel(1);
            Shell::new(window, cx, actions, updates, None)
        });
        cx.run_until_parked();
        cx.update(|window, cx| {
            shell.update(cx, |shell, cx| {
                shell.connected = true;
                shell.focus.focus(window, cx);
            })
        });
        let gauge_width = cx.debug_bounds("usage-gauge").unwrap().size.width;
        assert_eq!(gauge_width, px(76.));
        assert!(cx.debug_bounds("usage-details").is_none());
        cx.simulate_keystrokes("cmd-alt-u");
        cx.run_until_parked();
        assert!(cx.debug_bounds("usage-details").is_some());
        for (key, selector) in [
            ("2", "usage-Memory"),
            ("3", "usage-Both"),
            ("h", "usage-history"),
            ("r", "usage-CPU"),
        ] {
            cx.simulate_keystrokes(key);
            cx.run_until_parked();
            assert!(cx.debug_bounds(selector).is_some(), "{selector}");
            assert_eq!(
                cx.debug_bounds("usage-gauge").unwrap().size.width,
                gauge_width
            );
        }
        assert!(cx.debug_bounds("usage-history").is_none());
        assert!(matches!(
            commands.try_recv(),
            Ok(Command::Sessions(SessionCommand::Stats))
        ));
        cx.simulate_keystrokes("escape");
        cx.run_until_parked();
        assert!(cx.debug_bounds("usage-details").is_none());
        cx.read(|cx| shell.read(cx).refresh_sessions());
        assert!(matches!(
            commands.try_recv(),
            Ok(Command::Sessions(SessionCommand::Refresh))
        ));
        assert!(commands.try_recv().is_err());
        cx.simulate_keystrokes("cmd-alt-u");
        cx.run_until_parked();
        cx.update(|window, cx| {
            shell.update(cx, |shell, cx| {
                assert!(shell.usage.view.focus_handle(cx).is_focused(window));
                shell.update(Update::Disconnected("Offline".into()), window, cx);
                assert!(shell.focus.is_focused(window));
            })
        });
    }

    #[gpui::test]
    #[cfg(debug_assertions)]
    fn activity_panel_opens_and_polls_only_while_open(cx: &mut gpui::TestAppContext) {
        cx.update(gpui_component::init);
        let (shell, cx) = cx.add_window_view(|window, cx| {
            let (actions, _) = mpsc::channel(1);
            let (_, updates) = mpsc::channel(1);
            Shell::new(window, cx, actions, updates, None)
        });
        cx.run_until_parked();
        assert!(cx.debug_bounds("activity-panel").is_none(), "starts hidden");
        cx.update(|_, cx| shell.update(cx, |shell, cx| shell.show_activity(true, cx)));
        cx.run_until_parked();
        assert!(cx.debug_bounds("activity-panel").is_some());
        assert!(
            cx.debug_bounds("activity-empty").is_some(),
            "no host, no actions"
        );
        cx.update(|_, cx| {
            shell.update(cx, |shell, _| assert!(shell.activity.is_polling()));
        });
        cx.update(|_, cx| shell.update(cx, |shell, cx| shell.show_activity(false, cx)));
        cx.run_until_parked();
        assert!(cx.debug_bounds("activity-panel").is_none());
        cx.update(|_, cx| {
            shell.update(cx, |shell, _| assert!(!shell.activity.is_polling()));
        });
    }

    #[gpui::test]
    #[cfg(debug_assertions)]
    fn an_agent_that_joined_unasked_shows_a_notice_that_clears(cx: &mut gpui::TestAppContext) {
        cx.update(gpui_component::init);
        let (actions, mut commands) = mpsc::channel(1);
        let (shell, cx) = cx.add_window_view(|window, cx| {
            let (_, updates) = mpsc::channel(1);
            Shell::new(window, cx, actions, updates, None)
        });
        cx.update(|window, cx| {
            shell.update(cx, |shell, cx| {
                shell.connected = true;
                let view = shell.pairing.view.clone();
                view.update(cx, |view, cx| view.show_grants(cx));
                let joined = PairingUpdate::Joined {
                    name: "MCP agent".into(),
                    project: None,
                    own_space: false,
                };
                shell.update(Update::Pairing(joined), window, cx);
            });
        });
        cx.run_until_parked();
        assert!(cx.debug_bounds("joined-notice").is_some());
        assert!(cx.debug_bounds("allow-join").is_none(), "nothing to answer");
        assert!(
            matches!(
                commands.try_recv(),
                Ok(Command::Pairing(PairingCommand::Ask(
                    PairingAsk::ListGrants
                )))
            ),
            "the open approved-agents list refreshes"
        );
        cx.executor()
            .advance_clock(crate::ui::pairing::JOINED_NOTICE_FOR);
        cx.run_until_parked();
        assert!(cx.debug_bounds("joined-notice").is_none());
    }

    fn tab_agent(glyph: &str) -> clast_browser_sdk::TabAgent {
        clast_browser_sdk::TabAgent {
            grant: format!("grant-{glyph}"),
            name: "Shared tab agent".into(),
            mark: clast_browser_sdk::AgentMark {
                color: 1,
                glyph: glyph.into(),
            },
        }
    }

    /// #193: only the tab a joined agent used shows its chip, in the sidebar
    /// and in the rail, and its tooltip names the agent.
    #[gpui::test]
    #[cfg(debug_assertions)]
    fn tab_rows_show_only_the_joined_agents_that_used_them(cx: &mut gpui::TestAppContext) {
        cx.update(gpui_component::init);
        let (shell, cx) = cx.add_window_view(|window, cx| {
            let (actions, _) = mpsc::channel(1);
            let (_, updates) = mpsc::channel(1);
            Shell::new(window, cx, actions, updates, None)
        });
        let mut frame = Frame::default();
        frame.opened(Tab("yours".into()));
        for (tab, grant, color, glyph) in [("t1", "g1", 6, "CC"), ("t2", "g2", 7, "CL")] {
            frame.opened(Tab(tab.into()));
            frame.apply(&Event::TabAgent {
                tab: tab.into(),
                agent: Some(clast_browser_sdk::TabAgent {
                    grant: grant.into(),
                    name: "Claude Code".into(),
                    mark: clast_browser_sdk::AgentMark {
                        color,
                        glyph: glyph.into(),
                    },
                }),
            });
        }
        for collapsed in [false, true] {
            cx.update(|window, cx| {
                shell.update(cx, |shell, cx| {
                    shell.sidebar_collapsed = collapsed;
                    shell.update(Update::Changed(frame.clone()), window, cx);
                });
            });
            cx.run_until_parked();
            assert!(cx.debug_bounds("tab-agent-t1").is_some());
            assert!(cx.debug_bounds("tab-agent-t2").is_some());
            assert!(cx.debug_bounds("tab-agent-yours").is_none());
        }
        let tooltips = cx.read(|cx| {
            let tabs = shell.read(cx).frame.tabs();
            let marks: Vec<_> = tabs
                .iter()
                .filter_map(|tab| tab.agent.as_ref())
                .map(|agent| {
                    (
                        agent.grant.as_str(),
                        agent.mark.color,
                        agent.mark.glyph.as_str(),
                    )
                })
                .collect();
            assert_eq!(marks, [("g1", 6, "CC"), ("g2", 7, "CL")]);
            let tooltip = |tab| crate::ui::tabs::tab_tooltip(tab, None, &"Page".into(), false);
            tabs.iter().map(tooltip).collect::<Vec<_>>()
        });
        assert_eq!(
            tooltips,
            [
                "Page",
                "Page (used by Claude Code [CC])",
                "Page (used by Claude Code [CL])"
            ]
        );

        // #782: a second agent has t1 from a code. The rail has room for one.
        let codes: Vec<_> = ["SA", "SB"].map(tab_agent).into();
        let row = frame.tabs.tab_mut("t1").unwrap();
        (row.agent, row.shared_with) = (codes.last().cloned(), codes);
        let tooltip = crate::ui::tabs::tab_tooltip(row, None, &"Page".into(), false);
        assert_eq!(
            tooltip,
            "Page (used by Shared tab agent [SA] and Shared tab agent [SB])"
        );
        for collapsed in [false, true] {
            cx.update(|window, cx| {
                shell.update(cx, |shell, cx| {
                    shell.sidebar_collapsed = collapsed;
                    shell.update(Update::Changed(frame.clone()), window, cx);
                });
            });
            cx.run_until_parked();
            assert!(cx.debug_bounds("tab-agent-t1").is_some());
            assert_eq!(cx.debug_bounds("tab-agent-t1-1").is_some(), !collapsed);
            assert!(cx.debug_bounds("tab-agent-t1-2").is_none());
        }
        for tab in ["t1", "t2"] {
            frame.apply(&Event::TabClosed { tab: tab.into() });
        }
        cx.update(|window, cx| {
            shell.update(cx, |shell, cx| {
                shell.update(Update::Changed(frame), window, cx)
            });
        });
        cx.run_until_parked();
        assert!(cx.debug_bounds("tab-agent-t1").is_none());
        assert!(cx.debug_bounds("tab-agent-t2").is_none());
        cx.read(|cx| {
            let tabs = shell.read(cx).frame.tabs();
            assert_eq!(tabs.len(), 1);
            assert_eq!(tabs[0].tab.0, "yours");
            assert!(tabs[0].agent.is_none());
        });
    }

    #[gpui::test]
    fn home_keeps_a_draft_when_the_underlying_tab_closes(cx: &mut gpui::TestAppContext) {
        cx.update(gpui_component::init);
        let (actions, _commands) = mpsc::channel(16);
        let window = cx.add_window(move |window, cx| {
            let (_, updates) = mpsc::channel(1);
            Shell::new(window, cx, actions, updates, None)
        });
        window
            .update(cx, |shell, window, cx| {
                shell.connected = true;
                let mut frame = Frame::default();
                for id in ["one", "two"] {
                    frame.apply(&Event::TabOpened {
                        tab: id.into(),
                        identity: None,
                    });
                }
                shell.update(Update::Selected(frame.clone()), window, cx);
                shell.show_home(window, cx);
                shell
                    .own_address_input(cx)
                    .update(cx, |state, cx| state.set_value("draft", window, cx));
                for id in ["one", "two"] {
                    assert_eq!(frame.active().unwrap().tab.0, id);
                    frame.apply(&Event::TabClosed { tab: id.into() });
                    shell.update(Update::Changed(frame.clone()), window, cx);
                    assert!(shell.home_visible());
                    assert_eq!(
                        shell.own_address_input(cx).read(cx).value().as_ref(),
                        "draft"
                    );
                }
                assert!(shell.frame.tabs().is_empty());
            })
            .unwrap();
    }

    #[gpui::test]
    fn home_keeps_the_first_draft_when_an_agent_opens_a_tab(cx: &mut gpui::TestAppContext) {
        cx.update(gpui_component::init);
        for event_first in [false, true] {
            let (actions, _commands) = mpsc::channel(16);
            let window = cx.add_window(move |window, cx| {
                let (_, updates) = mpsc::channel(1);
                Shell::new(window, cx, actions, updates, None)
            });
            window
                .update(cx, |shell, window, cx| {
                    shell.connected = true;
                    shell.show_home(window, cx);
                    shell
                        .own_address_input(cx)
                        .update(cx, |state, cx| state.set_value("draft", window, cx));
                    let mut frame = Frame::default();
                    frame.apply(&Event::TabOpened {
                        tab: "agent".into(),
                        identity: None,
                    });
                    if event_first {
                        shell.update(Update::Changed(frame.clone()), window, cx);
                    }
                    shell.update(
                        Update::OpenedByAgent {
                            frame: frame.clone(),
                            show: false,
                        },
                        window,
                        cx,
                    );
                    shell.update(Update::Changed(frame.clone()), window, cx);
                    assert!(shell.home_visible());
                    assert_eq!(
                        shell.own_address_input(cx).read(cx).value().as_ref(),
                        "draft"
                    );
                    assert_eq!(shell.frame.tabs().len(), 1);
                    shell.update(Update::Selected(frame), window, cx);
                    assert!(!shell.home_visible());
                })
                .unwrap();
        }
    }

    #[gpui::test]
    fn home_refreshes_discovery_on_each_explicit_request(cx: &mut gpui::TestAppContext) {
        cx.update(gpui_component::init);
        let (actions, mut commands) = mpsc::channel(16);
        let window = cx.add_window(move |window, cx| {
            let (_, updates) = mpsc::channel(1);
            Shell::new(window, cx, actions, updates, None)
        });
        window
            .update(cx, |shell, window, cx| {
                shell.connected = true;
                for _ in 0..2 {
                    shell.show_home(window, cx);
                    assert!(matches!(commands.try_recv(), Ok(Command::Discover)));
                    assert!(shell.frame.tabs().is_empty());
                }
            })
            .unwrap();
    }

    #[gpui::test]
    fn home_defers_opening_until_submission(cx: &mut gpui::TestAppContext) {
        cx.update(gpui_component::init);
        let (actions, mut commands) = mpsc::channel(16);
        let window = cx.add_window(move |window, cx| {
            let (_, updates) = mpsc::channel(1);
            Shell::new(window, cx, actions, updates, None)
        });
        window
            .update(cx, |shell, window, cx| {
                shell.connected = true;
                shell.show_home(window, cx);
                assert!(!shell.home_key("escape", window, cx));
                let mut frame = Frame::default();
                for id in ["one", "two"] {
                    frame.apply(&Event::TabOpened {
                        tab: id.into(),
                        identity: None,
                    });
                }
                shell.update(Update::Changed(frame), window, cx);
                let prior = shell.frame.active().unwrap().tab.clone();
                shell.show_home(window, cx);
                shell.show_home(window, cx);
                assert!(shell.own_page().is_none());
                shell.leave_home(window, cx);
                assert_eq!(shell.own_page().unwrap().tab, prior);
                shell.show_home(window, cx);
                shell.own_address_input(cx).update(cx, |state, cx| {
                    state.set_value("localhost:3000", window, cx)
                });
                shell.update(
                    Update::OpenedByAgent {
                        frame: shell.frame.clone(),
                        show: false,
                    },
                    window,
                    cx,
                );
                assert!(shell.home_visible());
                assert_eq!(
                    shell.own_address_input(cx).read(cx).value().as_ref(),
                    "localhost:3000"
                );
                shell.submit_address(window, cx);
                shell.submit_address(window, cx);
                assert_eq!(shell.frame.tabs().len(), 2);
                let mut destination = shell.frame.clone();
                destination.apply(&Event::TabOpened {
                    tab: "destination".into(),
                    identity: None,
                });
                destination.tabs.select(&Tab("destination".into()));
                shell.update(Update::Finished(destination, None), window, cx);
                assert!(!shell.address_has_focus(window, cx));
                assert!(shell.focus_page_on_mount);
            })
            .unwrap();
        let mut opened = Vec::new();
        while let Ok(command) = commands.try_recv() {
            if let Command::Browser(action) = command {
                match action {
                    Action::Tab(TabCommand::Open(Some(url))) => opened.push(url),
                    Action::Tab(TabCommand::Open(None)) | Action::Tab(TabCommand::Load(..)) => {
                        panic!("unexpected navigation")
                    }
                    _ => {}
                }
            }
        }
        assert_eq!(opened, ["http://localhost:3000/"]);
    }

    #[gpui::test]
    #[cfg(debug_assertions)]
    fn home_list_aligns_urls_across_mixed_worktrees_and_statuses(cx: &mut gpui::TestAppContext) {
        use clast_browser_sdk::{DevServer, DevServerProject};
        cx.update(gpui_component::init);
        let (actions, _commands) = mpsc::channel(8);
        let (shell, cx) = cx.add_window_view(|window, cx| {
            let (_, updates) = mpsc::channel(1);
            Shell::new(window, cx, actions, updates, None)
        });
        cx.update(|window, cx| {
            shell.update(cx, |shell, cx| {
                shell.connected = true;
                let servers = (0..3)
                    .map(|i| DevServer {
                        label: format!("Site {i}"),
                        url: format!("http://localhost:300{i}"),
                        up: i != 2,
                        reported_worktree: (i == 0).then(|| "/projects/orchard".into()),
                    })
                    .collect();
                shell.frame.dev_servers = DevServers::Available(vec![DevServerProject {
                    project: None,
                    servers,
                }]);
                shell.show_home(window, cx);
                choose_list(shell, cx);
            });
        });
        cx.run_until_parked();
        let first = cx.debug_bounds("home-url-0").unwrap();
        for id in ["home-url-1", "home-url-2"] {
            let row = cx.debug_bounds(id).unwrap();
            assert_eq!(row.origin.x, first.origin.x);
            assert_eq!(row.size.width, first.size.width);
        }
        cx.simulate_input("Site 1");
        cx.run_until_parked();
        assert!(cx.debug_bounds("home-url-0").is_some());
        assert!(cx.debug_bounds("home-url-1").is_none());
    }

    #[gpui::test]
    #[cfg(debug_assertions)]
    fn home_opens_a_clicked_site_and_starts_over_without_a_mark(cx: &mut gpui::TestAppContext) {
        use clast_browser_sdk::{DevServer, DevServerProject};
        cx.update(gpui_component::init);
        let (actions, mut commands) = mpsc::channel(8);
        let (shell, cx) = cx.add_window_view(|window, cx| {
            let (_, updates) = mpsc::channel(1);
            Shell::new(window, cx, actions, updates, None)
        });
        cx.update(|window, cx| {
            shell.update(cx, |shell, cx| {
                shell.connected = true;
                shell.frame.dev_servers = DevServers::Available(vec![DevServerProject {
                    project: None,
                    servers: vec![DevServer {
                        label: "Orchard".into(),
                        url: "http://localhost:3000/".into(),
                        up: true,
                        reported_worktree: None,
                    }],
                }]);
                shell.show_home(window, cx);
            });
        });
        cx.run_until_parked();
        cx.update(|window, cx| {
            shell.update(cx, |shell, cx| {
                assert!(shell.home_key("down", window, cx));
                assert!(shell.selected_site(cx).is_some());
                shell.show_home(window, cx);
                assert_eq!(shell.selected_site(cx), None);
            });
        });
        cx.run_until_parked();
        let site = cx.debug_bounds("home-url-0").unwrap().center();
        cx.simulate_click(site, gpui::Modifiers::none());
        let mut opened = Vec::new();
        while let Ok(command) = commands.try_recv() {
            if let Command::Browser(Action::Tab(TabCommand::Open(url))) = command {
                opened.push(url);
            }
        }
        assert_eq!(opened, [Some("http://localhost:3000/".into())]);
    }

    #[gpui::test]
    fn home_reopens_in_list_mode_and_submits_once_to_chromium(cx: &mut gpui::TestAppContext) {
        cx.update(gpui_component::init);
        let dir = tempfile::tempdir().unwrap();
        clast_browser_sdk::settings::set(dir.path(), "newtab.engine", "chromium").unwrap();
        let runtime = tokio::runtime::Runtime::new().unwrap();
        for launch in 0..2 {
            let preferences = dir.path().to_owned();
            let (actions, _commands) = mpsc::channel(16);
            let window = cx.add_window(move |window, cx| {
                let (_, updates) = mpsc::channel(1);
                Shell::new(window, cx, actions, updates, Some(preferences))
            });
            let (requests, mut received) = mpsc::channel(8);
            window
                .update(cx, |shell, window, cx| {
                    shell.connected = true;
                    shell
                        .personal
                        .connect((requests, runtime.spawn(async {})), cx);
                    shell.show_home(window, cx);
                    if launch == 0 {
                        assert_eq!(shell.home_ui.view.read(cx).layout(), Layout::Grid);
                        choose_list(shell, cx);
                        return;
                    }
                    shell.show_home(window, cx);
                    assert_eq!(shell.home_ui.view.read(cx).layout(), Layout::List);
                    shell.own_address_input(cx).update(cx, |state, cx| {
                        state.set_value("localhost:3000", window, cx)
                    });
                    shell.submit_address(window, cx);
                    shell.submit_address(window, cx);
                })
                .unwrap();
            if launch == 1 {
                assert!(
                    matches!(received.try_recv(), Ok(personal::Request::Tab(TabCommand::Open(Some(url)))) if url == "http://localhost:3000/")
                );
            }
            assert!(received.try_recv().is_err());
        }
    }

    #[gpui::test]
    fn home_filters_duplicate_titles_and_skips_stopped_servers(cx: &mut gpui::TestAppContext) {
        use clast_browser_sdk::{DevServer, DevServerProject};
        cx.update(gpui_component::init);
        let (actions, mut commands) = mpsc::channel(16);
        let window = cx.add_window(move |window, cx| {
            let (_, updates) = mpsc::channel(1);
            Shell::new(window, cx, actions, updates, None)
        });
        window
            .update(cx, |shell, window, cx| {
                shell.connected = true;
                let mut frame = Frame::default();
                let mut servers = Vec::new();
                for port in 3000..3003 {
                    let url = format!("http://localhost:{port}/");
                    frame.opened(Tab(port.to_string()));
                    let tab = frame.tabs.tabs_mut().last_mut().unwrap();
                    tab.title = "Atlas".into();
                    tab.url = url.clone();
                    tab.loading = false;
                    servers.push(DevServer {
                        label: port.to_string(),
                        url,
                        up: port != 3000,
                        reported_worktree: None,
                    });
                }
                frame.dev_servers = DevServers::Available(vec![DevServerProject {
                    project: None,
                    servers,
                }]);
                shell.update(Update::Changed(frame), window, cx);
                shell.show_home(window, cx);
                shell
                    .own_address_input(cx)
                    .update(cx, |state, cx| state.set_value("ATLAS", window, cx));
            })
            .unwrap();
        window
            .update(cx, |shell, window, cx| {
                assert!(shell.home_key("down", window, cx));
                assert_eq!(
                    shell.selected_site(cx).as_deref(),
                    Some("http://localhost:3001/")
                );
                shell.focus.focus(window, cx);
                choose_list(shell, cx);
            })
            .unwrap();
        window
            .update(cx, |shell, window, cx| {
                assert!(shell.address_has_focus(window, cx));
                assert_eq!(shell.address_text(cx).as_ref(), "ATLAS");
                shell.home_key("down", window, cx);
                shell.submit_address(window, cx);
            })
            .unwrap();
        let mut urls = Vec::new();
        let mut discoveries = 0;
        while let Ok(command) = commands.try_recv() {
            match command {
                Command::Browser(Action::Tab(TabCommand::Open(Some(url)))) => urls.push(url),
                Command::Discover => discoveries += 1,
                _ => {}
            }
        }
        assert_eq!(discoveries, 1);
        assert_eq!(urls, ["http://localhost:3002/"]);
    }

    /// #96: a query opens the results page of the engine `settings.toml`
    /// names at the time, an address opens itself, and an invalid address
    /// stays local.
    #[gpui::test]
    fn the_address_bar_searches_with_the_chosen_engine(cx: &mut gpui::TestAppContext) {
        cx.update(gpui_component::init);
        let dir = tempfile::tempdir().unwrap();
        let state = dir.path().to_owned();
        let preferences = Some(state.clone());
        let (actions, mut commands) = mpsc::channel(8);
        let window = cx.add_window(move |window, cx| {
            let (_, updates) = mpsc::channel(1);
            Shell::new(window, cx, actions, updates, preferences)
        });
        let submit = |text: &'static str, cx: &mut gpui::TestAppContext| {
            window
                .update(cx, |shell, window, cx| {
                    shell
                        .own_address_input(cx)
                        .update(cx, |state, cx| state.set_value(text, window, cx));
                    shell.submit_address(window, cx);
                    shell.error.take()
                })
                .unwrap()
        };
        window
            .update(cx, |shell, window, cx| {
                shell.connected = true;
                let mut frame = Frame::default();
                frame.apply(&Event::TabOpened {
                    tab: "t1".into(),
                    identity: None,
                });
                shell.update(Update::Changed(frame), window, cx);
            })
            .unwrap();

        assert_eq!(submit("rust borrow checker", cx), None);
        clast_browser_sdk::settings::set(&state, "search.engine", "duckduckgo").unwrap();
        assert_eq!(submit("rust borrow checker", cx), None);
        assert_eq!(submit("localhost:3000", cx), None);
        assert_eq!(
            submit("file:///x", cx).as_deref(),
            Some("Enter an HTTP or HTTPS address.")
        );

        let mut opened = Vec::new();
        while let Ok(command) = commands.try_recv() {
            if let Command::Browser(Action::Tab(TabCommand::Load(tab, Load::Address(url)))) =
                command
            {
                assert_eq!(tab.0, "t1");
                opened.push(url);
            }
        }
        assert_eq!(
            opened,
            [
                "https://www.google.com/search?q=rust%20borrow%20checker",
                "https://duckduckgo.com/?q=rust%20borrow%20checker",
                "http://localhost:3000/",
            ]
        );
    }

    #[gpui::test]
    fn edits_cancel_earlier_address_history_reads(cx: &mut gpui::TestAppContext) {
        cx.update(gpui_component::init);
        let (actions, mut commands) = mpsc::channel(8);
        let window = cx.add_window(move |window, cx| {
            let (_, updates) = mpsc::channel(1);
            Shell::new(window, cx, actions, updates, None)
        });
        window
            .update(cx, |shell, window, cx| {
                shell.connected = true;
                let mut frame = Frame::default();
                frame.apply(&Event::TabOpened {
                    tab: "t1".into(),
                    identity: None,
                });
                shell.update(Update::Changed(frame), window, cx);
                shell.focus_address(window, cx);
            })
            .unwrap();
        cx.run_until_parked();

        let edit = |text: &str, cx: &mut gpui::TestAppContext| {
            window
                .update(cx, |shell, window, cx| {
                    shell.own_address_input(cx).update(cx, |state, cx| {
                        state.select_all(window, cx);
                        state.replace_text_in_range(None, text, window, cx);
                    });
                })
                .unwrap();
            cx.run_until_parked();
        };
        let next_read = |commands: &mut mpsc::Receiver<Command>| {
            std::iter::from_fn(|| commands.try_recv().ok()).find_map(|command| match command {
                Command::History {
                    text,
                    reply: HistoryReply::Suggestions(reply),
                    ..
                } => Some((text, reply)),
                _ => None,
            })
        };
        edit("atlas", cx);
        cx.executor().advance_clock(crate::suggest::DEBOUNCE);
        cx.run_until_parked();
        let (text, old) = next_read(&mut commands).expect("an address edit should read history");
        assert_eq!(text.as_deref(), Some("atlas"));
        edit("at", cx);
        edit("atlas", cx);
        assert!(old.is_closed(), "the same text starts a new read");
        cx.executor().advance_clock(crate::suggest::DEBOUNCE);
        cx.run_until_parked();
        let (text, current) = next_read(&mut commands).expect("the last edit should read history");
        assert_eq!(text.as_deref(), Some("atlas"));
        assert!(
            next_read(&mut commands).is_none(),
            "intermediate edits are debounced"
        );
        edit("", cx);
        assert!(current.is_closed(), "blank text cancels the read");
    }

    #[gpui::test]
    fn marked_address_is_not_submitted_until_ime_commit(cx: &mut gpui::TestAppContext) {
        cx.update(gpui_component::init);
        let window = cx.add_window(|window, cx| {
            let (actions, _) = mpsc::channel(1);
            let (_, updates) = mpsc::channel(1);
            Shell::new(window, cx, actions, updates, None)
        });
        window
            .update(cx, |_, window, cx| {
                let address = cx.new(|cx| InputState::new(window, cx));
                address.update(cx, |state, cx| {
                    state.set_value("https://example.com/", window, cx);
                    state.replace_and_mark_text_in_range(None, "にほん", Some(3..3), window, cx);
                    assert!(submitted_address(state, window, cx).is_none());
                    state.replace_and_mark_text_in_range(None, "日本", Some(2..2), window, cx);
                    assert!(submitted_address(state, window, cx).is_none());
                    state.replace_text_in_range(None, "日本", window, cx);
                    assert_eq!(
                        submitted_address(state, window, cx).as_deref(),
                        Some("https://example.com/日本")
                    );
                });
            })
            .unwrap();
    }
}
