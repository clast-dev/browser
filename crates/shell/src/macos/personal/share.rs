//! The personal Chromium tabs that the person shares with an agent (#566) or
//! annotates (#352). This window hosts them, from the Chromium it already
//! runs, in one workspace of their own. The workspace is there only while it
//! has such a tab, and an agent that joined the window does not see it.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use clast_browser_sdk::{
    Client, Endpoint, Error, ErrorBody, ErrorCode, Event, Subscription, Tab, TabAgent,
    WorkspaceGrant,
};
use clast_browser_view::personal::{Pages, PersonalContext, TabHost, TabId, service_tab};
use tokio::sync::{mpsc, oneshot};

use super::Reply;
use crate::macos::Update;
use crate::sessions::SessionKey;
use crate::shares_tab;

pub(in crate::macos) enum Command {
    /// A code for an agent, which gets the tab's drafts too if `notes`.
    Copy {
        notes: bool,
    },
    Stop,
    /// The person takes this page over, or hands it back.
    Hold(bool),
    /// Has the service know the tab, for the person's notes on it, and
    /// answers with the workspace it is in.
    Annotate(oneshot::Sender<SessionKey>),
}

/// What became of a shared tab, by the tab the person shared.
pub(in crate::macos) enum ShareReply {
    /// `notes` counts the drafts that go with the code, if any were to.
    Copied {
        code: String,
        notes: Option<u64>,
    },
    /// What agents can reach through the share now.
    State(Shared),
    Failed(String),
    /// Nothing reaches the tab through the share any more.
    Ended,
}

/// A shared tab, as the window shows it.
#[derive(Clone, Default, PartialEq)]
pub(in crate::macos) struct Shared {
    /// An agent claimed the code.
    pub(in crate::macos) claimed: bool,
    pub(in crate::macos) agent: Option<TabAgent>,
    /// The shared tab and those its pages opened since.
    pub(in crate::macos) pages: HashMap<Tab, Access>,
}

#[derive(Clone, Default, PartialEq)]
pub(in crate::macos) struct Access {
    pub(in crate::macos) held: bool,
}

/// How long the workspace may take to end before Chromium goes.
const END_WITHIN: Duration = Duration::from_secs(3);

/// How long the service may take to hear of the tabs opened before a code.
const HEARD_WITHIN: Duration = Duration::from_secs(5);

type Asked = (Tab, Command);

/// The relay between the service and the person's Chromium, if one runs.
pub(super) struct Relays {
    endpoint: Option<Endpoint>,
    updates: mpsc::Sender<Update>,
    running: Option<Running>,
}

struct Running {
    /// A Chromium that started again has other tabs of the same names.
    context: Arc<PersonalContext>,
    commands: mpsc::UnboundedSender<Asked>,
    task: tokio::task::JoinHandle<()>,
}

impl Relays {
    pub(super) fn new(endpoint: Option<Endpoint>, updates: mpsc::Sender<Update>) -> Self {
        Self {
            endpoint,
            updates,
            running: None,
        }
    }

    pub(super) fn run(&mut self, tab: Tab, command: Command, context: &Arc<PersonalContext>) {
        let current = self.running.take();
        let current = current.filter(|running| Arc::ptr_eq(&running.context, context));
        let running = current.unwrap_or_else(|| {
            let (commands, received) = mpsc::unbounded_channel();
            let relay = Relay {
                endpoint: self.endpoint.clone(),
                context: context.clone(),
                updates: self.updates.clone(),
            };
            Running {
                context: context.clone(),
                commands,
                task: tokio::spawn(relay.run(received)),
            }
        });
        let _ = running.commands.send((tab, command));
        self.running = Some(running);
    }

    /// Ends every share, before Chromium closes.
    pub(super) async fn end(&mut self) {
        if let Some(Running { commands, task, .. }) = self.running.take() {
            drop(commands);
            let abort = task.abort_handle();
            if tokio::time::timeout(END_WITHIN, task).await.is_err() {
                // Or it could speak up beside the next one. Its workspace
                // ends with its connection.
                abort.abort();
            }
        }
    }
}

struct Relay {
    endpoint: Option<Endpoint>,
    context: Arc<PersonalContext>,
    updates: mpsc::Sender<Update>,
}

impl Relay {
    async fn tell(&self, reply: Reply) {
        let _ = self.updates.send(Update::Personal(reply)).await;
    }

    async fn send(&self, page: &TabId, reply: ShareReply) {
        self.tell(Reply::Share(Tab(page.0.clone()), reply)).await;
    }

    /// Waits without a workspace until a tab needs one.
    async fn run(self, mut commands: mpsc::UnboundedReceiver<Asked>) {
        while let Some((tab, command)) = commands.recv().await {
            if matches!(command, Command::Stop | Command::Hold(_)) {
                continue;
            }
            let page = TabId(tab.0.clone());
            if let Err(error) = self.serve((tab, command), &mut commands).await {
                self.send(&page, ShareReply::Failed(explain(error))).await;
            }
        }
    }

    async fn serve(
        &self,
        first: Asked,
        commands: &mut mpsc::UnboundedReceiver<Asked>,
    ) -> Result<(), Error> {
        let endpoint = self
            .endpoint
            .as_ref()
            .ok_or_else(|| Error::Protocol("no browser service".into()))?;
        // It ends with this host's connection and leaves the tabs open.
        let mut owner = endpoint.driver().await?;
        let grant = owner.browser().create_lent_workspace().await?;
        self.tell(Reply::Lent(grant.workspace.clone())).await;
        // Asked on the connection that made it: a restart ends that one.
        let listed = owner.browser().list_sessions().await?;
        let lent = listed.iter().find(|s| s.id == grant.workspace);
        let lent = lent.ok_or_else(|| Error::Protocol("no lent workspace".into()))?;
        let made = lent.created_ms;
        let context = self.context.clone();
        let done = match TabHost::connect(context, &endpoint.socket, &grant.host_token).await {
            Ok(host) => {
                self.host(endpoint, (&grant, made), host, first, commands)
                    .await
            }
            Err(error) => {
                // No host's connection was there to end it with.
                let _ = owner.browser().end_session(&grant.workspace).await;
                Err(error)
            }
        };
        self.tell(Reply::Unlent(grant.workspace)).await;
        done
    }

    async fn host(
        &self,
        endpoint: &Endpoint,
        (grant, made): (&WorkspaceGrant, u64),
        mut host: TabHost,
        first: Asked,
        commands: &mut mpsc::UnboundedReceiver<Asked>,
    ) -> Result<(), Error> {
        let connect = || Client::connect(&endpoint.socket, &grant.host_token);
        let pages = host.pages();
        let mut control = Control {
            relay: self,
            workspace: SessionKey {
                id: grant.workspace.clone(),
                created_ms: made,
            },
            pages: pages.clone(),
            client: connect().await?,
            shares: HashMap::new(),
            held: HashSet::new(),
        };
        let events = connect().await?.subscribe().await?;
        // Together: what the window asks of the service may need this host.
        let ended = tokio::select! {
            ended = host.serve() => ended,
            ended = control.run(first, events, commands) => ended,
        };
        // The host's connection must still be there for this.
        pages.release().await;
        for page in control.shares.keys() {
            self.send(page, ShareReply::Ended).await;
        }
        ended
    }
}

#[derive(Default)]
struct Share {
    /// When the code nobody claimed yet stops working, in Unix milliseconds.
    expires_at: Option<u64>,
    claimed: bool,
    /// Who claimed it.
    agent: Option<TabAgent>,
}

/// The person's side of the workspace.
struct Control<'a> {
    relay: &'a Relay,
    workspace: SessionKey,
    pages: Pages,
    client: Client,
    /// By the tab the person shared.
    shares: HashMap<TabId, Share>,
    /// The pages the person took over.
    held: HashSet<TabId>,
}

impl Control<'_> {
    /// Runs until no tab is shared or annotated.
    async fn run(
        &mut self,
        first: Asked,
        mut events: Subscription,
        commands: &mut mpsc::UnboundedReceiver<Asked>,
    ) -> Result<(), Error> {
        self.obey(first).await?;
        while !self.pages.is_empty() {
            let next = self.shares.values().filter_map(|share| share.expires_at);
            let next = next.min();
            let expired = async {
                match next {
                    Some(at) => tokio::time::sleep(until(at)).await,
                    None => std::future::pending().await,
                }
            };
            tokio::select! {
                asked = commands.recv() => match asked {
                    Some(asked) => self.obey(asked).await?,
                    None => {
                        for page in self.shares.keys() {
                            let tab = service_tab(page);
                            self.client.browser().stop_sharing(&tab).await?;
                        }
                        return Ok(());
                    }
                },
                event = events.next() => {
                    let Some(event) = event? else { return Ok(()) };
                    self.hear(event).await?;
                }
                () = expired => {
                    // An agent may have claimed it just in time.
                    self.claims().await?;
                    let late = |share: &Share| share.expires_at.is_some_and(|at| until(at).is_zero());
                    let late = self.shares.iter().filter(|(_, share)| late(share));
                    let late: Vec<TabId> = late.map(|(page, _)| page.clone()).collect();
                    for page in &late {
                        self.over(page).await;
                    }
                    self.report().await;
                }
            }
        }
        Ok(())
    }

    /// Does what the window asked. What the service refuses is said, and the
    /// other tabs go on.
    async fn obey(&mut self, (tab, command): Asked) -> Result<(), Error> {
        let page = TabId(tab.0);
        let done = match command {
            Command::Copy { notes } => self.copy(&page, notes).await,
            Command::Stop => self.stop(&page).await,
            Command::Hold(hold) => self.hold(&page, hold).await,
            Command::Annotate(answer) => self.annotate(&page, answer).await,
        };
        match done {
            Err(Error::Service(error)) => {
                let failed = ShareReply::Failed(error.message);
                self.relay.send(&page, failed).await;
                self.report().await;
                Ok(())
            }
            done => done,
        }
    }

    async fn annotate(
        &mut self,
        page: &TabId,
        answer: oneshot::Sender<SessionKey>,
    ) -> Result<(), Error> {
        self.pages.serve(page).await?;
        self.pages.annotate(page);
        self.heard(&[service_tab(page)]).await?;
        let noted = Reply::Noted(Tab(page.0.clone()), self.workspace.id.clone());
        self.relay.tell(noted).await;
        let _ = answer.send(self.workspace.clone());
        Ok(())
    }

    /// Waits until the service, which hears of new tabs on the host's
    /// connection, lists all of `told`.
    async fn heard(&mut self, told: &[Tab]) -> Result<(), Error> {
        let heard = async {
            loop {
                let listed = self.client.list_tabs().await?;
                if told.iter().all(|tab| listed.iter().any(|t| t.tab == *tab)) {
                    return Ok(());
                }
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        };
        let late = |_| Error::Protocol("the service did not hear of a tab".into());
        let heard = tokio::time::timeout(HEARD_WITHIN, heard).await;
        heard.map_err(late)?
    }

    async fn copy(&mut self, page: &TabId, notes: bool) -> Result<(), Error> {
        self.pages.serve(page).await?;
        // A tab opened before the code is not for it, so the service must
        // have heard of that tab first.
        let pages = self.pages.clone();
        let settled = pages.settled().await?;
        self.heard(&settled.told()).await?;
        let (browser, tab) = (self.client.browser(), service_tab(page));
        let made = match notes {
            true => browser.share_tab_with_notes(&tab).await,
            false => browser.share_tab(&tab).await,
        };
        let made = made.map_err(|error| match error {
            Error::Service(body) if body.code == ErrorCode::Busy => {
                let message = "An agent already has this tab. Choose Stop Sharing first.".into();
                Error::Service(ErrorBody { message, ..body })
            }
            error => error,
        })?;
        settled.copied(page);
        let share = Share {
            expires_at: Some(made.expires_at),
            ..Share::default()
        };
        self.shares.insert(page.clone(), share);
        let copied = ShareReply::Copied {
            code: made.code,
            notes: notes.then_some(made.notes),
        };
        self.relay.send(page, copied).await;
        self.report().await;
        Ok(())
    }

    async fn stop(&mut self, page: &TabId) -> Result<(), Error> {
        if self.shares.contains_key(page) {
            let browser = self.client.browser();
            browser.stop_sharing(&service_tab(page)).await?;
            self.over(page).await;
            self.report().await;
        }
        Ok(())
    }

    async fn hold(&mut self, page: &TabId, hold: bool) -> Result<(), Error> {
        if !self.pages.has_agent(page) {
            return Ok(());
        }
        let tab = service_tab(page);
        // First, so that no load starts between the two. The notes may hold
        // it, and then this fails.
        let had = self.pages.hold(page, true);
        let browser = self.client.browser();
        let done = if hold {
            browser.take_over(&tab).await
        } else {
            browser.hand_back(&tab).await
        };
        self.pages.hold(page, if done.is_ok() { hold } else { had });
        done?;
        if hold {
            self.held.insert(page.clone());
        } else {
            self.held.remove(page);
        }
        self.report().await;
        Ok(())
    }

    async fn hear(&mut self, event: Event) -> Result<(), Error> {
        match event {
            // The first comes with a claim, also from an older service.
            Event::TabAgent { tab, .. } => {
                let page = self.pages.page(&Tab(tab));
                if page.is_none_or(|page| !self.shares.contains_key(&page)) {
                    return Ok(());
                }
                self.claims().await?;
            }
            Event::SharesChanged => self.claims().await?,
            Event::Lagged { .. } => {
                self.claims().await?;
                self.lost_holds().await;
            }
            // The person's notes hold the tab too, on their own connection.
            Event::TakenOver { tab } => self.taken(tab, true),
            Event::HandedBack { tab, .. } => self.taken(tab, false),
            Event::TabOpened { .. } | Event::TabClosed { .. } => {}
            _ => return Ok(()),
        }
        let closed = self.shares.keys().filter(|p| self.pages.tab(p).is_none());
        let closed: Vec<TabId> = closed.cloned().collect();
        for page in &closed {
            self.over(page).await;
        }
        self.report().await;
        Ok(())
    }

    fn taken(&self, tab: String, held: bool) {
        if let Some(page) = self.pages.page(&Tab(tab)) {
            self.pages.hold(&page, held || self.held.contains(&page));
        }
    }

    /// Finds out which tabs the person's notes hold, when it was not heard:
    /// the service lets nobody else take those.
    async fn lost_holds(&mut self) {
        for page in self.pages.noted() {
            if !self.held.contains(&page) {
                let tab = service_tab(&page);
                let free = self.client.browser().take_over(&tab).await.is_ok();
                if free {
                    let _ = self.client.browser().hand_back(&tab).await;
                }
                self.pages.hold(&page, !free);
            }
        }
    }

    /// Reads which shared tabs an agent has, and ends the shares whose agent
    /// is gone.
    async fn claims(&mut self) -> Result<(), Error> {
        let grants = self.client.browser().grants(None).await?;
        let mut left = Vec::new();
        for (page, share) in &mut self.shares {
            let had = share.claimed;
            let tab = service_tab(page);
            share.claimed = shares_tab(&grants, &tab);
            let mut grants = grants.iter();
            let grant = grants.find(|grant| grant.tab.as_ref() == Some(&tab.0));
            share.agent = grant.and_then(|grant| {
                Some(TabAgent {
                    grant: grant.grant.clone(),
                    name: grant.name.clone(),
                    mark: grant.mark.clone()?,
                })
            });
            if share.claimed {
                share.expires_at = None;
            } else if had {
                left.push(page.clone());
            }
        }
        for page in &left {
            self.over(page).await;
        }
        Ok(())
    }

    /// No agent has `page` any more, or can get it with its last code.
    async fn over(&mut self, page: &TabId) {
        self.shares.remove(page);
        self.pages.unshare(page);
        self.relay.send(page, ShareReply::Ended).await;
    }

    /// Tells the window and the host who has which tab.
    async fn report(&mut self) {
        let claimed = self.shares.iter().filter(|(_, share)| share.claimed);
        let claimed = claimed.map(|(page, _)| page.clone()).collect();
        self.pages.agents_have(claimed).await;
        // The person holds a tab only against an agent.
        let pages = &self.pages;
        for page in self.held.extract_if(|page| !pages.has_agent(page)) {
            pages.hold(&page, false);
            let browser = self.client.browser();
            let _ = browser.hand_back(&service_tab(&page)).await;
        }
        self.pages.forget_unused().await;
        for (shared, share) in &self.shares {
            let access = |page: TabId| {
                let held = self.held.contains(&page);
                (Tab(page.0), Access { held })
            };
            let pages = self.pages.reached(shared).into_iter().map(access);
            let state = ShareReply::State(Shared {
                claimed: share.claimed,
                agent: share.agent.clone(),
                pages: pages.collect(),
            });
            self.relay.send(shared, state).await;
        }
    }
}

fn until(unix_ms: u64) -> Duration {
    (UNIX_EPOCH + Duration::from_millis(unix_ms))
        .duration_since(SystemTime::now())
        .unwrap_or_default()
}

/// Never quotes an answer that may hold a code.
fn explain(error: Error) -> String {
    match error {
        Error::Service(error) => error.message,
        _ => "The browser did not answer. Try again.".into(),
    }
}

#[cfg(test)]
mod tests;
