//! Copy for Agent on a personal Chromium tab (#566). Each shared tab has a
//! relay with a workspace of its own, which this window hosts from the
//! Chromium it already runs. The workspace starts with the first code and
//! ends with the share, so the service reaches the tab only in between, and
//! an agent that joined the window does not see it.

use std::collections::HashMap;
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use clast_browser_sdk::{
    Client, Endpoint, Error, ErrorCode, Event, Subscription, Tab, TabAgent, WorkspaceEngine,
    WorkspaceGrant, WorkspaceOptions,
};
use clast_browser_view::personal::{Pages, PersonalContext, TabHost, TabId};
use tokio::sync::mpsc;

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

/// The relays of the shared tabs.
pub(super) struct Relays {
    endpoint: Option<Endpoint>,
    updates: mpsc::Sender<Update>,
    running: HashMap<Tab, Relay>,
}

struct Relay {
    commands: mpsc::UnboundedSender<(Tab, Command)>,
    task: tokio::task::JoinHandle<()>,
}

impl Relays {
    pub(super) fn new(endpoint: Option<Endpoint>, updates: mpsc::Sender<Update>) -> Self {
        Self {
            endpoint,
            updates,
            running: HashMap::new(),
        }
    }

    pub(super) fn run(&mut self, tab: Tab, command: Command, context: &Arc<PersonalContext>) {
        self.running.retain(|_, relay| !relay.task.is_finished());
        match command {
            // A page can be in reach of more than one share.
            Command::Hold(_) => {
                for relay in self.running.values() {
                    let _ = relay.commands.send((tab.clone(), command));
                }
            }
            Command::Stop => {
                if let Some(relay) = self.running.get(&tab) {
                    let _ = relay.commands.send((tab, command));
                }
            }
            Command::Copy => {
                // One that is ending takes no more commands: start another.
                let sent = self
                    .running
                    .get(&tab)
                    .is_some_and(|relay| relay.commands.send((tab.clone(), command)).is_ok());
                if !sent {
                    let (commands, received) = mpsc::unbounded_channel();
                    let _ = commands.send((tab.clone(), command));
                    let share = Share {
                        endpoint: self.endpoint.clone(),
                        context: context.clone(),
                        tab: tab.clone(),
                        updates: self.updates.clone(),
                    };
                    let task = tokio::spawn(share.run(received));
                    self.running.insert(tab, Relay { commands, task });
                }
            }
        }
    }

    /// Ends every share, before Chromium closes.
    pub(super) async fn end(&mut self) {
        let ending: Vec<_> = self.running.drain().map(|(_, relay)| relay.task).collect();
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
}

impl Share {
    async fn send(&self, reply: ShareReply) {
        let reply = Reply::Share(self.tab.clone(), reply);
        let _ = self.updates.send(Update::Personal(reply)).await;
    }

    async fn run(self, commands: mpsc::UnboundedReceiver<(Tab, Command)>) {
        if let Err(error) = self.serve(commands).await {
            self.send(ShareReply::Failed(explain(error))).await;
        }
        self.send(ShareReply::Ended).await;
    }

    async fn serve(&self, commands: mpsc::UnboundedReceiver<(Tab, Command)>) -> Result<(), Error> {
        let endpoint = self
            .endpoint
            .as_ref()
            .ok_or_else(|| Error::Protocol("no browser service".into()))?;
        // The service drops it on its own if this app goes without ending it.
        let options = WorkspaceOptions::new(WorkspaceEngine::Hosted).auto_cleanup();
        let grant = endpoint
            .driver()
            .await?
            .create_workspace_on(options)
            .await?;
        self.send(ShareReply::Workspace(grant.workspace.clone()))
            .await;
        let shared = self.host(endpoint, &grant, commands).await;
        let ended = endpoint.end_session(&grant.workspace).await;
        shared.and(ended)
    }

    async fn host(
        &self,
        endpoint: &Endpoint,
        grant: &WorkspaceGrant,
        commands: mpsc::UnboundedReceiver<(Tab, Command)>,
    ) -> Result<(), Error> {
        let connect = || Client::connect(&endpoint.socket, &grant.host_token);
        let page = TabId(self.tab.0.clone());
        let context = self.context.clone();
        let mut host =
            TabHost::connect(context, &page, &endpoint.socket, &grant.host_token).await?;
        let pages = host.pages();
        let control = Control {
            share: self,
            root: host.tab(),
            pages: pages.clone(),
            client: connect().await?,
            expires_at: None,
            shared: Shared::default(),
        };
        let events = connect().await?.subscribe().await?;
        // Together: what the window asks of the service may need this host.
        let ended = tokio::select! {
            ended = host.serve() => ended,
            ended = control.run(events, commands) => ended,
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
    shared: Shared,
}

impl Control<'_> {
    /// Runs until the share is over: stopped, ended by the service, or
    /// copied and never claimed.
    async fn run(
        mut self,
        mut events: Subscription,
        mut commands: mpsc::UnboundedReceiver<(Tab, Command)>,
    ) -> Result<(), Error> {
        loop {
            let expired = async {
                match self.expires_at {
                    Some(at) => tokio::time::sleep(until(at)).await,
                    None => std::future::pending().await,
                }
            };
            tokio::select! {
                command = commands.recv() => match command {
                    None | Some((_, Command::Stop)) => {
                        return self.client.browser().stop_sharing(&self.root).await;
                    }
                    Some((_, Command::Copy)) => self.copy().await?,
                    Some((tab, Command::Hold(hold))) => self.hold(tab, hold).await?,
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
                    self.claims(true).await?;
                    if !self.shared.claimed {
                        return Ok(());
                    }
                    self.report().await;
                }
            }
        }
    }

    async fn copy(&mut self) -> Result<(), Error> {
        let share = match self.client.browser().share_tab(&self.root).await {
            Err(Error::Service(error)) if error.code == ErrorCode::Busy => {
                let message = "An agent already has this tab. Choose Stop Sharing first.";
                self.share.send(ShareReply::Failed(message.into())).await;
                return Ok(());
            }
            share => share?,
        };
        self.expires_at = Some(share.expires_at);
        let copied = ShareReply::Copied { code: share.code };
        self.share.send(copied).await;
        self.report().await;
        Ok(())
    }

    async fn hold(&mut self, page: Tab, hold: bool) -> Result<(), Error> {
        let Some(tab) = self.pages.tab(&TabId(page.0.clone())) else {
            return Ok(());
        };
        let browser = self.client.browser();
        let done = if hold {
            browser.take_over(&tab).await
        } else {
            browser.hand_back(&tab).await
        };
        match done {
            Ok(()) => {}
            Err(Error::Service(error)) => {
                self.share.send(ShareReply::Failed(error.message)).await;
                return Ok(());
            }
            Err(error) => return Err(error),
        }
        self.shared.pages.entry(page).or_default().held = hold;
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
                let marked = agent.is_some();
                let page = Tab(page.0);
                self.shared.pages.entry(page).or_default().agent = agent;
                if tab != self.root {
                    self.report().await;
                    return Ok(true);
                }
                if !self.claims(marked).await? {
                    return Ok(false);
                }
            }
            Event::Lagged { .. } => {
                let marked = self.shared.claimed;
                if !self.claims(marked).await? {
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
    async fn claims(&mut self, marked: bool) -> Result<bool, Error> {
        let had = self.shared.claimed;
        if marked && had {
            return Ok(true);
        }
        let grants = self.client.browser().grants(None).await?;
        self.shared.claimed = shares_tab(&grants, &self.root);
        if self.shared.claimed {
            self.expires_at = None;
        }
        Ok(self.shared.claimed || !had)
    }

    async fn report(&mut self) {
        let served = self.pages.list();
        self.shared
            .pages
            .retain(|page, _| served.iter().any(|open| open.0 == page.0));
        for page in served {
            self.shared.pages.entry(Tab(page.0)).or_default();
        }
        let held = self.shared.pages.values().any(|page| page.held);
        self.pages.agent_has(self.shared.claimed && !held).await;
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
                return Math.round(e.clientX - box.x) + ',' + Math.round(e.clientY - box.y);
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
            let open = listed.iter().filter(|s| !s.open_tabs.is_empty());
            open.count()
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
        assert_eq!(f.title(&shared).await, "Ada1");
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
        assert_eq!(f.title(&shared).await, "Grace1");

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
        assert_eq!(f.sessions().await, 0, "the service forgot the tab");
        assert_eq!(f.title(&shared).await, "clicked1");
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
        assert_eq!(f.title(&shared).await, "yes");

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
                    Update::Watch(_, WatchUpdate::Dialog(..)) => notices += 1,
                    Update::Personal(Reply::DialogOver(_)) => over = true,
                    Update::Watch(_, WatchUpdate::Frame) => frame = true,
                    Update::Watch(_, WatchUpdate::Ended(why)) => panic!("{why}"),
                    _ => {}
                }
            }
        };
        let streams = tokio::time::timeout(Duration::from_secs(10), streams).await;
        streams.expect("the page streams once the agent answered");
        assert_eq!(notices, 1);
        assert_eq!(f.title(&shared).await, "yes");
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
        assert_eq!(f.title(&shared).await, "down 10,20 up 10,20");
        let path = vec![[5.0, 5.0], [30.0, 40.0]];
        point(Gesture::Drag { path }).await.unwrap();
        assert_eq!(f.title(&shared).await, "down 5,5 up 30,40");
        let outside = point(Gesture::Click { x: 900.0, y: 5.0 }).await;
        assert_eq!(code(outside), Some(ErrorCode::OutsideBox));

        let field = find(&mut agent, &tab, "Name").await;
        agent.click(&tab, &field).await.unwrap();
        agent.key_down(&tab, "Shift").await.unwrap();
        agent.press(&tab, None, "a").await.unwrap();
        agent.key_up(&tab, "Shift").await.unwrap();
        assert_eq!(f.title(&shared).await.to_lowercase(), "a1");

        let chooser = find(&mut agent, &tab, "Files").await;
        let file = |name: &str, bytes: &[u8]| UploadSource {
            name: name.into(),
            mime: "text/plain".into(),
            bytes: bytes.to_vec(),
        };
        let files = [file("a.txt", b"hello"), file("empty.txt", b"")];
        agent.upload(&tab, &chooser, &files).await.unwrap();
        assert_eq!(f.title(&shared).await, "a.txt:5 empty.txt:0");

        // An agent that leaves with the button down does not leave it down.
        let pad = find(&mut agent, &tab, "Pad").await;
        let down = Gesture::Down { x: 5.0, y: 5.0 };
        let held = agent.pointer(&tab, &pad, down, Origin::Content, Unit::Px);
        held.await.unwrap();
        f.run(&shared, Command::Stop);
        f.ended().await;
        assert!(f.title(&shared).await.contains(" up "), "released");
        f.personal.shutdown().await;
    }

    #[tokio::test]
    async fn a_code_nobody_claims_ends_the_share() {
        let mut f = Fixture::start().await;
        let shared = f.open().await;
        f.service.set_share_code_ttl(Duration::from_millis(300));
        let code = f.copy(&shared).await;
        f.ended().await;
        assert_eq!(f.sessions().await, 0, "the service forgot the tab");
        let late = Client::claim_tab(&f.endpoint.socket, &code).await;
        assert!(late.is_err());

        // The next copy starts over.
        f.service.set_share_code_ttl(Duration::from_secs(600));
        let (mut agent, tab) = f.claim(&shared).await;
        agent.snapshot(&tab).await.unwrap();
        f.personal.shutdown().await;
    }
}
