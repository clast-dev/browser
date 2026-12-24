//! Copy for Agent on a personal Chromium tab (#566). Each shared tab has a
//! relay with a workspace of its own, which this window hosts from the
//! Chromium it already runs. The workspace starts with the first code and
//! ends with the share, so the service reaches the tab only in between, and
//! an agent that joined the window does not see it.

use std::collections::{HashMap, HashSet};
use std::sync::{Arc, OnceLock};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use clast_browser_sdk::{
    Client, Endpoint, Error, ErrorCode, Event, Subscription, Tab, TabAgent, WorkspaceGrant,
};
use clast_browser_view::personal::{Pages, PersonalContext, Served, TabHost, TabId};
use tokio::sync::{mpsc, oneshot};

use super::Reply;
use crate::macos::Update;
use crate::shares_tab;

#[derive(Clone, Copy)]
pub(in crate::macos) enum Command {
    Copy,
    Stop,
    /// The person takes this page over, or hands it back.
    Hold(bool),
}

/// What a relay is asked to do with a page.
enum Ask {
    Do(Command),
    /// Another share gets the page. Answers whether the person held it.
    GiveUp(oneshot::Sender<bool>),
}

pub(in crate::macos) enum ShareReply {
    /// A share has this workspace, which is no session of its own.
    Workspace(String),
    Copied {
        code: String,
    },
    /// What agents can reach through the share now.
    State(Shared),
    Failed(String),
    /// Nothing reaches the tab any more.
    Ended,
}

/// A shared tab, as the window shows it.
#[derive(Clone, Default, PartialEq)]
pub(in crate::macos) struct Shared {
    /// An agent claimed the code.
    pub(in crate::macos) claimed: bool,
    /// The shared tab and those its pages opened since.
    pub(in crate::macos) pages: HashMap<Tab, Access>,
}

#[derive(Clone, Default, PartialEq)]
pub(in crate::macos) struct Access {
    pub(in crate::macos) agent: Option<TabAgent>,
    pub(in crate::macos) held: bool,
}

/// How long an ending share may take before Chromium goes.
const END_WITHIN: Duration = Duration::from_secs(3);

/// How long the service may take to hear of the tabs opened before a code.
const HEARD_WITHIN: Duration = Duration::from_secs(5);

/// The relays of the shared tabs.
pub(super) struct Relays {
    endpoint: Option<Endpoint>,
    updates: mpsc::Sender<Update>,
    running: Vec<Relay>,
}

struct Relay {
    tab: Tab,
    commands: mpsc::UnboundedSender<(Tab, Ask)>,
    task: tokio::task::JoinHandle<()>,
    /// What it serves, once it does.
    pages: Arc<OnceLock<Served>>,
    /// Told to stop, so it takes no new code.
    stopping: bool,
}

impl Relay {
    /// Whether it may have `tab`, its own or one opened from it.
    fn may_have(&self, tab: &Tab) -> bool {
        let page = TabId(tab.0.clone());
        self.tab == *tab || self.pages.get().is_none_or(|served| served.has(&page))
    }
}

impl Relays {
    pub(super) fn new(endpoint: Option<Endpoint>, updates: mpsc::Sender<Update>) -> Self {
        Self {
            endpoint,
            updates,
            running: Vec::new(),
        }
    }

    pub(super) fn run(&mut self, tab: Tab, command: Command, context: &Arc<PersonalContext>) {
        self.running.retain(|relay| !relay.task.is_finished());
        match command {
            // The one that has the page acts.
            Command::Hold(_) => {
                for relay in &self.running {
                    let _ = relay.commands.send((tab.clone(), Ask::Do(command)));
                }
            }
            Command::Stop => {
                for relay in self.running.iter_mut().filter(|relay| relay.tab == tab) {
                    relay.stopping = true;
                    let _ = relay.commands.send((tab.clone(), Ask::Do(command)));
                }
            }
            Command::Copy => {
                // One that is ending takes no more commands: start another.
                let copy = |commands: &mpsc::UnboundedSender<_>| {
                    commands.send((tab.clone(), Ask::Do(command))).is_ok()
                };
                let mut current = self.running.iter().filter(|r| r.tab == tab && !r.stopping);
                if !current.any(|relay| copy(&relay.commands)) {
                    // One share has a page at a time, so that the person's
                    // hold on it and the agent's keys have one owner.
                    let owners = self.running.iter().filter(|relay| relay.may_have(&tab));
                    let given = owners.filter_map(|relay| {
                        let (given, answer) = oneshot::channel();
                        let ask = (tab.clone(), Ask::GiveUp(given));
                        relay.commands.send(ask).ok().map(|()| answer)
                    });
                    let given = given.collect();
                    let (commands, received) = mpsc::unbounded_channel();
                    copy(&commands);
                    let share = Share {
                        endpoint: self.endpoint.clone(),
                        context: context.clone(),
                        tab: tab.clone(),
                        updates: self.updates.clone(),
                        pages: Arc::default(),
                    };
                    let pages = share.pages.clone();
                    let task = tokio::spawn(share.run(given, received));
                    self.running.push(Relay {
                        tab,
                        commands,
                        task,
                        pages,
                        stopping: false,
                    });
                }
            }
        }
    }

    /// Ends every share, before Chromium closes.
    pub(super) async fn end(&mut self) {
        let ending: Vec<_> = self.running.drain(..).map(|relay| relay.task).collect();
        let all = async {
            for task in ending {
                let _ = task.await;
            }
        };
        let _ = tokio::time::timeout(END_WITHIN, all).await;
    }
}

struct Share {
    endpoint: Option<Endpoint>,
    context: Arc<PersonalContext>,
    tab: Tab,
    updates: mpsc::Sender<Update>,
    pages: Arc<OnceLock<Served>>,
}

impl Share {
    async fn send(&self, reply: ShareReply) {
        let reply = Reply::Share(self.tab.clone(), reply);
        let _ = self.updates.send(Update::Personal(reply)).await;
    }

    /// Runs once the shares that had the tab have `given` it up.
    async fn run(
        self,
        given: Vec<oneshot::Receiver<bool>>,
        mut commands: mpsc::UnboundedReceiver<(Tab, Ask)>,
    ) {
        let mut held = false;
        for given in given {
            // One that ends drops its requests last, once it holds nothing.
            held |= given.await.unwrap_or_default();
        }
        if let Err(error) = self.serve(held, &mut commands).await {
            self.send(ShareReply::Failed(explain(error))).await;
        }
        self.send(ShareReply::Ended).await;
    }

    async fn serve(
        &self,
        held: bool,
        commands: &mut mpsc::UnboundedReceiver<(Tab, Ask)>,
    ) -> Result<(), Error> {
        let endpoint = self
            .endpoint
            .as_ref()
            .ok_or_else(|| Error::Protocol("no browser service".into()))?;
        // It ends with this host's connection and leaves the tabs open.
        let mut owner = endpoint.driver().await?;
        let grant = owner.browser().create_lent_workspace().await?;
        self.send(ShareReply::Workspace(grant.workspace.clone()))
            .await;
        let page = TabId(self.tab.0.clone());
        let context = self.context.clone();
        let host = TabHost::connect(context, &page, &endpoint.socket, &grant.host_token).await;
        match host {
            Ok(host) => self.host(endpoint, &grant, host, held, commands).await,
            Err(error) => {
                // No host's connection may have been there to end it with.
                let _ = owner.browser().end_session(&grant.workspace).await;
                Err(error)
            }
        }
    }

    async fn host(
        &self,
        endpoint: &Endpoint,
        grant: &WorkspaceGrant,
        mut host: TabHost,
        held: bool,
        commands: &mut mpsc::UnboundedReceiver<(Tab, Ask)>,
    ) -> Result<(), Error> {
        let connect = || Client::connect(&endpoint.socket, &grant.host_token);
        let pages = host.pages();
        let _ = self.pages.set(pages.served());
        let control = Control {
            share: self,
            root: host.tab(),
            pages: pages.clone(),
            client: connect().await?,
            expires_at: None,
            agents: HashMap::new(),
            held: HashSet::new(),
            shared: Shared::default(),
        };
        let events = connect().await?.subscribe().await?;
        // Together: what the window asks of the service may need this host.
        let ended = tokio::select! {
            ended = host.serve() => ended,
            ended = control.run(held, events, commands) => ended,
        };
        // The host's connection must still be there for this.
        pages.release().await;
        ended
    }
}

/// The person's side of a share.
struct Control<'a> {
    share: &'a Share,
    /// The shared tab, as the service names it.
    root: Tab,
    pages: Pages,
    client: Client,
    /// When the code nobody claimed yet stops working, in Unix milliseconds.
    expires_at: Option<u64>,
    /// The agent that opened each page or last acted in it.
    agents: HashMap<TabId, Option<TabAgent>>,
    /// The pages the person took over.
    held: HashSet<TabId>,
    shared: Shared,
}

impl Control<'_> {
    /// Runs until the share is over: stopped, ended by the service, or
    /// copied and never claimed.
    async fn run(
        mut self,
        held: bool,
        mut events: Subscription,
        commands: &mut mpsc::UnboundedReceiver<(Tab, Ask)>,
    ) -> Result<(), Error> {
        if held {
            Self::heard(&mut self.client, std::slice::from_ref(&self.root)).await?;
            self.hold(self.share.tab.clone(), true).await?;
        }
        loop {
            let expired = async {
                match self.expires_at {
                    Some(at) => tokio::time::sleep(until(at)).await,
                    None => std::future::pending().await,
                }
            };
            tokio::select! {
                command = commands.recv() => match command {
                    None | Some((_, Ask::Do(Command::Stop))) => {
                        return self.client.browser().stop_sharing(&self.root).await;
                    }
                    Some((_, Ask::Do(Command::Copy))) => self.copy().await?,
                    Some((tab, Ask::Do(Command::Hold(hold)))) => self.hold(tab, hold).await?,
                    Some((tab, Ask::GiveUp(given))) => {
                        let page = TabId(tab.0);
                        self.pages.give_up(&page).await?;
                        self.agents.remove(&page);
                        let _ = given.send(self.held.remove(&page));
                        self.report().await;
                    }
                },
                event = events.next() => {
                    let Some(event) = event? else { return Ok(()) };
                    if !self.hear(event).await? {
                        return Ok(());
                    }
                }
                () = expired => {
                    // An agent may have claimed it just in time.
                    self.expires_at = None;
                    self.claims().await?;
                    if !self.shared.claimed {
                        return Ok(());
                    }
                    self.report().await;
                }
            }
        }
    }

    /// Waits until the service lists all of `told`.
    async fn heard(client: &mut Client, told: &[Tab]) -> Result<(), Error> {
        let heard = async {
            loop {
                let listed = client.list_tabs().await?;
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

    async fn copy(&mut self) -> Result<(), Error> {
        // The service hears of new tabs on the host's connection, and counts
        // to the code only those that come after it.
        let settled = self.pages.settled().await?;
        Self::heard(&mut self.client, &settled.told()).await?;
        let share = match self.client.browser().share_tab(&self.root).await {
            Err(Error::Service(error)) if error.code == ErrorCode::Busy => {
                let message = "An agent already has this tab. Choose Stop Sharing first.";
                self.share.send(ShareReply::Failed(message.into())).await;
                return Ok(());
            }
            share => share?,
        };
        settled.copied();
        self.expires_at = Some(share.expires_at);
        let copied = ShareReply::Copied { code: share.code };
        self.share.send(copied).await;
        self.report().await;
        Ok(())
    }

    async fn hold(&mut self, page: Tab, hold: bool) -> Result<(), Error> {
        let page = TabId(page.0);
        let Some(tab) = self.pages.tab(&page) else {
            return Ok(());
        };
        // First, so that no load starts between the two.
        self.pages.hold(&page, true);
        let browser = self.client.browser();
        let done = if hold {
            browser.take_over(&tab).await
        } else {
            browser.hand_back(&tab).await
        };
        let had = self.held.contains(&page);
        self.pages
            .hold(&page, if done.is_ok() { hold } else { had });
        match done {
            Ok(()) => {}
            Err(Error::Service(error)) => {
                self.share.send(ShareReply::Failed(error.message)).await;
                return Ok(());
            }
            Err(error) => return Err(error),
        }
        if hold {
            self.held.insert(page);
        } else {
            self.held.remove(&page);
        }
        self.report().await;
        Ok(())
    }

    /// False once the agent's access ended.
    async fn hear(&mut self, event: Event) -> Result<bool, Error> {
        match event {
            Event::TabAgent { tab, agent } => {
                let tab = Tab(tab);
                let Some(page) = self.pages.page(&tab) else {
                    return Ok(true);
                };
                self.agents.insert(page, agent);
                if tab == self.root && !self.claims().await? {
                    return Ok(false);
                }
            }
            Event::Lagged { .. } => {
                for tab in self.client.list_tabs().await? {
                    if let Some(page) = self.pages.page(&tab.tab) {
                        self.agents.insert(page, tab.agent);
                    }
                }
                if !self.claims().await? {
                    return Ok(false);
                }
            }
            Event::TabOpened { .. } | Event::TabClosed { .. } => {}
            _ => return Ok(true),
        }
        self.report().await;
        Ok(true)
    }

    /// Reads whether an agent has the tab. False once one had it and lost it.
    async fn claims(&mut self) -> Result<bool, Error> {
        let had = self.shared.claimed;
        let grants = self.client.browser().grants(None).await?;
        self.shared.claimed = shares_tab(&grants, &self.root);
        if self.shared.claimed {
            self.expires_at = None;
        }
        Ok(self.shared.claimed || !had)
    }

    async fn report(&mut self) {
        let root = TabId(self.share.tab.0.clone());
        let access = |page: TabId| {
            // Its agent has a tab from the start, also before it acts there.
            let known = |page| self.agents.get(page).cloned().flatten();
            let agent = known(&page).or_else(|| known(&root));
            let held = self.held.contains(&page);
            (Tab(page.0), Access { agent, held })
        };
        self.shared.pages = self.pages.list().into_iter().map(access).collect();
        (self.pages.agent_has(self.shared.claimed, &self.held)).await;
        let state = ShareReply::State(self.shared.clone());
        self.share.send(state).await;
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
        _ => "The browser did not answer. Copy the tab for the agent again.".into(),
    }
}

#[cfg(test)]
mod tests {
    use clast_browser_engine_fake::FakeEngine;
    use clast_browser_sdk::{Gesture, Origin, Role, Unit, UploadSource};
    use clast_browser_view::personal::{DriveInput, Personal};

    use super::*;

    /// Counts its loads, so that a reload shows; the title follows the field.
    const PAGE: &str = "<!doctype html><title>start</title>
        <input aria-label='Name' oninput='document.title = this.value + n'>
        <button onclick='document.title = confirm(\"Sure?\") ? \"yes\" : \"no\"'>Ask</button>
        <button onclick='document.title = \"clicked\" + n'>Go</button>
        <a href='other.html' target='_blank'>Open</a>
        <input type=file multiple aria-label='Files' onchange='document.title =
            [...this.files].map(f => f.name + \":\" + f.size).join(\" \")'>
        <button id=pad style='position:absolute;top:3000px;left:50px;width:200px;height:200px;
            border:0;padding:0'>Pad</button>
        <script>
            const n = sessionStorage.n = +(sessionStorage.n || 0) + 1;
            const at = e => {
                const box = pad.getBoundingClientRect();
                return Math.round(e.clientX - box.x) + ',' + Math.round(e.clientY - box.y)
                    + (e.shiftKey ? 'S' : '');
            };
            pad.onmousedown = e => { document.title = 'down ' + at(e) };
            document.onmouseup = e => {
                if (document.title.startsWith('down')) document.title += ' up ' + at(e);
            };
        </script>";

    struct Fixture {
        dir: tempfile::TempDir,
        endpoint: Endpoint,
        service: Arc<clast_browser_service::Service>,
        personal: Personal,
        relays: Relays,
        updates: mpsc::Receiver<Update>,
    }

    impl Fixture {
        async fn start() -> Self {
            let dir = tempfile::tempdir().unwrap();
            let endpoint = Endpoint {
                socket: dir.path().join("browser.sock"),
                state_dir: Some(dir.path().to_owned()),
                token: None,
                host_token: None,
            };
            let files = dir.path().join("files");
            let (service, owner) = clast_browser_service::Service::new(FakeEngine, files);
            std::fs::write(dir.path().join("owner-token"), owner).unwrap();
            let listener = tokio::net::UnixListener::bind(&endpoint.socket).unwrap();
            tokio::spawn(service.clone().serve(listener));
            std::fs::write(dir.path().join("page.html"), PAGE).unwrap();
            std::fs::write(dir.path().join("other.html"), "<title>other</title>").unwrap();
            let (sender, updates) = mpsc::channel(256);
            Self {
                relays: Relays::new(Some(endpoint.clone()), sender),
                personal: Personal::new(dir.path().to_owned()),
                endpoint,
                service,
                updates,
                dir,
            }
        }

        /// Shares `tab` with a new agent, and what that agent calls it.
        async fn claim(&mut self, tab: &Tab) -> (Client, Tab) {
            let code = self.copy(tab).await;
            let agent = Client::claim_tab(&self.endpoint.socket, &code).await;
            let agent = agent.unwrap();
            self.state(|shared| shared.claimed).await;
            let Role::Tab { tab, .. } = agent.role().clone() else {
                panic!("a tab grant")
            };
            (agent, Tab(tab))
        }

        async fn open(&mut self) -> Tab {
            let page = self.personal.open().await.unwrap();
            let file = self.dir.path().join("page.html");
            let url = url::Url::from_file_path(file).unwrap();
            let context = self.personal.context_for(&page).unwrap();
            context.navigate(&page, url.as_str()).await.unwrap();
            Tab(page.0)
        }

        fn run(&mut self, tab: &Tab, command: Command) {
            let page = TabId(tab.0.clone());
            let context = self.personal.context_for(&page).unwrap();
            self.relays.run(tab.clone(), command, context);
        }

        async fn title(&self, tab: &Tab) -> String {
            let page = TabId(tab.0.clone());
            let context = self.personal.context_for(&page).unwrap();
            context.tab_info(&page).await.unwrap().title
        }

        /// Waits until the title is `wanted`: it arrives by event, after the
        /// answer to what changed it.
        async fn titled(&self, tab: &Tab, wanted: &str) {
            self.titled_as(tab, |title| title == wanted).await;
        }

        async fn titled_as(&self, tab: &Tab, wanted: impl Fn(&str) -> bool) {
            let titled = async {
                while !wanted(&self.title(tab).await) {
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
            };
            if tokio::time::timeout(Duration::from_secs(5), titled)
                .await
                .is_err()
            {
                panic!("the title is {:?}", self.title(tab).await);
            }
        }

        /// The first reply `wanted` picks, within 10 seconds.
        async fn reply<T>(&mut self, mut wanted: impl FnMut(ShareReply) -> Option<T>) -> T {
            let picked = async {
                loop {
                    let update = self.updates.recv().await.expect("a relay runs");
                    if let Update::Personal(Reply::Share(_, reply)) = update
                        && let Some(picked) = wanted(reply)
                    {
                        return picked;
                    }
                }
            };
            let picked = tokio::time::timeout(Duration::from_secs(10), picked).await;
            picked.expect("the relay answers in time")
        }

        async fn copy(&mut self, tab: &Tab) -> String {
            self.run(tab, Command::Copy);
            self.reply(|reply| match reply {
                ShareReply::Copied { code } => Some(code),
                ShareReply::Failed(error) => panic!("{error}"),
                _ => None,
            })
            .await
        }

        async fn state(&mut self, wanted: impl Fn(&Shared) -> bool) -> Shared {
            self.reply(|reply| match reply {
                ShareReply::State(shared) if wanted(&shared) => Some(shared),
                _ => None,
            })
            .await
        }

        async fn ended(&mut self) {
            self.reply(|reply| matches!(reply, ShareReply::Ended).then_some(()))
                .await;
        }

        async fn sessions(&self) -> usize {
            let mut owner = self.endpoint.driver().await.unwrap();
            let listed = owner.browser().list_sessions().await.unwrap();
            listed.len()
        }

        /// Waits until the service has no workspace left.
        async fn forgotten(&self) {
            let none = async {
                while self.sessions().await > 0 {
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
            };
            let none = tokio::time::timeout(Duration::from_secs(5), none).await;
            none.expect("the workspace ends with its share");
        }
    }

    fn code<T>(result: Result<T, Error>) -> Option<ErrorCode> {
        result.err().expect("the call is refused").code()
    }

    /// The ref of the element `line` names in a snapshot of `tab`.
    async fn find(agent: &mut Client, tab: &Tab, line: &str) -> String {
        let text = agent.snapshot(tab).await.unwrap().content.text;
        let found = text.lines().find(|l| l.contains(line));
        let found = found.unwrap_or_else(|| panic!("no {line} in {text}"));
        let start = found.find("[ref=").expect("a ref") + 5;
        found[start..].split(']').next().unwrap().to_owned()
    }

    #[tokio::test]
    async fn only_the_shared_tab_is_reached_and_only_while_it_is_shared() {
        let mut f = Fixture::start().await;
        let shared = f.open().await;
        let private = f.open().await;
        // A form half filled by the person.
        let page = TabId(shared.0.clone());
        let context = f.personal.context_for(&page).unwrap().clone();
        let click = DriveInput::Click {
            at: [20.0, 20.0],
            count: 1,
        };
        context.drive(&page, &click).await.unwrap();
        let typed = DriveInput::Text("Ada".into());
        context.drive(&page, &typed).await.unwrap();
        f.titled(&shared, "Ada1").await;
        assert_eq!(f.sessions().await, 0, "the service knows of neither tab");

        let old = f.copy(&shared).await;
        let current = f.copy(&shared).await;
        let socket = f.endpoint.socket.clone();
        let replaced = Client::claim_tab(&socket, &old).await;
        assert_eq!(code(replaced), Some(ErrorCode::InvalidCode));
        let grant = Client::pair(&socket)
            .await
            .unwrap()
            .claim_tab_grant(&current)
            .await
            .unwrap();
        let mut agent = Client::connect(&socket, &grant.token).await.unwrap();
        let again = Client::claim_tab(&socket, &current).await;
        assert_eq!(code(again), Some(ErrorCode::InvalidCode));
        let state = f.state(|shared| shared.claimed).await;
        assert!(state.pages.contains_key(&shared) && !state.pages.contains_key(&private));

        let Role::Tab { tab, .. } = agent.role().clone() else {
            panic!("a tab grant")
        };
        let tab = Tab(tab);
        let listed = agent.list_tabs().await.unwrap();
        assert_eq!(listed.iter().map(|t| &t.tab).collect::<Vec<_>>(), [&tab]);
        assert_eq!(listed[0].title.text, "Ada1");
        let other = Tab(format!("p-{}", private.0));
        for tab in [&other, &private] {
            assert_eq!(code(agent.snapshot(tab).await), Some(ErrorCode::Forbidden));
        }

        let go = find(&mut agent, &tab, "Go").await;
        agent.click(&tab, &go).await.unwrap();
        assert_eq!(
            f.title(&shared).await,
            "clicked1",
            "the page did not reload"
        );
        let field = find(&mut agent, &tab, "Name").await;
        agent.fill(&tab, &field, "Grace").await.unwrap();
        f.titled(&shared, "Grace1").await;

        f.run(&shared, Command::Hold(true));
        f.state(|state| state.pages[&shared].held).await;
        let held = agent.click(&tab, &go).await;
        assert_eq!(code(held), Some(ErrorCode::UnderHumanControl));
        f.run(&shared, Command::Hold(false));
        f.state(|state| !state.pages[&shared].held).await;
        let go = find(&mut agent, &tab, "Go").await;
        agent.click(&tab, &go).await.unwrap();

        f.run(&shared, Command::Stop);
        f.ended().await;
        assert!(agent.snapshot(&tab).await.is_err());
        let back = Client::connect(&socket, &grant.token).await;
        assert_eq!(code(back), Some(ErrorCode::Unauthorized));
        f.forgotten().await;
        f.titled(&shared, "clicked1").await;
        f.personal.shutdown().await;
    }

    #[tokio::test]
    async fn an_agent_answers_dialogs_and_follows_tabs_its_page_opens() {
        let mut f = Fixture::start().await;
        let shared = f.open().await;
        let (mut agent, tab) = f.claim(&shared).await;

        let ask = find(&mut agent, &tab, "Ask").await;
        let asked = agent.click(&tab, &ask).await;
        assert!(matches!(asked, Err(Error::DialogOpened(_))), "{asked:?}");
        agent.answer_dialog(&tab, true, None).await.unwrap();
        f.titled(&shared, "yes").await;

        let link = find(&mut agent, &tab, "Open").await;
        agent.click(&tab, &link).await.unwrap();
        // The window's actor does this when Chromium names a new page.
        let opened = tokio::time::timeout(Duration::from_secs(10), async {
            loop {
                f.personal.sync_pages().await.unwrap();
                let listed = agent.list_tabs().await.unwrap();
                if let Some(opened) = listed.into_iter().find(|t| t.tab != tab) {
                    return opened;
                }
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
        })
        .await
        .expect("the agent sees the tab its click opened");
        assert_eq!(opened.opener.as_ref(), Some(&tab));
        agent.snapshot(&opened.tab).await.unwrap();

        // Closing the shared tab ends access to both.
        let page = TabId(shared.0.clone());
        f.personal.close(&page).await.unwrap();
        f.ended().await;
        assert!(agent.snapshot(&opened.tab).await.is_err());
        f.relays.end().await;
        f.personal.shutdown().await;
    }

    #[tokio::test]
    async fn a_tab_shown_during_an_agents_dialog_waits_for_the_answer() {
        use crate::macos::watch::{Stream, WatchUpdate, Watching};
        let mut f = Fixture::start().await;
        let shared = f.open().await;
        let (mut agent, tab) = f.claim(&shared).await;
        let ask = find(&mut agent, &tab, "Ask").await;
        let asked = agent.click(&tab, &ask).await;
        assert!(matches!(asked, Err(Error::DialogOpened(_))), "{asked:?}");

        let page = TabId(shared.0.clone());
        let context = f.personal.context_for(&page).unwrap().clone();
        let (_watch, start) = Watching::personal(shared.clone());
        let (sender, mut shown) = mpsc::channel(64);
        let _stream = Stream::personal(context, start, sender);
        // Longer than the window tries to start a stream for.
        tokio::time::sleep(Duration::from_millis(2500)).await;
        agent.answer_dialog(&tab, true, None).await.unwrap();
        let (mut notices, mut over, mut frame) = (0, false, false);
        let streams = async {
            while !(over && frame) {
                match shown.recv().await.unwrap() {
                    Update::Personal(Reply::DialogWaits(_, said)) => match said {
                        Some(_) => notices += 1,
                        None => over = true,
                    },
                    Update::Watch(_, WatchUpdate::Frame) => frame = true,
                    Update::Watch(_, WatchUpdate::Ended(why)) => panic!("{why}"),
                    _ => {}
                }
            }
        };
        let streams = tokio::time::timeout(Duration::from_secs(10), streams).await;
        streams.expect("the page streams once the agent answered");
        assert_eq!(notices, 1);
        f.titled(&shared, "yes").await;
        f.personal.shutdown().await;
    }

    #[tokio::test]
    async fn an_agents_pointer_keys_and_files_reach_the_shared_page() {
        let mut f = Fixture::start().await;
        let shared = f.open().await;
        let (mut agent, tab) = f.claim(&shared).await;

        // Below the fold: the pointer scrolls it into view first.
        let pad = find(&mut agent, &tab, "Pad").await;
        let mut point = async |gesture| {
            agent
                .pointer(&tab, &pad, gesture, Origin::Content, Unit::Px)
                .await
        };
        point(Gesture::Click { x: 10.0, y: 20.0 }).await.unwrap();
        f.titled(&shared, "down 10,20 up 10,20").await;
        let path = vec![[5.0, 5.0], [30.0, 40.0]];
        point(Gesture::Drag { path }).await.unwrap();
        f.titled(&shared, "down 5,5 up 30,40").await;
        let outside = point(Gesture::Click { x: 900.0, y: 5.0 }).await;
        assert_eq!(code(outside), Some(ErrorCode::OutsideBox));

        // An element's picture says how its pixels map onto the element.
        let area = clast_browser_sdk::Area::Element(pad.clone());
        let shot = agent.screenshot_of(&tab, area).await.unwrap();
        assert!(shot.element.is_some());

        let field = find(&mut agent, &tab, "Name").await;
        agent.click(&tab, &field).await.unwrap();
        agent.key_down(&tab, "Shift").await.unwrap();
        let click = Gesture::Click { x: 10.0, y: 20.0 };
        let held = agent.pointer(&tab, &pad, click, Origin::Content, Unit::Px);
        held.await.unwrap();
        f.titled(&shared, "down 10,20S up 10,20S").await;
        agent.click(&tab, &field).await.unwrap();
        agent.press(&tab, None, "a").await.unwrap();
        agent.key_up(&tab, "Shift").await.unwrap();
        f.titled_as(&shared, |t| t.eq_ignore_ascii_case("a1")).await;

        let chooser = find(&mut agent, &tab, "Files").await;
        let file = |name: &str, bytes: &[u8]| UploadSource {
            name: name.into(),
            mime: "text/plain".into(),
            bytes: bytes.to_vec(),
        };
        // An empty file has no bytes to send, wherever it stands.
        let files = [
            file("none.txt", b""),
            file("a.txt", b"hello"),
            file("last.txt", b""),
        ];
        agent.upload(&tab, &chooser, &files).await.unwrap();
        f.titled(&shared, "none.txt:0 a.txt:5 last.txt:0").await;

        // An agent that leaves with the button down does not leave it down.
        let pad = find(&mut agent, &tab, "Pad").await;
        let down = Gesture::Down { x: 5.0, y: 5.0 };
        let held = agent.pointer(&tab, &pad, down, Origin::Content, Unit::Px);
        held.await.unwrap();
        f.run(&shared, Command::Stop);
        f.ended().await;
        f.titled_as(&shared, |t| t.contains(" up ")).await;
        f.personal.shutdown().await;
    }

    impl Fixture {
        /// The page the person opens from `tab`'s link.
        async fn follow_link(&mut self, tab: &Tab) -> Tab {
            let page = TabId(tab.0.clone());
            let context = self.personal.context_for(&page).unwrap().clone();
            let before = self.personal.sync_pages().await.unwrap();
            assert!(before.0.is_empty(), "nothing opened yet");
            // The link takes the focus after the field and the two buttons.
            let field = DriveInput::Click {
                at: [20.0, 20.0],
                count: 1,
            };
            context.drive(&page, &field).await.unwrap();
            for key in ["Tab", "Tab", "Tab", "Enter"] {
                let key = DriveInput::Key(key.parse().unwrap());
                context.drive(&page, &key).await.unwrap();
            }
            let opened = async {
                loop {
                    let (opened, _) = self.personal.sync_pages().await.unwrap();
                    if let Some(page) = opened.into_iter().next() {
                        return Tab(page.0);
                    }
                    tokio::time::sleep(Duration::from_millis(20)).await;
                }
            };
            let opened = tokio::time::timeout(Duration::from_secs(10), opened).await;
            opened.expect("the link opens a tab")
        }
    }

    #[tokio::test]
    async fn an_agent_reaches_no_tab_opened_before_its_code() {
        let named = |page: &Tab| Tab(format!("p-{}", page.0));
        let mut f = Fixture::start().await;
        let shared = f.open().await;
        let earlier = f.follow_link(&shared).await;
        f.copy(&shared).await;
        let between = f.follow_link(&shared).await;
        // Claims a new code, made right after that tab opened.
        let (mut agent, tab) = f.claim(&shared).await;
        let later = f.follow_link(&shared).await;
        let reached = f.state(|shared| shared.pages.contains_key(&later)).await;
        for out in [&earlier, &between] {
            assert!(!reached.pages.contains_key(out));
            let refused = agent.snapshot(&named(out)).await;
            assert_eq!(code(refused), Some(ErrorCode::Forbidden));
        }
        let listed = agent.list_tabs().await.unwrap();
        let listed: Vec<_> = listed.into_iter().map(|t| t.tab).collect();
        assert_eq!(listed, [tab, named(&later)]);
        f.personal.shutdown().await;
    }

    #[tokio::test]
    async fn a_page_with_a_code_of_its_own_leaves_the_share_it_was_in() {
        let mut f = Fixture::start().await;
        let shared = f.open().await;
        let (mut first, tab) = f.claim(&shared).await;
        let popup = f.follow_link(&shared).await;
        f.state(|state| state.pages.contains_key(&popup)).await;
        f.run(&popup, Command::Hold(true));
        f.state(|state| state.pages[&popup].held).await;

        // The person still has it when the next agent comes.
        let (mut second, own) = f.claim(&popup).await;
        let refused = second.navigate(&own, "about:blank").await;
        assert_eq!(code(refused), Some(ErrorCode::UnderHumanControl));
        f.run(&popup, Command::Hold(false));
        f.state(|state| state.pages.get(&popup).is_some_and(|page| !page.held))
            .await;
        second.navigate(&own, "about:blank").await.unwrap();

        // One share has it, so ending the other changes nothing in it.
        let listed = first.list_tabs().await.unwrap();
        let listed: Vec<_> = listed.into_iter().map(|t| t.tab).collect();
        assert_eq!(listed, [tab]);
        assert!(first.snapshot(&own).await.is_err());
        f.run(&shared, Command::Stop);
        f.ended().await;
        second.snapshot(&own).await.unwrap();
        f.personal.shutdown().await;
    }

    #[tokio::test]
    async fn an_agent_hears_that_the_shared_page_crashed() {
        let mut f = Fixture::start().await;
        let shared = f.open().await;
        let (mut agent, tab) = f.claim(&shared).await;
        let page = TabId(shared.0.clone());
        let context = f.personal.context_for(&page).unwrap().clone();
        let _ = context.navigate(&page, "chrome://crash").await;
        let failed = agent.snapshot(&tab).await;
        assert_eq!(code(failed), Some(ErrorCode::PageCrashed));
        // A load brings it back, for the agent too.
        agent.navigate(&tab, "about:blank").await.unwrap();
        agent.snapshot(&tab).await.unwrap();
        f.personal.shutdown().await;
    }

    #[tokio::test]
    async fn an_agent_opens_only_web_pages_in_the_persons_profile() {
        let mut f = Fixture::start().await;
        let shared = f.open().await;
        let (mut agent, tab) = f.claim(&shared).await;
        let file = url::Url::from_file_path(f.dir.path().join("other.html")).unwrap();
        for url in [
            file.as_str(),
            "chrome://settings/",
            " chrome://settings/",
            "view-source:https://example.test/",
            "javascript:document.title='x'",
        ] {
            let refused = agent.navigate(&tab, url).await;
            assert_eq!(code(refused), Some(ErrorCode::Engine), "{url}");
        }
        f.titled(&shared, "start").await;
        agent.navigate(&tab, "about:blank").await.unwrap();
        f.personal.shutdown().await;
    }

    #[tokio::test]
    async fn a_load_that_waited_its_turn_does_not_start_once_the_person_has_the_page() {
        let mut f = Fixture::start().await;
        let shared = f.open().await;
        let socket = f.endpoint.socket.clone();
        let copied = f.copy(&shared).await;
        let mut pairing = Client::pair(&socket).await.unwrap();
        let grant = pairing.claim_tab_grant(&copied).await.unwrap();
        // Holds each request until it is told to answer.
        let site = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/", site.local_addr().unwrap());
        let go = |path: &str| {
            let (socket, token) = (socket.clone(), grant.token.clone());
            let url = format!("{url}{path}");
            tokio::spawn(async move {
                let mut agent = Client::connect(&socket, &token).await?;
                let Role::Tab { tab, .. } = agent.role().clone() else {
                    panic!("a tab grant")
                };
                agent.navigate(&Tab(tab), &url).await
            })
        };
        let first = go("first");
        let request = async |path: &str| loop {
            let (mut stream, _) = site.accept().await.unwrap();
            let mut line = [0; 64];
            let read = tokio::io::AsyncReadExt::read(&mut stream, &mut line);
            read.await.unwrap();
            if line.starts_with(format!("GET /{path} ").as_bytes()) {
                break stream;
            }
        };
        let mut stream = request("first").await;
        let second = go("second");
        tokio::time::sleep(Duration::from_millis(200)).await;
        f.run(&shared, Command::Hold(true));
        f.state(|state| state.pages[&shared].held).await;
        let answer = async |stream: &mut tokio::net::TcpStream, title: &str| {
            let body = format!("<title>{title}</title>");
            let head = "HTTP/1.1 200 OK\r\nConnection: close\r\nContent-Length";
            let all = format!("{head}: {}\r\n\r\n{body}", body.len());
            let sent = tokio::io::AsyncWriteExt::write_all(stream, all.as_bytes());
            sent.await.unwrap();
        };
        answer(&mut stream, "first").await;
        first.await.unwrap().unwrap();
        let refused = second.await.unwrap();
        assert_eq!(code(refused), Some(ErrorCode::UnderHumanControl));
        f.titled(&shared, "first").await;
        f.run(&shared, Command::Hold(false));
        f.state(|state| !state.pages[&shared].held).await;

        // Nor one that waits in Chromium, for a load of the person's.
        let page = TabId(shared.0.clone());
        let context = f.personal.context_for(&page).unwrap().clone();
        let own = format!("{url}own");
        let own = tokio::spawn(async move { context.navigate(&page, &own).await });
        let mut stream = request("own").await;
        let third = go("third");
        tokio::time::sleep(Duration::from_millis(200)).await;
        f.run(&shared, Command::Hold(true));
        f.state(|state| state.pages[&shared].held).await;
        answer(&mut stream, "own").await;
        own.await.unwrap().unwrap();
        let refused = third.await.unwrap();
        assert_eq!(code(refused), Some(ErrorCode::UnderHumanControl));
        f.titled(&shared, "own").await;
        f.personal.shutdown().await;
    }

    #[tokio::test]
    async fn a_copy_right_after_stop_sharing_starts_a_new_share() {
        let mut f = Fixture::start().await;
        let shared = f.open().await;
        let (mut first, _) = f.claim(&shared).await;
        let popup = f.follow_link(&shared).await;
        f.state(|state| state.pages.contains_key(&popup)).await;
        f.run(&shared, Command::Stop);
        let (mut second, tab) = f.claim(&shared).await;
        assert!(first.list_tabs().await.is_err());
        second.snapshot(&tab).await.unwrap();

        // Also for a tab the ending share had from its page.
        let popup = f.follow_link(&shared).await;
        f.state(|state| state.pages.contains_key(&popup)).await;
        f.run(&shared, Command::Stop);
        let (mut third, own) = f.claim(&popup).await;
        assert!(second.list_tabs().await.is_err());
        third.snapshot(&own).await.unwrap();
        f.personal.shutdown().await;
    }

    #[tokio::test]
    async fn holding_one_page_leaves_the_dialog_of_another_to_the_agent() {
        let mut f = Fixture::start().await;
        let shared = f.open().await;
        let (mut agent, tab) = f.claim(&shared).await;
        let popup = f.follow_link(&shared).await;
        f.state(|shared| shared.pages.contains_key(&popup)).await;
        let ask = find(&mut agent, &tab, "Ask").await;
        let asked = agent.click(&tab, &ask).await;
        assert!(matches!(asked, Err(Error::DialogOpened(_))), "{asked:?}");
        f.run(&popup, Command::Hold(true));
        f.state(|state| state.pages[&popup].held).await;
        agent.answer_dialog(&tab, true, None).await.unwrap();
        f.titled(&shared, "yes").await;

        // Taking the page itself dismisses its dialog.
        let ask = find(&mut agent, &tab, "Ask").await;
        let asked = agent.click(&tab, &ask).await;
        assert!(matches!(asked, Err(Error::DialogOpened(_))), "{asked:?}");
        f.run(&shared, Command::Hold(true));
        f.state(|state| state.pages[&shared].held).await;
        f.titled(&shared, "no").await;
        f.personal.shutdown().await;
    }

    #[tokio::test]
    async fn a_tab_that_closed_before_its_share_began_is_not_announced() {
        let mut f = Fixture::start().await;
        let (gone, _kept) = (f.open().await, f.open().await);
        let page = TabId(gone.0.clone());
        let context = f.personal.context_for(&page).unwrap().clone();
        f.personal.close(&page).await.unwrap();
        f.relays.run(gone, Command::Copy, &context);
        f.ended().await;
        f.forgotten().await;
        f.personal.shutdown().await;
    }

    #[tokio::test]
    async fn a_crash_of_chromium_ends_the_share_with_no_request() {
        let f = Fixture::start().await;
        let dir = f.dir.path().to_owned();
        let (updates, mut replies) = mpsc::channel(256);
        let (requests, _actor) =
            super::super::start(Some(dir.clone()), Some(f.endpoint.clone()), updates);
        requests.send(super::super::Request::Open).await.unwrap();
        let mut next = async || match replies.recv().await.unwrap() {
            Update::Personal(reply) => Some(reply),
            _ => None,
        };
        let tab = loop {
            if let Some(Reply::Opened(tab)) = next().await {
                break tab;
            }
        };
        let share = super::super::Request::Share(tab, Command::Copy);
        requests.send(share).await.unwrap();
        let copied = loop {
            if let Some(Reply::Share(_, ShareReply::Copied { code })) = next().await {
                break code;
            }
        };
        let socket = &f.endpoint.socket;
        let mut agent = Client::claim_tab(socket, &copied).await.unwrap();
        let profile = dir.join("personal-chromium");
        let killed = std::process::Command::new("pkill")
            .args(["-KILL", "-f", profile.to_str().unwrap()])
            .status();
        assert!(killed.unwrap().success());
        let ended = async {
            let (mut exited, mut ended) = (false, false);
            while !(exited && ended) {
                match next().await {
                    Some(Reply::Exited) => exited = true,
                    Some(Reply::Share(_, ShareReply::Ended)) => ended = true,
                    _ => {}
                }
            }
        };
        let ended = tokio::time::timeout(Duration::from_secs(10), ended).await;
        ended.expect("the window hears of the crash on its own");
        assert!(agent.list_tabs().await.is_err());
    }

    #[tokio::test]
    async fn a_code_nobody_claims_ends_the_share() {
        let mut f = Fixture::start().await;
        let shared = f.open().await;
        f.service.set_share_code_ttl(Duration::from_millis(300));
        let code = f.copy(&shared).await;
        f.ended().await;
        f.forgotten().await;
        let late = Client::claim_tab(&f.endpoint.socket, &code).await;
        assert!(late.is_err());

        // The next copy starts over.
        f.service.set_share_code_ttl(Duration::from_secs(600));
        let (mut agent, tab) = f.claim(&shared).await;
        agent.snapshot(&tab).await.unwrap();
        f.personal.shutdown().await;
    }
}
