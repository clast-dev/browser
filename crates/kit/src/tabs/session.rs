use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;

use clast_browser_sdk::{
    Client, Endpoint, Error, ErrorCode, Event, LoadState, Result, Subscription, Tab, TabSummary,
};
use tokio::task::{AbortHandle, Id, JoinError, JoinSet};

use super::{Abilities, Load, PageHost, Surface, TabCommand, Tabs};
use crate::watched_input::SERVICE_STOPPED;
use crate::{ActionError, navigation_url};

type LoadResult = std::result::Result<(), String>;
type LoadCompletion = std::result::Result<(Id, LoadResult), JoinError>;

/// What [`TabSession::recv`] waited for.
pub enum TabEvent {
    /// To be handed to [`TabSession::apply`], which changes the tabs.
    Browser(Event),
    /// A load this session started ended. The tabs already say how.
    LoadFinished,
}

/// A window's connection to its workspace, with the [`Tabs`] it keeps and
/// the loads it started. The window shows the tabs again after each call.
///
/// Only [`Self::recv`] may be dropped before it ends, as in a `select!`.
/// Await every other call to its end: they share one connection, and one
/// dropped halfway leaves it unusable.
pub struct TabSession {
    requests: Client,
    events: Subscription,
    endpoint: Endpoint,
    token: String,
    tabs: Tabs,
    abilities: Abilities,
    loads: JoinSet<LoadResult>,
    running: HashMap<String, AbortHandle>,
    host: Option<Arc<dyn PageHost>>,
}

impl TabSession {
    /// Connects as the person ([`Endpoint::person_token`]). Also returns the
    /// service's list, for what else the app keeps per tab.
    pub async fn connect(endpoint: &Endpoint) -> Result<(Self, Vec<TabSummary>)> {
        let token = endpoint.person_token().await?;
        let events = subscribe(endpoint, &token).await?;
        let mut requests = Client::connect(&endpoint.socket, &token).await?;
        let mut tabs = Tabs::default();
        let listing = match requests.list_tabs().await {
            Err(error) if error.code() == Some(ErrorCode::BrowserCrashed) => {
                // A crash before subscription may only be reported by this receipt.
                tabs.apply(&Event::BrowserExited { crashed: true });
                requests.list_tabs().await?
            }
            result => result?,
        };
        tabs.replace(listing.clone());
        let abilities = match requests.workspace_capabilities().await {
            Ok(capabilities) => Abilities::from(&capabilities),
            // It does not say, so each request finds out.
            Err(Error::Service(_)) => Abilities::ALL,
            Err(error) => return Err(error),
        };
        let session = Self {
            requests,
            events,
            endpoint: endpoint.clone(),
            token,
            tabs,
            abilities,
            loads: JoinSet::new(),
            running: HashMap::new(),
            host: None,
        };
        Ok((session, listing))
    }

    /// From now on `host` loads pages in the tabs the person holds.
    pub fn set_host(&mut self, host: Arc<dyn PageHost>) {
        self.host = Some(host);
    }

    pub fn tabs(&self) -> &Tabs {
        &self.tabs
    }

    /// What the workspace's browser can do.
    pub fn abilities(&self) -> Abilities {
        self.abilities
    }

    /// How the window shows these tabs.
    pub fn surface(&self) -> Surface {
        match self.host {
            Some(_) => Surface::Native,
            None => Surface::Streamed,
        }
    }

    /// Carries out what the person asked for, if the browser can.
    pub async fn control(&mut self, command: TabCommand) -> std::result::Result<(), ActionError> {
        if let Some(missing) = command.missing(|need| self.abilities.supports(need)) {
            return Err(ActionError::Unsupported(missing));
        }
        match command {
            TabCommand::Open(address) => {
                let address = address.as_deref().map(navigation_url).transpose()?;
                self.open(address).await?;
            }
            TabCommand::Select(tab) => self.select(tab).await?,
            TabCommand::Close(tab) => self.close(&tab).await?,
            TabCommand::Load(tab, Load::Address(address)) => {
                let address = Load::Address(navigation_url(&address)?);
                self.load(tab, address).await?;
            }
            TabCommand::Load(tab, load) => self.load(tab, load).await?,
            TabCommand::Stop(tab) => self.stop(&tab).await?,
        }
        Ok(())
    }

    /// The connection for the window's other requests, one at a time. The
    /// service ties a tab the person holds to it.
    pub fn requests(&mut self) -> &mut Client {
        &mut self.requests
    }

    /// The socket and token for a second connection, for a call that must
    /// not wait behind [`Self::requests`].
    pub fn access(&self) -> (PathBuf, String) {
        (self.endpoint.socket.clone(), self.token.clone())
    }

    /// Opens a tab and shows it, on `address` if there is one.
    pub async fn open(&mut self, address: Option<String>) -> Result<()> {
        let tab = match self.requests.open_tab(None).await {
            // The first call after a crash can be the workspace's
            // crash receipt. The service accepts a new tab after it.
            Err(error) if error.code() == Some(ErrorCode::BrowserCrashed) => {
                self.requests.open_tab(None).await?
            }
            result => result?,
        };
        self.tabs.opened(tab.clone());
        self.tabs.active = Some(tab.clone());
        match address {
            Some(address) => self.load(tab, Load::Address(address)).await,
            None => Ok(()),
        }
    }

    /// Shows a tab. Selection is local to the window: this confirms the tab
    /// still exists on the service, and its metadata keeps coming from events.
    pub async fn select(&mut self, tab: Tab) -> Result<()> {
        self.refresh_history(&tab).await?;
        self.tabs.show(tab);
        Ok(())
    }

    /// Shows an open tab with no service round trip. History flags come from
    /// later events. False when the tab is gone.
    pub fn select_now(&mut self, tab: &Tab) -> bool {
        self.tabs.select(tab)
    }

    /// Loads the shown tab's page again if it is asleep.
    pub async fn wake(&mut self, tab: Tab) -> Result<()> {
        // `loading` clears on load events while the load task still runs, so
        // the running loads decide whether one is in flight.
        if self.tabs.active.as_ref() == Some(&tab)
            && self.tabs.active().is_some_and(|tab| !tab.loading)
            && !self.running.contains_key(&tab.0)
        {
            self.start(tab, None).await?;
        }
        Ok(())
    }

    pub async fn close(&mut self, tab: &Tab) -> Result<()> {
        if self.host.is_some() && self.tabs.get(tab).is_some_and(|tab| tab.held_by_you) {
            // The host queues Close behind local navigation.
            self.cancel_load(&tab.0);
        }
        self.requests.close_tab(tab).await?;
        self.cancel_load(&tab.0);
        Ok(())
    }

    /// Starts a load and returns once it runs. Its end is a
    /// [`TabEvent::LoadFinished`].
    pub async fn load(&mut self, tab: Tab, load: Load) -> Result<()> {
        self.start(tab, Some(load)).await
    }

    pub async fn take_control(&mut self, tab: &Tab) -> Result<()> {
        self.requests.browser().take_over(tab).await?;
        if let Some(tab) = self.tabs.tab_mut(&tab.0) {
            tab.held_by_you = true;
        }
        Ok(())
    }

    pub async fn hand_back(&mut self, tab: &Tab) -> Result<()> {
        if self.running.contains_key(&tab.0) {
            self.stop(tab).await?;
        }
        self.requests.browser().hand_back(tab).await?;
        if let Some(tab) = self.tabs.tab_mut(&tab.0) {
            tab.held_by_you = false;
        }
        Ok(())
    }

    /// Runs `load` in `tab`, or only wakes its page.
    async fn start(&mut self, tab: Tab, load: Option<Load>) -> Result<()> {
        let Some(open) = self.tabs.tab_mut(&tab.0) else {
            return Ok(());
        };
        let held = open.held_by_you && load.is_some();
        let local = self.host.clone().filter(|_| held);
        if held && local.is_none() {
            // Only this connection may mutate the leased tab, and it can
            // serve Stop only after an SDK navigation returns.
            open.navigation_error =
                Some("Hand back control to navigate this tab without a native view.".into());
            return Ok(());
        }
        // Some hosted engines support Navigate without the History capability
        // required by Stop. Let their navigation request decide what can run.
        if load.is_some() {
            match self.stop(&tab).await {
                Err(error) if error.code() == Some(ErrorCode::Unsupported) => {}
                result => result?,
            }
        }
        let Some(open) = self.tabs.tab_mut(&tab.0) else {
            return Ok(());
        };
        open.loading = true;
        open.navigation_error = None;
        let (socket, token) = self.access();
        let id = tab.0.clone();
        let handle = self.loads.spawn(async move {
            // A Client serves one request at a time. Keep the session's
            // request connection free for tab controls and event handling.
            let connect = async || {
                Client::connect(&socket, &token)
                    .await
                    .map_err(|e| e.to_string())
            };
            // Keep the lease connection available for Stop while the host loads.
            if let (Some(host), Some(load)) = (local, &load) {
                if host.asleep(&tab) {
                    let mut client = connect().await?;
                    client.snapshot(&tab).await.map_err(why)?;
                }
                return host.navigate(&tab, load.clone()).await;
            }
            let mut client = connect().await?;
            match load {
                // A read wakes the page without issuing another navigation.
                None => client.snapshot(&tab).await.map(|_| ()),
                Some(Load::Address(url)) => client.navigate(&tab, &url).await,
                Some(Load::Back) => client.back(&tab).await,
                Some(Load::Forward) => client.forward(&tab).await,
                Some(Load::Reload) => client.reload(&tab).await,
            }
            .map_err(why)
        });
        self.running.insert(id, handle);
        Ok(())
    }

    fn cancel_load(&mut self, tab: &str) -> Option<Id> {
        let handle = self.running.remove(tab)?;
        handle.abort();
        Some(handle.id())
    }

    /// Ends the tab's load, whoever started it.
    pub async fn stop(&mut self, tab: &Tab) -> Result<()> {
        if let Some(id) = self.cancel_load(&tab.0) {
            // Let the cancelled task close its socket before sending Stop
            // on the window's separate request connection.
            while let Some(completed) = self.loads.join_next_with_id().await {
                if completed.as_ref().map_or_else(JoinError::id, |(id, _)| *id) == id {
                    break;
                }
                finish_load(&mut self.tabs, &mut self.running, completed);
            }
            if let Some(tab) = self.tabs.tab_mut(&tab.0) {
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
        if let Some(tab) = self.tabs.tab_mut(&tab.0) {
            tab.set_browser_loading(false);
        }
        Ok(())
    }

    /// Waits for an event of the workspace or the end of a load. Safe to
    /// cancel. An error means the connection is lost.
    pub async fn recv(&mut self) -> Result<TabEvent> {
        tokio::select! {
            event = self.events.next() => event?
                .map(TabEvent::Browser)
                .ok_or_else(|| Error::Protocol(SERVICE_STOPPED.into())),
            completed = self.loads.join_next_with_id(), if !self.loads.is_empty() => {
                finish_load(&mut self.tabs, &mut self.running, completed.expect("nonempty load set"));
                Ok(TabEvent::LoadFinished)
            }
        }
    }

    /// Applies a received event. After missed events it subscribes again and
    /// returns the service's list, as [`Self::connect`] does.
    pub async fn apply(&mut self, event: &Event) -> Result<Option<Vec<TabSummary>>> {
        self.tabs.apply(event);
        match event {
            Event::Lagged { .. } => {
                self.events = subscribe(&self.endpoint, &self.token).await?;
                let listing = self.relist().await?;
                let tabs = &self.tabs;
                self.running.retain(|id, handle| {
                    let exists = tabs.tabs().iter().any(|tab| &tab.tab.0 == id);
                    if !exists {
                        handle.abort();
                    }
                    exists
                });
                return Ok(Some(listing));
            }
            // A tab that a shared one's page opened comes with its agents.
            Event::SharesChanged => self.refresh_shares().await?,
            Event::TabOpened { .. } if self.shares_tabs() => self.refresh_shares().await?,
            Event::TabClosed { tab } => {
                self.cancel_load(tab);
            }
            Event::BrowserExited { .. } => {
                self.loads.abort_all();
                self.running.clear();
            }
            // These events do not say where the history leads now.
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
        Ok(None)
    }

    fn shares_tabs(&self) -> bool {
        let mut tabs = self.tabs.tabs().iter();
        tabs.any(|tab| !tab.shared_with.is_empty())
    }

    async fn refresh_shares(&mut self) -> Result<()> {
        match self.requests.list_tabs().await {
            Ok(listing) => self.tabs.share(listing),
            // The tabs are as they were, and so is the connection.
            Err(Error::Service(_)) => {}
            Err(error) => return Err(error),
        }
        Ok(())
    }

    /// Reads the service's list again, for a tab the app heard of before its
    /// event came.
    pub async fn relist(&mut self) -> Result<Vec<TabSummary>> {
        let listing = self.requests.list_tabs().await?;
        self.tabs.replace(listing.clone());
        Ok(listing)
    }

    async fn refresh_history(&mut self, id: &Tab) -> Result<()> {
        let info = self.requests.tab_info(id).await?;
        if let Some(tab) = self.tabs.tab_mut(&id.0) {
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

fn finish_load(
    tabs: &mut Tabs,
    running: &mut HashMap<String, AbortHandle>,
    result: LoadCompletion,
) {
    let (id, error) = match result {
        Ok((id, result)) => (id, result.err()),
        Err(error) if error.is_cancelled() => return,
        Err(error) => (error.id(), Some(format!("Navigation task failed: {error}"))),
    };
    let Some((tab, _)) = running.iter().find(|(_, handle)| handle.id() == id) else {
        // The tab closed or this load was superseded.
        return;
    };
    let tab = tab.clone();
    running.remove(&tab);
    if let Some(tab) = tabs.tab_mut(&tab) {
        tab.loading = tab.browser_loading;
        tab.navigation_error = error;
    }
}

/// Why a load failed, for a person: without the name of the service's code.
fn why(error: Error) -> String {
    match error {
        Error::Service(body) => body.message,
        error => error.to_string(),
    }
}

#[cfg(test)]
mod tests {
    use clast_browser_sdk::ErrorBody;

    use super::*;

    #[test]
    fn a_person_reads_the_reason_without_the_code() {
        let refused = Error::Service(ErrorBody {
            code: ErrorCode::NavigationFailed,
            message: "navigation failed: No route.".into(),
        });
        assert_eq!(why(refused), "navigation failed: No route.");
    }

    #[tokio::test]
    async fn panicked_load_only_fails_its_own_tab() {
        let mut tabs = Tabs::default();
        for id in ["healthy", "panicked"] {
            tabs.opened(Tab(id.into()));
            tabs.tab_mut(id).unwrap().loading = true;
        }
        let mut tasks = JoinSet::new();
        let healthy = tasks.spawn(std::future::pending());
        let panicked = tasks.spawn(async { panic!("injected navigation panic") });
        let mut running =
            HashMap::from([("healthy".into(), healthy), ("panicked".into(), panicked)]);

        finish_load(
            &mut tabs,
            &mut running,
            tasks.join_next_with_id().await.unwrap(),
        );

        assert!(tabs.active().unwrap().loading);
        assert!(tabs.active().unwrap().navigation_error.is_none());
        assert_eq!(running.len(), 1);
        let failed = tabs.tab_mut("panicked").unwrap();
        assert!(!failed.loading);
        assert!(
            failed
                .navigation_error
                .as_deref()
                .unwrap()
                .contains("injected navigation panic")
        );
    }
}
