//! Browser chrome state and its SDK session.

// Moved to the kit; re-exported so the shell's own paths stay as they were.
#[cfg(any(target_os = "linux", windows))]
use clast_browser_kit::popup_panel;
pub use clast_browser_kit::{
    ActionError, address_prefix, logins, navigation_url, search, search_engines,
};
use clast_browser_kit::{drive, watched_input};

#[cfg(unix)]
pub mod agents;
pub mod alerts;
#[cfg(any(target_os = "macos", test))]
mod clip;
pub mod history;
#[cfg(target_os = "macos")]
pub mod install;
pub mod instance;
#[cfg(unix)]
pub mod launch;
pub mod login;
#[cfg(target_os = "macos")]
mod macos;
pub mod sessions;
pub mod settings;
pub mod settings_search;
#[cfg(target_os = "macos")]
pub use macos::{
    Authenticate, EndpointSource, LoginFillPrompt, LoginStore, Shell, StatusMenu,
    export_site_cookies, host_workspace, open_browser, open_settings, open_shell,
    open_shell_with_idle_timeout, run_app,
};
#[cfg(any(target_os = "macos", test))]
mod sleep;
pub mod status;
pub mod suggest;
// The Linux and Windows window takes the screens over one by one.
#[cfg(any(target_os = "macos", target_os = "linux", windows))]
#[cfg_attr(
    not(target_os = "macos"),
    allow(dead_code, reason = "only the Mac window draws the other screens")
)]
mod ui;
#[cfg(any(target_os = "macos", target_os = "linux", windows))]
pub use ui::ShellAssets;
pub mod update;
#[cfg(any(target_os = "linux", windows))]
pub mod watch_window;
#[cfg(any(target_os = "macos", test))]
mod window_frame;

use std::collections::HashMap;
use std::path::Path;

use clast_browser_sdk::{
    Client, DevServerProject, Endpoint, Error, ErrorCode, Event, LoadState, Note, Notice, Result,
    Role, Subscription, Tab, TabAgent, TabSummary, Usage,
};

#[cfg(any(test, target_os = "macos"))]
mod cursor_preview;
mod notes;
pub use notes::{NotesAction, NotesFrame, PickerState};
use tokio::task::{AbortHandle, Id, JoinError, JoinSet};

/// A user intent. Tab-specific actions keep the id the user acted on, even
/// if a workspace event changes the selection while the action is queued.
#[derive(Debug)]
pub enum Action {
    Open,
    /// Opens a tab on this address and shows it.
    OpenUrl(String),
    Select(Tab),
    Wake(Tab),
    Close(Tab),
    Submit(Tab, String),
    Back(Tab),
    Forward(Tab),
    Reload(Tab),
    Stop(Tab),
    TakeControl(Tab),
    HandBack(Tab),
    Notes(NotesAction),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FrameTab {
    pub tab: Tab,
    pub url: String,
    pub title: String,
    pub can_go_back: bool,
    pub can_go_forward: bool,
    pub loading: bool,
    pub held_by_you: bool,
    /// The agent that claimed this tab's notes, by the name it gave.
    pub notes_holder: Option<String>,
    /// The joined agent that opened this tab or last acted in it.
    pub agent: Option<TabAgent>,
    browser_loading: bool,
    pub navigation_error: Option<String>,
}

impl FrameTab {
    fn set_browser_loading(&mut self, loading: bool) {
        self.browser_loading = loading;
        self.loading = loading;
    }
}

impl From<TabSummary> for FrameTab {
    fn from(tab: TabSummary) -> Self {
        Self {
            tab: tab.tab,
            url: tab.url,
            title: tab.title.text,
            can_go_back: tab.can_go_back,
            can_go_forward: tab.can_go_forward,
            loading: false,
            held_by_you: false,
            notes_holder: tab.notes_claimed_by,
            agent: tab.agent,
            browser_loading: false,
            navigation_error: None,
        }
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum DevServers {
    #[default]
    Loading,
    Available(Vec<DevServerProject>),
    Unavailable,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct Frame {
    tabs: Vec<FrameTab>,
    active: Option<Tab>,
    browser_exit: Option<bool>,
    notes: NotesFrame,
    reloaded: Option<String>,
    usage: Option<Usage>,
    dev_servers: DevServers,
    /// Holders of tabs whose claim arrived before their `tab_opened`: the
    /// service sends a claim directly, but tab events through the engine's
    /// forwarder (Codex on #839).
    early_holders: HashMap<String, String>,
    /// As `early_holders`, for the agent that opened the tab.
    early_agents: HashMap<String, TabAgent>,
}

impl Frame {
    pub fn notes(&self) -> &NotesFrame {
        &self.notes
    }

    /// The note's tab shows another page than the one the note was pinned
    /// on (#950): the panel offers to go back there instead of reporting
    /// its element missing.
    pub fn note_elsewhere(&self, note: &Note) -> bool {
        self.tabs
            .iter()
            .find(|tab| tab.tab.0 == note.tab)
            .is_some_and(|tab| !clast_browser_sdk::same_page(&tab.url, &note.url))
    }

    pub fn tabs(&self) -> &[FrameTab] {
        &self.tabs
    }

    /// The workspace's loaded and unloaded tab counts, once the service reported them.
    pub fn usage(&self) -> Option<&Usage> {
        self.usage.as_ref()
    }

    pub fn active(&self) -> Option<&FrameTab> {
        self.tabs
            .iter()
            .find(|tab| Some(&tab.tab) == self.active.as_ref())
    }

    pub fn shows_new_tab(&self) -> bool {
        self.active()
            .is_some_and(|tab| tab.url == "about:blank" && !tab.loading)
    }

    pub fn dev_servers(&self) -> &DevServers {
        &self.dev_servers
    }

    pub fn dev_server_action(&self, url: &str) -> Option<Action> {
        let tab = self.active().filter(|_| self.shows_new_tab())?;
        let DevServers::Available(projects) = &self.dev_servers else {
            return None;
        };
        let entry = projects
            .iter()
            .flat_map(|project| &project.servers)
            .find(|entry| entry.url == url)?;
        Some(Action::Submit(tab.tab.clone(), entry.url.clone()))
    }

    #[cfg(target_os = "macos")]
    fn active_reloaded(&self) -> bool {
        self.active
            .as_ref()
            .is_some_and(|tab| Some(&tab.0) == self.reloaded.as_ref())
    }

    pub fn browser_exit_message(&self) -> Option<&'static str> {
        self.browser_exit.map(|crashed| {
            if crashed {
                "The browser crashed. Open a new tab to continue."
            } else {
                "The browser stopped. Open a new tab to continue."
            }
        })
    }

    fn tab_mut(&mut self, id: &str) -> Option<&mut FrameTab> {
        self.tabs.iter_mut().find(|tab| tab.tab.0 == id)
    }

    fn opened(&mut self, tab: Tab) {
        self.browser_exit = None;
        if self.tab_mut(&tab.0).is_none() {
            self.tabs.push(FrameTab {
                tab: tab.clone(),
                url: "about:blank".into(),
                title: String::new(),
                can_go_back: false,
                can_go_forward: false,
                loading: false,
                held_by_you: false,
                notes_holder: self.early_holders.remove(&tab.0),
                agent: self.early_agents.remove(&tab.0),
                browser_loading: false,
                navigation_error: None,
            });
        }
        self.active.get_or_insert(tab);
    }

    fn closed(&mut self, id: &str) {
        self.early_holders.remove(id);
        self.early_agents.remove(id);
        if let Some(index) = self.tabs.iter().position(|tab| tab.tab.0 == id) {
            let removed = self.tabs.remove(index);
            if self.active.as_ref() == Some(&removed.tab) {
                self.active = self
                    .tabs
                    .get(index)
                    .or_else(|| self.tabs.last())
                    .map(|tab| tab.tab.clone());
            }
        }
    }

    fn replace_tabs(&mut self, tabs: Vec<TabSummary>) {
        // The listing carries every holder and agent.
        self.early_holders.clear();
        self.early_agents.clear();
        if !tabs.is_empty() {
            self.browser_exit = None;
        }
        let previous = std::mem::take(&mut self.tabs);
        self.tabs = tabs
            .into_iter()
            .map(|summary| {
                let mut tab = FrameTab::from(summary);
                if let Some(old) = previous.iter().find(|old| old.tab == tab.tab) {
                    tab.loading = old.loading;
                    tab.held_by_you = old.held_by_you;
                    tab.browser_loading = old.browser_loading;
                    tab.navigation_error.clone_from(&old.navigation_error);
                }
                tab
            })
            .collect();
        if self.active().is_none() {
            self.active = self.tabs.first().map(|tab| tab.tab.clone());
        }
    }

    fn apply(&mut self, event: &Event) {
        match event {
            Event::TabOpened { tab, .. } => self.opened(Tab(tab.clone())),
            Event::TabClosed { tab } => self.closed(tab),
            Event::NavigationStarted { tab, .. } => {
                if self.reloaded.as_ref() == Some(tab) {
                    self.reloaded = None;
                }
                if let Some(tab) = self.tab_mut(tab) {
                    tab.set_browser_loading(true);
                }
            }
            Event::NavigationCommitted { tab, url } => {
                if let Some(tab) = self.tab_mut(tab) {
                    tab.url.clone_from(url);
                    tab.navigation_error = None;
                }
            }
            Event::LoadState { tab, state } => {
                if let Some(tab) = self.tab_mut(tab) {
                    tab.set_browser_loading(*state != LoadState::Complete);
                }
            }
            Event::NavigationFailed { tab, .. } => {
                if let Some(tab) = self.tab_mut(tab) {
                    tab.set_browser_loading(false);
                }
            }
            Event::UrlChanged { tab, url } => {
                if let Some(tab) = self.tab_mut(tab) {
                    tab.url.clone_from(url);
                }
            }
            Event::TitleChanged { tab, title, .. } => {
                if let Some(tab) = self.tab_mut(tab) {
                    tab.title.clone_from(&title.text);
                }
            }
            Event::NotesClaimed { tab: id, holder } => {
                if let Some(tab) = self.tab_mut(id) {
                    tab.notes_holder.clone_from(holder);
                } else if let Some(holder) = holder {
                    self.early_holders.insert(id.clone(), holder.clone());
                } else {
                    self.early_holders.remove(id);
                }
            }
            Event::TabAgent { tab: id, agent } => {
                if let Some(tab) = self.tab_mut(id) {
                    tab.agent.clone_from(agent);
                } else if let Some(agent) = agent {
                    self.early_agents.insert(id.clone(), agent.clone());
                } else {
                    self.early_agents.remove(id);
                }
            }
            Event::BrowserExited { crashed } => {
                self.early_holders.clear();
                self.early_agents.clear();
                self.tabs.clear();
                self.active = None;
                self.browser_exit = Some(*crashed);
            }
            Event::Notice {
                notice: Notice::Reloaded { tab, .. },
            } if self.active.as_ref().is_some_and(|active| active.0 == *tab) => {
                self.reloaded = Some(tab.clone());
            }
            _ => {}
        }
    }
}

enum Navigation {
    Wake,
    Submit(String),
    Back,
    Forward,
    Reload,
}

impl Navigation {
    async fn run(self, client: &mut Client, tab: &Tab) -> Result<()> {
        match self {
            // A read wakes the page without issuing another navigation.
            Self::Wake => client.snapshot(tab).await.map(|_| ()),
            Self::Submit(url) => client.navigate(tab, &url).await,
            Self::Back => client.back(tab).await,
            Self::Forward => client.forward(tab).await,
            Self::Reload => client.reload(tab).await,
        }
    }
}

type LoadResult = std::result::Result<(), String>;
type LoadCompletion = std::result::Result<(Id, LoadResult), JoinError>;

fn finish_load(
    frame: &mut Frame,
    handles: &mut HashMap<String, AbortHandle>,
    result: LoadCompletion,
) {
    let (id, error) = match result {
        Ok((id, result)) => (id, result.err()),
        Err(error) if error.is_cancelled() => return,
        Err(error) => (error.id(), Some(format!("Navigation task failed: {error}"))),
    };
    let Some((tab, _)) = handles.iter().find(|(_, handle)| handle.id() == id) else {
        // The tab closed or this load was superseded.
        return;
    };
    let tab = tab.clone();
    handles.remove(&tab);
    if let Some(tab) = frame.tab_mut(&tab) {
        tab.loading = tab.browser_loading;
        tab.navigation_error = error;
    }
}

pub enum SessionEvent {
    Browser(Event),
    NavigationFinished,
    NoteMarkersChanged,
    NoteImagesChanged,
    DevServersChanged,
}

/// The window's request connection, subscription and in-flight navigation.
/// The GUI renders the frame after dispatching an action or receiving an event.
pub struct Session {
    requests: Client,
    events: Subscription,
    endpoint: Endpoint,
    token: String,
    frame: Frame,
    loads: JoinSet<LoadResult>,
    load_handles: HashMap<String, AbortHandle>,
    markers: notes::MarkerSync,
    captures: notes::CaptureFetch,
    dev_server_scan: JoinSet<Result<Vec<DevServerProject>>>,
    #[cfg(target_os = "macos")]
    host: Option<std::sync::Arc<clast_browser_view::AppKitHost>>,
}

impl Session {
    /// Connects as the person ([`Endpoint::person_token`]).
    pub async fn connect(endpoint: &Endpoint) -> Result<Self> {
        let token = endpoint.person_token().await?;
        let events = subscribe(endpoint, &token).await?;
        let mut requests = Client::connect(&endpoint.socket, &token).await?;
        let mut frame = Frame::default();
        let tabs = match requests.list_tabs().await {
            Err(error) if error.code() == Some(ErrorCode::BrowserCrashed) => {
                // A crash before subscription may only be reported by this receipt.
                frame.apply(&Event::BrowserExited { crashed: true });
                requests.list_tabs().await?
            }
            result => result?,
        };
        frame.replace_tabs(tabs);
        frame.usage = Some(requests.usage().await?);
        let mut session = Self {
            requests,
            events,
            endpoint: endpoint.clone(),
            token,
            frame,
            loads: JoinSet::new(),
            load_handles: HashMap::new(),
            markers: notes::MarkerSync::new(),
            captures: notes::CaptureFetch::new(),
            dev_server_scan: JoinSet::new(),
            #[cfg(target_os = "macos")]
            host: None,
        };
        if session.frame.shows_new_tab() {
            session.refresh_dev_servers();
        }
        session.refresh_notes().await;
        Ok(session)
    }

    pub fn frame(&self) -> &Frame {
        &self.frame
    }

    /// The window's host connection, for a call that must not wait behind
    /// this session's queued actions.
    pub fn host_access(&self) -> (std::path::PathBuf, String) {
        (self.endpoint.socket.clone(), self.token.clone())
    }

    pub async fn act(&mut self, action: Action) -> std::result::Result<(), ActionError> {
        let active_may_change = matches!(
            action,
            Action::Open | Action::OpenUrl(_) | Action::Select(_) | Action::Close(_)
        );
        match action {
            Action::Open | Action::OpenUrl(_) => {
                let load = match &action {
                    Action::OpenUrl(address) => Some(navigation_url(address)?),
                    _ => None,
                };
                let tab = match self.requests.open_tab(None).await {
                    // The first call after a crash can be the workspace's
                    // crash receipt. The service accepts a new tab after it.
                    Err(error) if error.code() == Some(ErrorCode::BrowserCrashed) => {
                        self.requests.open_tab(None).await?
                    }
                    result => result?,
                };
                self.frame.opened(tab.clone());
                self.frame.active = Some(tab.clone());
                match load {
                    Some(url) => self.start_load(tab, Navigation::Submit(url)).await?,
                    None => self.refresh_dev_servers(),
                }
            }
            Action::Select(tab) => {
                // Selection is local to the window. Confirm the tab still
                // exists on the service; metadata continues to come from events.
                self.refresh_history(&tab).await?;
                self.frame.reloaded = None;
                self.frame.active = Some(tab);
                if self.frame.shows_new_tab() && self.frame.dev_servers == DevServers::Loading {
                    self.refresh_dev_servers();
                }
            }
            Action::Wake(tab) => {
                // `loading` clears on load events while the load task still
                // runs, so the handle map decides whether a load is in flight.
                if self.frame.active.as_ref() == Some(&tab)
                    && self.frame.active().is_some_and(|tab| !tab.loading)
                    && !self.load_handles.contains_key(&tab.0)
                {
                    self.start_load(tab, Navigation::Wake).await?;
                }
            }
            Action::Close(tab) => {
                #[cfg(target_os = "macos")]
                if self.host.is_some()
                    && self
                        .frame
                        .tab_mut(&tab.0)
                        .is_some_and(|tab| tab.held_by_you)
                {
                    // The host queues Close behind local navigation.
                    self.cancel_load(&tab.0);
                }
                self.requests.close_tab(&tab).await?;
                self.cancel_load(&tab.0);
            }
            Action::Submit(tab, address) => {
                self.start_load(tab, Navigation::Submit(navigation_url(&address)?))
                    .await?;
            }
            Action::Back(tab) => self.start_load(tab, Navigation::Back).await?,
            Action::Forward(tab) => self.start_load(tab, Navigation::Forward).await?,
            Action::Reload(tab) => self.start_load(tab, Navigation::Reload).await?,
            Action::Stop(tab) => self.stop_load(&tab).await?,
            Action::TakeControl(tab) => {
                self.requests.browser().take_over(&tab).await?;
                if let Some(tab) = self.frame.tab_mut(&tab.0) {
                    tab.held_by_you = true;
                }
            }
            Action::HandBack(tab) => {
                if self.load_handles.contains_key(&tab.0) {
                    self.stop_load(&tab).await?;
                }
                self.requests.browser().hand_back(&tab).await?;
                if let Some(tab) = self.frame.tab_mut(&tab.0) {
                    tab.held_by_you = false;
                }
            }
            Action::Notes(action) => self.act_on_notes(action).await?,
        }
        if active_may_change {
            self.schedule_markers();
        } else {
            // Stop can end a load that held a sync back.
            self.start_markers();
        }
        Ok(())
    }

    fn refresh_dev_servers(&mut self) {
        if !matches!(self.requests.role(), Role::Host { .. }) || !self.dev_server_scan.is_empty() {
            return;
        }
        // Keep usable results on screen while the next scan runs.
        if !matches!(self.frame.dev_servers, DevServers::Available(_)) {
            self.frame.dev_servers = DevServers::Loading;
        }
        let socket = self.endpoint.socket.clone();
        let token = self.token.clone();
        self.dev_server_scan.spawn(async move {
            Client::connect(socket, &token)
                .await?
                .browser()
                .list_dev_servers()
                .await
        });
    }

    /// The window released or restored a tab's native view. A sleeping tab
    /// gets no marker sync, since its snapshot would wake it.
    pub fn set_tab_asleep(&mut self, tab: &Tab, asleep: bool) {
        self.markers.set_asleep(tab, asleep);
        self.start_markers();
    }

    /// Re-read the loaded and unloaded tab counts after a tab opens, closes,
    /// sleeps or wakes. The window calls it after publishing the change, so
    /// the extra request never delays the chrome.
    pub async fn refresh_usage(&mut self) -> Result<()> {
        self.frame.usage = Some(self.requests.usage().await?);
        Ok(())
    }

    async fn start_load(&mut self, tab: Tab, navigation: Navigation) -> Result<()> {
        let Some(frame_tab) = self.frame.tab_mut(&tab.0) else {
            return Ok(());
        };
        let held = frame_tab.held_by_you && !matches!(navigation, Navigation::Wake);
        #[cfg(target_os = "macos")]
        let local = self.host.clone().filter(|_| held);
        #[cfg(target_os = "macos")]
        let can_navigate_locally = local.is_some();
        #[cfg(not(target_os = "macos"))]
        let can_navigate_locally = false;
        if held && !can_navigate_locally {
            // Only this connection may mutate the leased tab, and it can
            // serve Stop only after an SDK navigation returns.
            frame_tab.navigation_error =
                Some("Hand back control to navigate this tab without a native view.".into());
            return Ok(());
        }
        // Some hosted engines support Navigate without the History capability
        // required by Stop. Let their navigation request decide what can run.
        if !matches!(navigation, Navigation::Wake) {
            match self.stop_load(&tab).await {
                Err(error) if error.code() == Some(ErrorCode::Unsupported) => {}
                result => result?,
            }
        }
        let Some(frame_tab) = self.frame.tab_mut(&tab.0) else {
            return Ok(());
        };
        frame_tab.loading = true;
        frame_tab.navigation_error = None;
        let socket = self.endpoint.socket.clone();
        let token = self.token.clone();
        let id = tab.0.clone();
        let handle = self.loads.spawn(async move {
            #[cfg(target_os = "macos")]
            if let Some(host) = local {
                use clast_browser_view::ViewNavigation;

                let action = match navigation {
                    Navigation::Submit(url) => ViewNavigation::Address(url),
                    Navigation::Back => ViewNavigation::Back,
                    Navigation::Forward => ViewNavigation::Forward,
                    Navigation::Reload => ViewNavigation::Reload,
                    Navigation::Wake => unreachable!(),
                };
                // Keep the lease connection available for Stop while WebKit loads.
                if host.last_look(&tab).is_some() {
                    let mut client = Client::connect(&socket, &token)
                        .await
                        .map_err(|e| e.to_string())?;
                    client.snapshot(&tab).await.map_err(|e| e.to_string())?;
                }
                return host
                    .navigate_view(&tab, action)
                    .await
                    .map_err(|e| e.to_string());
            }
            // A Client serves one request at a time. Keep the frame's
            // request connection free for tab controls and event handling.
            let mut client = Client::connect(&socket, &token)
                .await
                .map_err(|e| e.to_string())?;
            navigation
                .run(&mut client, &tab)
                .await
                .map_err(|e| e.to_string())
        });
        self.load_handles.insert(id, handle);
        Ok(())
    }

    fn cancel_load(&mut self, tab: &str) -> Option<Id> {
        let handle = self.load_handles.remove(tab)?;
        handle.abort();
        Some(handle.id())
    }

    async fn stop_load(&mut self, tab: &Tab) -> Result<()> {
        if let Some(id) = self.cancel_load(&tab.0) {
            // Let the cancelled task close its socket before sending Stop
            // on the window's separate request connection.
            while let Some(completed) = self.loads.join_next_with_id().await {
                if completed.as_ref().map_or_else(JoinError::id, |(id, _)| *id) == id {
                    break;
                }
                finish_load(&mut self.frame, &mut self.load_handles, completed);
            }
            if let Some(tab) = self.frame.tab_mut(&tab.0) {
                tab.loading = tab.browser_loading;
            }
        }
        // A peer may be navigating even if its start event hasn't arrived.
        match self.requests.stop(tab).await {
            // A peer may have closed the tab before its TabClosed event arrived.
            Err(error)
                if matches!(
                    error.code(),
                    Some(ErrorCode::UnknownTab | ErrorCode::TabClosed)
                ) => {}
            result => result?,
        }
        if let Some(tab) = self.frame.tab_mut(&tab.0) {
            tab.set_browser_loading(false);
        }
        Ok(())
    }

    /// Wait for a browser event or consume a finished background request.
    /// The waits are cancellation safe when the window receives an action.
    pub async fn recv(&mut self) -> Result<SessionEvent> {
        loop {
            tokio::select! {
                event = self.events.next() => return event?
                    .map(SessionEvent::Browser)
                    .ok_or_else(|| Error::Protocol(watched_input::SERVICE_STOPPED.into())),
                completed = self.loads.join_next_with_id(), if !self.loads.is_empty() => {
                    finish_load(&mut self.frame, &mut self.load_handles, completed.expect("nonempty navigation set"));
                    self.start_markers();
                    return Ok(SessionEvent::NavigationFinished);
                }
                () = tokio::time::sleep_until(self.markers.retry_at().unwrap_or_else(tokio::time::Instant::now)),
                    if self.markers.retry_at().is_some() => {
                    self.markers.retry_due();
                    self.start_markers();
                }
                completed = self.markers.jobs.join_next(), if !self.markers.jobs.is_empty() => {
                    let changed = self.finish_markers(completed.and_then(|done| done.ok()));
                    self.start_markers();
                    if changed {
                        return Ok(SessionEvent::NoteMarkersChanged);
                    }
                }
                completed = self.captures.jobs.join_next(), if !self.captures.jobs.is_empty() => {
                    self.finish_captures(completed.and_then(|done| done.ok()));
                    return Ok(SessionEvent::NoteImagesChanged);
                }
                completed = self.dev_server_scan.join_next(), if !self.dev_server_scan.is_empty() => {
                    self.frame.dev_servers = match completed {
                        Some(Ok(Ok(projects))) => DevServers::Available(projects),
                        _ => DevServers::Unavailable,
                    };
                    return Ok(SessionEvent::DevServersChanged);
                }
            }
        }
    }

    /// Apply a received event. History flags are read in response to
    /// history-changing events since those events do not carry the flags.
    pub async fn apply_event(&mut self, event: &Event) -> Result<()> {
        let cancel = self.frame.notes.apply_picker_event(event);
        if let Event::Picked { tab, .. } | Event::PickCancelled { tab } = event {
            self.rearm_annotation(&Tab(tab.clone())).await?;
        }
        self.frame.apply(event);
        match event {
            Event::Lagged { .. } => {
                self.events = subscribe(&self.endpoint, &self.token).await?;
                self.frame.replace_tabs(self.requests.list_tabs().await?);
                self.load_handles.retain(|id, handle| {
                    let exists = self.frame.tabs().iter().any(|tab| &tab.tab.0 == id);
                    if !exists {
                        handle.abort();
                    }
                    exists
                });
            }
            Event::TabClosed { tab } => {
                self.cancel_load(tab);
            }
            Event::BrowserExited { .. } => {
                self.loads.abort_all();
                self.load_handles.clear();
            }
            Event::NavigationCommitted { tab, .. }
            | Event::UrlChanged { tab, .. }
            | Event::LoadState {
                tab,
                state: LoadState::Complete,
            } => {
                if let Err(error) = self.refresh_history(&Tab(tab.clone())).await
                    && !matches!(error, Error::Service(_))
                {
                    return Err(error);
                }
            }
            _ => {}
        }
        // An agent's open_tab, or a close that leaves a blank tab active,
        // shows the new-tab page without any shell action.
        if self.frame.shows_new_tab() && self.frame.dev_servers == DevServers::Loading {
            self.refresh_dev_servers();
        }
        for tab in cancel {
            let _ = self.requests.pick_cancel(&tab).await;
        }
        match event {
            Event::NoteChanged {
                note,
                status: clast_browser_sdk::NoteStatus::Answered,
                ..
            } => {
                self.frame.notes.invalidate_capture(note);
                self.refresh_notes().await;
            }
            Event::Lagged { .. } | Event::BrowserExited { .. } => {
                self.markers.host_changed();
                self.refresh_notes().await;
            }
            Event::NoteChanged { .. } | Event::NoteLocked { .. } => self.refresh_notes().await,
            Event::TabClosed { tab } => {
                self.frame.notes.closed(tab);
                self.markers.set_asleep(&Tab(tab.clone()), false);
                self.schedule_markers();
            }
            Event::TabOpened { .. } => self.schedule_markers(),
            // Markers follow the active page's document, and an element
            // they point at leaving it. A pick outlines its element.
            Event::NavigationCommitted { tab, .. }
            | Event::UrlChanged { tab, .. }
            | Event::NoteAnchorLost { tab }
            | Event::Picked { tab, .. }
            | Event::PickCancelled { tab }
            | Event::LoadState {
                tab,
                state: LoadState::Complete,
            } if self
                .frame
                .active
                .as_ref()
                .is_some_and(|active| active.0 == *tab) =>
            {
                self.schedule_markers();
            }
            // A sync held back by a load resumes however the load ended:
            // a failed or stopped navigation sends no `complete`.
            _ => self.start_markers(),
        }
        Ok(())
    }

    /// Shows a tab the frame knows, with no service round trip, so an
    /// agent's `select_tab` commits right where its deadline was checked.
    /// History flags come from later events. False when the tab is gone.
    #[cfg(target_os = "macos")]
    pub(crate) fn select_now(&mut self, tab: &Tab) -> bool {
        if self.frame.tab_mut(&tab.0).is_none() {
            return false;
        }
        self.frame.reloaded = None;
        self.frame.active = Some(tab.clone());
        self.schedule_markers();
        true
    }

    async fn refresh_history(&mut self, id: &Tab) -> Result<()> {
        let info = self.requests.tab_info(id).await?;
        if let Some(tab) = self.frame.tab_mut(&id.0) {
            tab.can_go_back = info.can_go_back;
            tab.can_go_forward = info.can_go_forward;
        }
        Ok(())
    }
}

async fn subscribe(endpoint: &Endpoint, token: &str) -> Result<Subscription> {
    Client::connect(&endpoint.socket, token)
        .await?
        .subscribe()
        .await
}

/// The sidebar footer's summary of [`Client::usage`].
pub fn usage_label(usage: &Usage) -> String {
    let tabs = usage.loaded_tabs + usage.unloaded_tabs;
    let noun = if tabs == 1 { "tab" } else { "tabs" };
    format!("{tabs} {noun} · {} loaded", usage.loaded_tabs)
}

/// The agent cursor's settings, in the service's state directory
/// (`docs/agent-cursor.md`). The window re-reads it whenever it changes.
pub const AGENT_CURSOR_FILE: &str = "agent-cursor.json";

/// The cursor presets the settings view keeps beside it.
pub const AGENT_CURSOR_PRESETS_FILE: &str = "agent-cursor-presets.json";

/// What Copy for Agent puts on the clipboard (#565): the slash command for
/// agents that have it, and one sentence for those that do not.
/// `notes` asks to read the notes the claim returns, too.
pub fn share_text(code: &str, notes: bool) -> String {
    let ask = if notes {
        "The answer holds my notes on the tab: work on each, then reply to it.\n"
    } else {
        ""
    };
    format!(
        "/clast-browser claim {code}\nUse Clast Browser to claim the tab with this code: {code}\n{ask}"
    )
}

/// Shown the first time someone uses Copy for Agent, and kept short after.
pub const SHARE_WARNING: &str = "Copied for an agent. Paste it into the agent within 10 minutes. \
    The agent can use this tab and the tabs it opens, with your sign-ins: it could open another \
    site there and act as you. Once it has claimed the code, right-click the tab and choose Stop \
    Sharing to end it.";
/// What is left of [`SHARE_WARNING`] once an agent claimed the code.
pub const SHARE_CLAIMED: &str = "An agent has this tab. It can use this tab and the tabs it opens, \
    with your sign-ins: it could open another site there and act as you. Right-click the tab and \
    choose Stop Sharing to end it.";
pub const SHARE_COPIED: &str = "Copied for an agent. Paste it into the agent within 10 minutes.";

/// Whether an agent holds a grant to the window's `tab` from Copy for Agent
/// (#565). Grants to project spaces name tabs of other workspaces.
pub fn shares_tab(grants: &[clast_browser_sdk::GrantEntry], tab: &Tab) -> bool {
    grants
        .iter()
        .any(|grant| !grant.own_space && grant.tab.as_deref() == Some(tab.0.as_str()))
}

/// Whether an agent of `grants` would get a note sent on the window's tab
/// `row`: one connected to the window, or the one that holds the tab, which
/// may connect only for each command.
pub fn reads_notes(grants: &[clast_browser_sdk::GrantEntry], row: &FrameTab) -> bool {
    let acts = |grant: &str| row.agent.as_ref().is_some_and(|agent| agent.grant == grant);
    row.notes_holder.is_some()
        || shares_tab(grants, &row.tab)
        || grants.iter().filter(|grant| !grant.own_space).any(|grant| {
            grant.connected
                && match grant.role {
                    clast_browser_sdk::JoinRole::Agent => true,
                    // It holds the tab that opened this one.
                    clast_browser_sdk::JoinRole::Tab => acts(&grant.grant),
                    _ => false,
                }
        })
}

/// `copied`, the notice of a copied code, with what becomes of the `notes`
/// drafts that go with it.
pub fn share_notice(copied: &str, notes: u64) -> String {
    match notes {
        0 => copied.to_owned(),
        1 => format!("{copied} Your note stays private until the agent claims the code."),
        n => format!("{copied} Your {n} notes stay private until the agent claims the code."),
    }
}

const SHARE_WARNED_FILE: &str = "shell-share-warned";

/// Whether the person has seen [`SHARE_WARNING`], kept in the service's
/// state directory.
pub fn share_warned(state_dir: &Path) -> bool {
    state_dir.join(SHARE_WARNED_FILE).is_file()
}

pub fn save_share_warned(state_dir: &Path) -> std::io::Result<()> {
    std::fs::write(state_dir.join(SHARE_WARNED_FILE), "yes\n")
}

const SIDEBAR_FILE: &str = "shell-sidebar";

/// Whether the window's tab sidebar was last collapsed. The choice is kept
/// in the service's state directory.
pub fn sidebar_collapsed(state_dir: &Path) -> bool {
    std::fs::read_to_string(state_dir.join(SIDEBAR_FILE))
        .is_ok_and(|value| value.trim() == "collapsed")
}

pub fn save_sidebar_collapsed(state_dir: &Path, collapsed: bool) -> std::io::Result<()> {
    let value = if collapsed {
        "collapsed\n"
    } else {
        "expanded\n"
    };
    std::fs::write(state_dir.join(SIDEBAR_FILE), value)
}

const SIDEBAR_WIDTH_FILE: &str = "shell-sidebar-width";

/// The expanded sidebar's width in points, as the person last dragged it.
/// `None` when it was never resized or the saved value is unreadable.
pub fn sidebar_width(state_dir: &Path) -> Option<f32> {
    std::fs::read_to_string(state_dir.join(SIDEBAR_WIDTH_FILE))
        .ok()?
        .trim()
        .parse::<f32>()
        .ok()
        .filter(|width| width.is_finite() && *width > 0.)
}

pub fn save_sidebar_width(state_dir: &Path, width: f32) -> std::io::Result<()> {
    std::fs::write(
        state_dir.join(SIDEBAR_WIDTH_FILE),
        format!("{}\n", width.round()),
    )
}

const INTERFACE_SIZE_FILE: &str = "shell-interface-size";

/// The sizes the shell's own UI can take, in percent.
pub const INTERFACE_SIZES: [u32; 6] = [80, 90, 100, 110, 125, 150];

/// The size the person chose for the shell's own UI; 100 when there is no
/// choice or the saved one is not in [`INTERFACE_SIZES`].
pub fn interface_size(state_dir: &Path) -> u32 {
    std::fs::read_to_string(state_dir.join(INTERFACE_SIZE_FILE))
        .ok()
        .and_then(|value| value.trim().parse().ok())
        .filter(|percent| INTERFACE_SIZES.contains(percent))
        .unwrap_or(100)
}

pub fn save_interface_size(state_dir: &Path, percent: u32) -> std::io::Result<()> {
    std::fs::write(state_dir.join(INTERFACE_SIZE_FILE), format!("{percent}\n"))
}

#[cfg(test)]
mod tests {
    use super::{
        Event, Frame, HashMap, INTERFACE_SIZES, JoinSet, LoadState, SHARE_COPIED, SHARE_WARNING,
        Tab, TabAgent, Usage, finish_load, interface_size, navigation_url, reads_notes,
        save_interface_size, save_share_warned, save_sidebar_collapsed, save_sidebar_width,
        share_notice, share_text, share_warned, shares_tab, sidebar_collapsed, sidebar_width,
        usage_label,
    };

    #[test]
    fn browser_loading_events_update_only_their_tab() {
        let mut frame = Frame::default();
        let active = Tab("active".into());
        let background = Tab("background".into());
        frame.opened(active);
        frame.opened(background.clone());

        for (state, loading) in [
            (LoadState::Loading, true),
            (LoadState::Interactive, true),
            (LoadState::Complete, false),
        ] {
            frame.apply(&Event::LoadState {
                tab: background.0.clone(),
                state,
            });
            assert_eq!(frame.tabs()[1].loading, loading, "{state:?}");
            assert!(!frame.active().unwrap().loading);
        }

        let url = "https://example.com/".to_owned();
        frame.apply(&Event::NavigationStarted {
            tab: background.0.clone(),
            url: url.clone(),
        });
        assert!(frame.tabs()[1].loading);
        frame.apply(&Event::NavigationFailed {
            tab: background.0,
            url,
        });
        assert!(!frame.tabs()[1].loading);
        assert!(frame.tabs()[1].navigation_error.is_none());
    }

    #[tokio::test]
    async fn panicked_load_only_fails_its_own_tab() {
        let mut frame = Frame::default();
        for id in ["healthy", "panicked"] {
            frame.opened(Tab(id.into()));
            frame.tab_mut(id).unwrap().loading = true;
        }
        let mut tasks = JoinSet::new();
        let healthy = tasks.spawn(std::future::pending());
        let panicked = tasks.spawn(async { panic!("injected navigation panic") });
        let mut handles =
            HashMap::from([("healthy".into(), healthy), ("panicked".into(), panicked)]);

        finish_load(
            &mut frame,
            &mut handles,
            tasks.join_next_with_id().await.unwrap(),
        );

        assert!(frame.active().unwrap().loading);
        assert!(frame.active().unwrap().navigation_error.is_none());
        assert_eq!(handles.len(), 1);
        let failed = frame.tab_mut("panicked").unwrap();
        assert!(!failed.loading);
        assert!(
            failed
                .navigation_error
                .as_deref()
                .unwrap()
                .contains("injected navigation panic")
        );
    }

    #[test]
    fn a_joined_agents_mark_follows_its_tab() {
        let event = |tab: &str, grant: Option<&str>| Event::TabAgent {
            tab: tab.into(),
            agent: grant.map(|grant| TabAgent {
                grant: grant.into(),
                name: "Claude Code".into(),
                mark: clast_browser_sdk::AgentMark {
                    color: 1,
                    glyph: "CC".into(),
                },
            }),
        };
        let grant = |frame: &Frame, tab: usize| {
            let agent = frame.tabs()[tab].agent.as_ref();
            agent.map(|agent| agent.grant.clone())
        };
        let opened = |tab: &str| Event::TabOpened {
            tab: tab.into(),
            identity: None,
        };
        let mut frame = Frame::default();
        frame.apply(&opened("yours"));
        // The mark of a tab's opener can arrive before its `tab_opened`.
        frame.apply(&event("agents", Some("g1")));
        assert_eq!(frame.tabs().len(), 1, "a mark never opens a tab");
        frame.apply(&opened("agents"));
        assert_eq!(grant(&frame, 0), None);
        assert_eq!(grant(&frame, 1).as_deref(), Some("g1"));
        frame.apply(&event("agents", Some("g2")));
        assert_eq!(grant(&frame, 1).as_deref(), Some("g2"));
        frame.apply(&event("agents", None));
        assert_eq!(grant(&frame, 1), None);
        // One whose grant ends, or whose tab closes, before the open.
        for end in [
            event("gone", None),
            Event::TabClosed { tab: "gone".into() },
            Event::BrowserExited { crashed: false },
        ] {
            frame.apply(&event("gone", Some("g1")));
            frame.apply(&end);
            frame.apply(&opened("gone"));
            assert_eq!(frame.tabs().last().unwrap().agent, None, "{end:?}");
            frame.apply(&Event::TabClosed { tab: "gone".into() });
        }
    }

    #[test]
    fn notes_claims_follow_their_tab() {
        let mut frame = Frame::default();
        for id in ["claimed", "other"] {
            frame.opened(Tab(id.into()));
        }
        let claim = |holder: Option<&str>| Event::NotesClaimed {
            tab: "claimed".into(),
            holder: holder.map(Into::into),
        };
        frame.apply(&claim(Some("Claude Code")));
        assert_eq!(frame.tabs()[0].notes_holder.as_deref(), Some("Claude Code"));
        assert_eq!(frame.tabs()[1].notes_holder, None);
        frame.apply(&claim(None));
        assert_eq!(frame.tabs()[0].notes_holder, None);
        // A claim can arrive before its tab's `tab_opened` (Codex on #839).
        frame.apply(&Event::NotesClaimed {
            tab: "early".into(),
            holder: Some("agent".into()),
        });
        assert_eq!(frame.tabs().len(), 2, "a claim never opens a tab");
        frame.apply(&Event::TabOpened {
            tab: "early".into(),
            identity: None,
        });
        assert_eq!(frame.tabs()[2].notes_holder.as_deref(), Some("agent"));
        // One that ends, or whose tab closes, before the open is dropped.
        for end in [
            Event::NotesClaimed {
                tab: "gone".into(),
                holder: None,
            },
            Event::TabClosed { tab: "gone".into() },
        ] {
            frame.apply(&Event::NotesClaimed {
                tab: "gone".into(),
                holder: Some("agent".into()),
            });
            frame.apply(&end);
            frame.apply(&Event::TabOpened {
                tab: "gone".into(),
                identity: None,
            });
            assert_eq!(frame.tabs()[3].notes_holder, None, "{end:?}");
            frame.apply(&Event::TabClosed { tab: "gone".into() });
        }
    }

    #[test]
    fn navigation_commit_clears_only_its_tabs_error() {
        let mut frame = Frame::default();
        for id in ["active", "background"] {
            frame.opened(Tab(id.into()));
            frame.tab_mut(id).unwrap().navigation_error = Some("Earlier failure".into());
        }

        frame.apply(&Event::NavigationCommitted {
            tab: "background".into(),
            url: "https://example.com/".into(),
        });

        assert_eq!(
            frame.active().unwrap().navigation_error.as_deref(),
            Some("Earlier failure")
        );
        let background = frame.tab_mut("background").unwrap();
        assert_eq!(background.url, "https://example.com/");
        assert!(background.navigation_error.is_none());
    }

    #[test]
    fn navigation_commit_does_not_imply_a_load_is_in_progress() {
        let mut frame = Frame::default();
        let tab = Tab("hosted".into());
        frame.opened(tab.clone());
        let commit = Event::NavigationCommitted {
            tab: tab.0.clone(),
            url: "https://example.com/".into(),
        };

        frame.apply(&commit);
        assert!(!frame.active().unwrap().loading);
        frame.apply(&Event::NavigationStarted {
            tab: tab.0,
            url: "https://example.com/next".into(),
        });
        frame.apply(&commit);
        assert!(frame.active().unwrap().loading);
    }

    #[test]
    fn browser_exit_explains_the_reason_until_a_new_tab_opens() {
        for (crashed, message) in [
            (false, "The browser stopped. Open a new tab to continue."),
            (true, "The browser crashed. Open a new tab to continue."),
        ] {
            let mut frame = Frame::default();
            frame.opened(Tab("old".into()));
            frame.apply(&Event::BrowserExited { crashed });
            assert!(frame.tabs().is_empty());
            assert!(frame.active().is_none());
            assert_eq!(frame.browser_exit_message(), Some(message));

            let new_tab = Tab("new".into());
            frame.apply(&Event::TabOpened {
                tab: new_tab.0.clone(),
                identity: None,
            });
            assert_eq!(frame.active().unwrap().tab, new_tab);
            assert!(frame.browser_exit_message().is_none());
        }
    }

    #[test]
    fn bare_host_with_url_in_query_gets_https() {
        assert_eq!(
            navigation_url("example.com/login?next=https://example.com/home").unwrap(),
            "https://example.com/login?next=https://example.com/home"
        );
    }

    #[test]
    fn explicit_scheme_is_kept_and_checked() {
        assert_eq!(
            navigation_url(" http://example.com ").unwrap(),
            "http://example.com/"
        );
        assert!(navigation_url("file:///etc/passwd").is_err());
        assert_eq!(navigation_url("about:blank").unwrap(), "about:blank");
    }

    #[test]
    fn usage_label_counts_loaded_and_unloaded_tabs() {
        let usage = |loaded_tabs, unloaded_tabs| Usage {
            loaded_tabs,
            unloaded_tabs,
            max_loaded_tabs: Some(4),
        };
        assert_eq!(usage_label(&usage(1, 0)), "1 tab · 1 loaded");
        assert_eq!(usage_label(&usage(3, 2)), "5 tabs · 3 loaded");
    }

    #[test]
    fn copy_for_agent_text_names_the_command_and_the_code_once_per_line() {
        let text = share_text("c0de", false);
        let lines: Vec<_> = text.lines().collect();
        assert_eq!(lines[0], "/clast-browser claim c0de");
        assert!(lines[1].starts_with("Use Clast Browser to claim the tab"));
        assert!(
            lines[1].ends_with("c0de"),
            "agents without the command get the code too"
        );
        assert_eq!(lines.len(), 2);
        let with_notes = share_text("c0de", true);
        let asks = with_notes.strip_prefix(&text).expect("the same start");
        assert!(asks.contains("my notes on the tab"), "{asks}");
        assert!(asks.contains("reply"), "{asks}");
    }

    #[test]
    fn only_a_grant_to_the_windows_tab_counts_as_shared() {
        let grant = |tab: Option<&str>, own_space: bool| clast_browser_sdk::GrantEntry {
            grant: "g".into(),
            name: "agent".into(),
            project: None,
            scope: None,
            own_space,
            mark: None,
            role: Default::default(),
            tab: tab.map(str::to_owned),
            connected: false,
        };
        let tab = Tab("t1".into());
        assert!(shares_tab(&[grant(Some("t1"), false)], &tab));
        assert!(
            !shares_tab(&[grant(Some("t1"), true)], &tab),
            "a project space's tab"
        );
        assert!(!shares_tab(
            &[grant(Some("t2"), false), grant(None, false)],
            &tab
        ));
    }

    #[test]
    fn only_an_agent_that_gets_a_sent_note_counts() {
        use clast_browser_sdk::{AgentMark, GrantEntry, JoinRole};
        let mut frame = Frame::default();
        frame.apply(&Event::TabOpened {
            tab: "t1".into(),
            identity: None,
        });
        let row = |holder: Option<&str>, agent: Option<&str>| {
            let mut row = frame.tabs()[0].clone();
            row.notes_holder = holder.map(str::to_owned);
            row.agent = agent.map(|grant| TabAgent {
                grant: grant.into(),
                name: "agent".into(),
                mark: AgentMark {
                    color: 0,
                    glyph: "Ag".into(),
                },
            });
            row
        };
        let joined = GrantEntry {
            grant: "g1".into(),
            name: "agent".into(),
            project: None,
            scope: None,
            own_space: false,
            mark: None,
            role: JoinRole::Agent,
            tab: None,
            connected: true,
        };
        let tab_grant = |tab: &str, connected| GrantEntry {
            role: JoinRole::Tab,
            tab: Some(tab.into()),
            connected,
            ..joined.clone()
        };
        let plain = row(None, None);
        assert!(!reads_notes(&[], &plain));
        assert!(reads_notes(&[], &row(Some("agent"), None)));
        assert!(reads_notes(std::slice::from_ref(&joined), &plain));
        // The approval outlives the agent, and a space has its own tabs.
        for other in [
            GrantEntry {
                connected: false,
                ..joined.clone()
            },
            GrantEntry {
                own_space: true,
                ..joined.clone()
            },
            GrantEntry {
                role: JoinRole::Feature,
                ..joined.clone()
            },
        ] {
            assert!(!reads_notes(&[other], &plain));
        }
        // The CLI holds a shared tab without a connection between commands.
        assert!(reads_notes(&[tab_grant("t1", false)], &plain));
        assert!(!reads_notes(&[tab_grant("t2", true)], &plain));
        assert!(reads_notes(
            &[tab_grant("t2", true)],
            &row(None, Some("g1"))
        ));
    }

    #[test]
    fn a_copied_code_says_what_becomes_of_its_notes() {
        assert_eq!(share_notice(SHARE_COPIED, 0), SHARE_COPIED);
        assert!(share_notice(SHARE_COPIED, 1).contains("Your note stays private until"));
        assert!(share_notice(SHARE_WARNING, 2).contains("Your 2 notes stay private until"));
        // The window takes either notice down by its first words.
        assert!(SHARE_WARNING.starts_with(SHARE_COPIED));
    }

    #[test]
    fn the_share_warning_is_shown_once() {
        let dir = tempfile::tempdir().unwrap();
        assert!(!share_warned(dir.path()));
        save_share_warned(dir.path()).unwrap();
        assert!(share_warned(dir.path()));
    }

    #[test]
    fn sidebar_choice_survives_a_relaunch() {
        let dir = tempfile::tempdir().unwrap();
        assert!(!sidebar_collapsed(dir.path()), "expanded by default");
        save_sidebar_collapsed(dir.path(), true).unwrap();
        assert!(sidebar_collapsed(dir.path()));
        save_sidebar_collapsed(dir.path(), false).unwrap();
        assert!(!sidebar_collapsed(dir.path()));
    }

    #[test]
    fn interface_size_survives_a_relaunch() {
        let dir = tempfile::tempdir().unwrap();
        assert_eq!(interface_size(dir.path()), 100, "never changed");
        for percent in INTERFACE_SIZES {
            save_interface_size(dir.path(), percent).unwrap();
            assert_eq!(interface_size(dir.path()), percent);
        }
        std::fs::write(dir.path().join("shell-interface-size"), "900\n").unwrap();
        assert_eq!(interface_size(dir.path()), 100, "not an offered size");
    }

    #[test]
    fn sidebar_width_survives_a_relaunch() {
        let dir = tempfile::tempdir().unwrap();
        assert_eq!(sidebar_width(dir.path()), None, "never resized");
        save_sidebar_width(dir.path(), 263.4).unwrap();
        assert_eq!(sidebar_width(dir.path()), Some(263.));
        std::fs::write(dir.path().join("shell-sidebar-width"), "wide\n").unwrap();
        assert_eq!(
            sidebar_width(dir.path()),
            None,
            "unreadable values fall back"
        );
    }
}
