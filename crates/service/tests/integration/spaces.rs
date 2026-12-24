//! #21: a project's own space. An agent asks for it through the person's
//! window, or the person chooses it in the prompt. A stand-in app listens on
//! the one-instance socket and hosts each space it is handed, as the Mac app
//! does; `crates/shell/tests/engine_host.rs` covers the real one.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use clast_browser_engine::Engine;
use clast_browser_engine_fake::FakeEngine;
use clast_browser_os::local::Listener;
use clast_browser_sdk::host::{Host, HostEvent, HostOp, HostResult, SiteCookieKey};
use clast_browser_sdk::{
    Client, ErrorCode, Event, JoinGrant, JoinRole, JoinScope, ProfileHost, SessionInfo,
    SessionState, SigninScope, SiteCookie, SiteSignin, Subscription, WorkspaceEngine,
    WorkspaceOptions,
};
use clast_browser_service::{Config, Service};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::task::JoinHandle;

const HOUR: Duration = Duration::from_secs(3600);

/// What the stand-in app declares, for a window too.
const HOSTS: [&str; 3] = ["open", "navigate", "site_cookies"];

/// One service process on state directory `dir`; dropping it ends it.
struct Daemon {
    socket: PathBuf,
    service: Arc<Service>,
    owner: String,
    serving: JoinHandle<()>,
}

impl Drop for Daemon {
    fn drop(&mut self) {
        self.serving.abort();
    }
}

async fn start(dir: &Path) -> Daemon {
    let socket = dir.join("browser.sock");
    let _ = std::fs::remove_file(&socket);
    let listener = Listener::bind(&socket).unwrap();
    let config = Config {
        files_dir: dir.join("files"),
        max_loaded_tabs: None,
        relaunch: None,
        settings: Vec::new(),
    };
    let (service, owner) = Service::unstarted("fake", FakeEngine.capabilities(), config);
    service.set_webkit_host(dir.join("no-app"), socket.clone(), None);
    service.set_webkit_host_timing(Duration::ZERO, Duration::from_secs(5));
    service.set_end_grace(Duration::ZERO);
    service.set_auto_allow_join(false);
    service.restore_spaces().await;
    let serve = service.clone().serve(listener);
    let serving = tokio::spawn(async move {
        let _ = serve.await;
    });
    Daemon {
        socket,
        service,
        owner,
        serving,
    }
}

impl Daemon {
    async fn client(&self, token: &str) -> Client {
        Client::connect(&self.socket, token).await.unwrap()
    }

    async fn sessions(&self) -> Vec<SessionInfo> {
        let mut owner = self.client(&self.owner).await;
        owner.browser().list_sessions().await.unwrap()
    }

    /// The project's space as the session list shows it.
    async fn space(&self, project: &str) -> Option<SessionInfo> {
        let mut all = self.sessions().await;
        all.retain(|s| s.space.as_deref() == Some(project));
        assert!(all.len() < 2, "one space per project: {all:?}");
        all.pop()
    }

    /// The person's window: joinable, on the person's profile when
    /// `profile`.
    async fn window(&self, profile: bool) -> Window {
        let mut owner = self.client(&self.owner).await;
        let grant = owner
            .create_workspace_on(WorkspaceOptions::new(WorkspaceEngine::Hosted))
            .await
            .unwrap();
        let views = Host::connect(&self.socket, &grant.host_token, "webkit", &HOSTS)
            .await
            .unwrap();
        // The window's own views answer every call.
        let views = tokio::spawn(host_views(views, Stores::default(), "profile".into()));
        let host = self.client(&grant.host_token).await;
        let requests = host.subscribe().await.unwrap();
        let mut host = self.client(&grant.host_token).await;
        if profile {
            host.browser().set_profile_joinable("Window").await.unwrap();
        } else {
            host.browser().set_joinable(Some("Window")).await.unwrap();
        }
        Window {
            id: grant.workspace,
            token: grant.token,
            host,
            requests,
            _views: views,
        }
    }

    /// Asks through `window`, for the project's own space or the window.
    fn ask(
        &self,
        window: &Window,
        project: &str,
        own: bool,
    ) -> JoinHandle<clast_browser_sdk::Result<JoinGrant>> {
        let (socket, window) = (self.socket.clone(), window.id.clone());
        let project = project.to_owned();
        tokio::spawn(async move {
            let mut pairing = Client::pair(&socket).await?;
            if own {
                pairing.request_own_space(&window, "agent", &project).await
            } else {
                let project = Some(project.as_str());
                pairing.request_join_from(&window, "agent", project).await
            }
        })
    }

    /// An agent the person let into its project's own space.
    async fn join(&self, window: &mut Window, project: &str) -> JoinGrant {
        let asked = self.ask(window, project, true);
        let (request, own) = window.requested().await;
        assert!(own, "the prompt says what is asked for");
        window
            .host
            .browser()
            .answer_join(request, true)
            .await
            .unwrap();
        asked.await.unwrap().unwrap()
    }
}

struct Window {
    id: String,
    token: String,
    host: Client,
    requests: Subscription,
    _views: JoinHandle<()>,
}

impl Window {
    async fn event(&mut self) -> Event {
        tokio::time::timeout(Duration::from_secs(5), self.requests.next())
            .await
            .expect("an event in time")
            .unwrap()
            .expect("the stream is open")
    }

    /// The next join request's id, and whether it is for an own space.
    async fn requested(&mut self) -> (u64, bool) {
        loop {
            if let Event::JoinRequested {
                request, own_space, ..
            } = self.event().await
            {
                return (request, own_space);
            }
        }
    }
}

/// A persistent store on the Mac's disk, which outlives the app.
#[derive(Default)]
struct Store {
    cookies: Vec<SiteCookie>,
    /// Each page loaded, with the names of the cookies it was sent.
    loads: Vec<(String, Vec<String>)>,
}

type Stores = Arc<Mutex<HashMap<String, Store>>>;

/// Runs a cookie call as the app does; it refuses a cookie named `refused`.
fn change_cookies(cookies: &mut Vec<SiteCookie>, op: &HostOp) -> HostResult {
    let key = |c: &SiteCookie| SiteCookieKey {
        name: c.name.clone(),
        domain: c.domain.clone(),
        path: c.path.clone(),
    };
    match op {
        HostOp::CopyCookies { cookies: given } => {
            let (refused, kept): (Vec<_>, Vec<_>) =
                given.iter().cloned().partition(|c| c.name == "refused");
            let copied: Vec<_> = kept.iter().map(key).collect();
            cookies.retain(|c| !copied.contains(&key(c)));
            cookies.extend(kept);
            HostResult::CookiesCopied {
                copied,
                refused: refused.into_iter().map(|c| c.name).collect(),
            }
        }
        HostOp::DeleteCookies { keys } => {
            cookies.retain(|c| !keys.contains(&key(c)));
            HostResult::Done
        }
        _ => HostResult::Done,
    }
}

/// Answers every call of a host connection as views in `store` that load at
/// once.
async fn host_views(
    (mut calls, sender): (
        clast_browser_sdk::host::HostCalls,
        clast_browser_sdk::host::HostSender,
    ),
    stores: Stores,
    store: String,
) {
    let mut revision = 0;
    while let Ok(Some(call)) = calls.next_call().await {
        let result = {
            let mut stores = stores.lock().unwrap();
            let store = stores.entry(store.clone()).or_default();
            if let HostOp::OpenTab { url: Some(url) } | HostOp::Navigate { url } = &call.call {
                let sent = store.cookies.iter().map(|c| c.name.clone()).collect();
                store.loads.push((url.clone(), sent));
            }
            change_cookies(&mut store.cookies, &call.call)
        };
        let url = match call.call {
            HostOp::OpenTab { url } => Some(url.unwrap_or_else(|| "about:blank".into())),
            HostOp::Navigate { url } => Some(url),
            _ => None,
        };
        if let Some(url) = url {
            revision += 1;
            let committed = HostEvent::Committed {
                url,
                revision_hint: revision,
                can_go_back: false,
                can_go_forward: false,
                initiator: None,
            };
            let _ = sender.event(&call.tab, committed).await;
        }
        let _ = sender.reply(call.id, revision, Ok(result)).await;
    }
}

/// How the stand-in app does with a store it is told to remove.
#[derive(Clone, Copy)]
enum Removing {
    Gone,
    /// WebKit keeps it.
    Kept,
    /// Gone after this long.
    After(Duration),
}

/// The running Mac app: hosts what it is handed until dropped.
struct App {
    /// Every store it was handed, in order.
    handed: Arc<Mutex<Vec<String>>>,
    forgot: Arc<Mutex<Vec<String>>>,
    removing: Arc<Mutex<Removing>>,
    running: JoinHandle<()>,
}

impl Drop for App {
    fn drop(&mut self) {
        self.running.abort();
    }
}

impl App {
    fn start(dir: &Path) -> Self {
        Self::on(dir, Stores::default())
    }

    /// An app that finds `stores` on the disk.
    fn on(dir: &Path, stores: Stores) -> Self {
        Self::declaring(dir, stores, &HOSTS)
    }

    fn declaring(dir: &Path, stores: Stores, declared: &'static [&'static str]) -> Self {
        let instance = dir.join("browser.shell.sock");
        let _ = std::fs::remove_file(&instance);
        let listener = Listener::bind(instance).unwrap();
        let socket = dir.join("browser.sock");
        let (handed, forgot) = (Arc::<Mutex<Vec<_>>>::default(), Arc::default());
        let (taken, removed) = (handed.clone(), Arc::clone(&forgot));
        let removing = Arc::new(Mutex::new(Removing::Gone));
        let how = removing.clone();
        let running = tokio::spawn(async move {
            // Aborted with the app, which drops its host connections.
            let mut hosts = tokio::task::JoinSet::new();
            loop {
                let (stream, _) = listener.accept().await.unwrap();
                let (read, mut write) = stream.into_split();
                let mut line = String::new();
                BufReader::new(read).read_line(&mut line).await.unwrap();
                let words: Vec<_> = line.split_whitespace().map(str::to_owned).collect();
                let reply: &[u8] = match words.as_slice() {
                    [verb, token, store] if verb == "host" => {
                        taken.lock().unwrap().push(store.clone());
                        let views = Host::connect(&socket, token, "webkit", declared)
                            .await
                            .unwrap();
                        hosts.spawn(host_views(views, stores.clone(), store.clone()));
                        b"ok\n"
                    }
                    [verb, store] if verb == "forget" => {
                        let removed: &Mutex<Vec<String>> = &removed;
                        removed.lock().unwrap().push(store.clone());
                        let how = *how.lock().unwrap();
                        match how {
                            Removing::Gone => b"gone\n",
                            Removing::Kept => b"kept\n",
                            Removing::After(after) => {
                                tokio::spawn(async move {
                                    tokio::time::sleep(after).await;
                                    let _ = write.write_all(b"gone\n").await;
                                });
                                continue;
                            }
                        }
                    }
                    other => panic!("an unexpected request: {other:?}"),
                };
                write.write_all(reply).await.unwrap();
            }
        });
        Self {
            handed,
            forgot,
            removing,
            running,
        }
    }

    fn removing(&self, how: Removing) {
        *self.removing.lock().unwrap() = how;
    }

    fn handed(&self) -> Vec<String> {
        self.handed.lock().unwrap().clone()
    }

    fn forgot(&self) -> Vec<String> {
        self.forgot.lock().unwrap().clone()
    }
}

fn code<T: std::fmt::Debug>(result: clast_browser_sdk::Result<T>) -> ErrorCode {
    result.unwrap_err().code().unwrap()
}

async fn urls(agent: &mut Client) -> Vec<String> {
    let tabs = agent.list_tabs().await.unwrap();
    tabs.into_iter().map(|t| t.url).collect()
}

/// Retries `check` until it holds: a lost app or a save takes a moment.
async fn eventually(what: &str, mut check: impl AsyncFnMut() -> bool) {
    tokio::time::timeout(Duration::from_secs(10), async {
        while !check().await {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .unwrap_or_else(|_| panic!("{what}"));
}

/// The state file once it names `url`.
async fn saved(dir: &Path, url: &str) {
    let file = dir.join("files/spaces.json");
    eventually("the tab is saved", || async {
        std::fs::read_to_string(&file).is_ok_and(|text| text.contains(url))
    })
    .await;
}

/// Two projects' agents and the person's window cannot list or act on each
/// other's tabs, and each space has a store of its own.
#[tokio::test]
async fn spaces_are_apart_from_each_other_and_from_the_window() {
    let dir = tempfile::tempdir().unwrap();
    let daemon = start(dir.path()).await;
    let app = App::start(dir.path());
    let mut window = daemon.window(true).await;
    let mut person = daemon.client(&window.token).await;
    person.open_tab(Some("https://person.test/")).await.unwrap();

    let a = daemon.join(&mut window, "/a").await;
    let b = daemon.join(&mut window, "/b").await;
    assert_ne!(a.workspace, b.workspace);
    assert_ne!(a.workspace, window.id);
    let (mut a, mut b) = (daemon.client(&a.token).await, daemon.client(&b.token).await);
    assert!(urls(&mut a).await.is_empty(), "not the person's tabs");
    let tab = a.open_tab(Some("https://a.test/")).await.unwrap();
    assert!(urls(&mut b).await.is_empty(), "not the other project's");
    assert_eq!(
        code(b.navigate(&tab, "https://b.test/").await),
        ErrorCode::UnknownTab
    );
    assert_eq!(urls(&mut person).await, ["https://person.test/"]);
    let stores = app.handed();
    assert_eq!(stores.len(), 2);
    assert_ne!(stores[0], stores[1]);

    // The window lists both grants, and revoking one leaves the space.
    let grants = window.host.browser().grants(None).await.unwrap();
    assert!(grants.len() == 2 && grants.iter().all(|g| g.own_space));
    let of_a = grants.iter().find(|g| g.project.as_deref() == Some("/a"));
    let of_a = of_a.unwrap().grant.clone();
    window
        .host
        .browser()
        .revoke_grant(None, &of_a)
        .await
        .unwrap();
    eventually("the revoked agent is cut off", async || {
        a.list_tabs().await.is_err()
    })
    .await;
    assert_eq!(daemon.space("/a").await.unwrap().tabs, 1);
}

/// With no choice made, a join reaches the window, as before.
#[tokio::test]
async fn a_plain_join_still_reaches_the_window() {
    let dir = tempfile::tempdir().unwrap();
    let daemon = start(dir.path()).await;
    let mut window = daemon.window(true).await;
    let asked = daemon.ask(&window, "/a", false);
    let (request, own) = window.requested().await;
    assert!(!own);
    window
        .host
        .browser()
        .answer_join(request, true)
        .await
        .unwrap();
    assert_eq!(asked.await.unwrap().unwrap().workspace, window.id);
    assert!(daemon.space("/a").await.is_none());
    assert!(!dir.path().join("files/spaces.json").exists());
}

/// The person puts an agent that asked for the window in its own space,
/// "always": its next request goes there with no prompt, while a request
/// the approval did not answer still asks.
#[tokio::test]
async fn the_person_can_choose_the_space_for_a_project() {
    let dir = tempfile::tempdir().unwrap();
    let daemon = start(dir.path()).await;
    let mut window = daemon.window(true).await;
    let asked = daemon.ask(&window, "/a", false);
    let (request, _) = window.requested().await;
    let always = Some(JoinScope::Project);
    window
        .host
        .browser()
        .allow_join_in(request, always, true, JoinRole::Agent)
        .await
        .unwrap();
    let first = asked.await.unwrap().unwrap();
    assert_eq!(first.workspace, daemon.space("/a").await.unwrap().id);

    let again = daemon.ask(&window, "/a", false).await.unwrap().unwrap();
    assert_eq!(again.workspace, first.workspace);
    loop {
        match window.event().await {
            Event::Joined { own_space, .. } => break assert!(own_space),
            Event::JoinRequested { .. } => panic!("asked again"),
            _ => {}
        }
    }

    let other = daemon.ask(&window, "/a", true);
    let (request, own) = window.requested().await;
    assert!(own);
    window
        .host
        .browser()
        .answer_join(request, false)
        .await
        .unwrap();
    assert_eq!(code(other.await.unwrap()), ErrorCode::JoinDenied);
}

/// `sessions.auto_allow_join` covers a space outside the person's profile
/// only, as it does a join.
#[tokio::test]
async fn a_space_needs_the_same_approval_as_the_window() {
    let dir = tempfile::tempdir().unwrap();
    let daemon = start(dir.path()).await;
    daemon.service.set_auto_allow_join(true);
    let plain = daemon.window(false).await;
    let joined = daemon.ask(&plain, "/a", true).await.unwrap().unwrap();
    assert_eq!(joined.workspace, daemon.space("/a").await.unwrap().id);

    let mut profile = daemon.window(true).await;
    let asked = daemon.ask(&profile, "/a", true);
    let (request, _) = profile.requested().await;
    profile
        .host
        .browser()
        .answer_join(request, true)
        .await
        .unwrap();
    assert_eq!(asked.await.unwrap().unwrap().workspace, joined.workspace);

    // From then on the space asks in every window, also in the next service.
    drop((plain, profile, daemon));
    let daemon = start(dir.path()).await;
    daemon.service.set_auto_allow_join(true);
    let mut plain = daemon.window(false).await;
    let asked = daemon.ask(&plain, "/a", true);
    let (request, _) = plain.requested().await;
    plain
        .host
        .browser()
        .answer_join(request, false)
        .await
        .unwrap();
    assert_eq!(code(asked.await.unwrap()), ErrorCode::JoinDenied);
    daemon.ask(&plain, "/b", true).await.unwrap().unwrap();
}

/// The project's next agent finds the same store and tabs after the first
/// left, the app quit, and `sessions.keep_settled` ran out.
#[tokio::test]
async fn a_returning_agent_finds_its_space_as_it_left_it() {
    let dir = tempfile::tempdir().unwrap();
    let daemon = start(dir.path()).await;
    let app = App::start(dir.path());
    let mut window = daemon.window(true).await;
    let first = daemon.join(&mut window, "/a").await;
    let mut agent = daemon.client(&first.token).await;
    agent.open_tab(Some("https://a.test/inbox")).await.unwrap();
    let store = app.handed().remove(0);
    drop(agent);

    eventually("the agent left", || async {
        daemon.space("/a").await.unwrap().agents == 0
    })
    .await;
    for _ in 0..3 {
        daemon
            .service
            .settle_once(Duration::ZERO, Duration::ZERO)
            .await;
    }
    let settled = daemon.space("/a").await.unwrap();
    assert_eq!(settled.state, SessionState::Settled);
    assert_eq!(settled.ends_ms, None);

    drop(app);
    let app = App::start(dir.path());
    let back = daemon.join(&mut window, "/a").await;
    assert_eq!(back.workspace, first.workspace);
    let mut agent = daemon.client(&back.token).await;
    eventually("the new app hosts the space", async || {
        agent.list_tabs().await.is_ok() && !app.handed().is_empty()
    })
    .await;
    assert_eq!(urls(&mut agent).await, ["https://a.test/inbox"]);
    assert_eq!(app.handed(), [store]);
}

/// The service stops for an update or a reboot: the next one lists the
/// space with its tabs, color and glyph, and hands the app the same store.
#[tokio::test]
async fn a_space_survives_the_service() {
    let dir = tempfile::tempdir().unwrap();
    let daemon = start(dir.path()).await;
    let app = App::start(dir.path());
    let mut window = daemon.window(true).await;
    let joined = daemon.join(&mut window, "/a").await;
    let mut agent = daemon.client(&joined.token).await;
    let tab = agent.open_tab(Some("https://a.test/1")).await.unwrap();
    agent.open_tab(Some("https://a.test/2")).await.unwrap();
    agent.navigate(&tab, "https://a.test/3").await.unwrap();
    saved(dir.path(), "https://a.test/3").await;
    let before = daemon.space("/a").await.unwrap();
    let store = app.handed().remove(0);
    drop((agent, window, daemon, app));

    let daemon = start(dir.path()).await;
    let app = App::start(dir.path());
    let after = daemon.space("/a").await.unwrap();
    assert_eq!(after.state, SessionState::Settled);
    assert_eq!(after.id, before.id, "a delete reaches the same space");
    assert_eq!(after.identity, before.identity);
    assert_eq!(after.created_ms, before.created_ms);
    assert_eq!(after.tabs, 2);
    assert!(app.handed().is_empty(), "nothing loads before it is used");

    // The person looks at it with no agent around.
    let mut owner = daemon.client(&daemon.owner).await;
    owner.browser().revive_session(&after.id).await.unwrap();
    assert_eq!(app.handed(), [store]);

    let mut window = daemon.window(true).await;
    let back = daemon.join(&mut window, "/a").await;
    assert_eq!(back.workspace, after.id);
    let mut agent = daemon.client(&back.token).await;
    assert_eq!(
        urls(&mut agent).await,
        ["https://a.test/3", "https://a.test/2"]
    );
}

/// A settled space keeps no service running: an app update can replace it.
#[tokio::test]
async fn only_a_space_in_use_keeps_the_service_running() {
    let dir = tempfile::tempdir().unwrap();
    let daemon = start(dir.path()).await;
    let window = {
        let mut window = daemon.window(true).await;
        daemon.join(&mut window, "/a").await;
        window
    };
    let mut owner = daemon.client(&daemon.owner).await;
    owner.browser().end_session(&window.id).await.unwrap();
    eventually("the window's session ended", || async {
        daemon.sessions().await.len() == 1
    })
    .await;
    drop((owner, window));

    let idle = Duration::from_millis(200);
    let unused = daemon.service.clone().exit_when_unused(idle);
    assert!(tokio::time::timeout(idle * 5, unused).await.is_err());
    daemon.service.settle_once(Duration::ZERO, HOUR).await;
    let unused = daemon.service.clone().exit_when_unused(idle);
    tokio::time::timeout(Duration::from_secs(10), unused)
        .await
        .expect("a settled space does not hold the service");
}

/// Ending a space is refused until the client says the person agreed to
/// lose it. Then its tabs close, its store goes, and the next service has
/// nothing of it; a project that asks again starts a new one.
#[tokio::test]
async fn deleting_a_space_takes_a_confirmation_and_removes_its_store() {
    let dir = tempfile::tempdir().unwrap();
    let daemon = start(dir.path()).await;
    let app = App::start(dir.path());
    let mut window = daemon.window(true).await;
    let joined = daemon.join(&mut window, "/a").await;
    let mut agent = daemon.client(&joined.token).await;
    agent.open_tab(Some("https://a.test/")).await.unwrap();
    saved(dir.path(), "https://a.test/").await;
    let store = app.handed().remove(0);

    let mut owner = daemon.client(&daemon.owner).await;
    let refused = owner
        .browser()
        .end_session(&joined.workspace)
        .await
        .unwrap_err();
    assert_eq!(refused.code(), Some(ErrorCode::BadRequest));
    let text = refused.to_string();
    assert!(text.contains("logins") && text.contains("/a"), "{text}");
    assert_eq!(
        daemon.space("/a").await.unwrap().state,
        SessionState::Active
    );

    owner
        .browser()
        .delete_space(&joined.workspace)
        .await
        .unwrap();
    eventually("the app removed the store", || async {
        app.forgot() == [store.clone()]
    })
    .await;
    assert!(daemon.space("/a").await.is_none());
    assert_eq!(
        code(
            Client::connect(&daemon.socket, &joined.token)
                .await
                .map(drop)
        ),
        ErrorCode::Unauthorized
    );
    let fresh = daemon.join(&mut window, "/a").await;
    let mut agent = daemon.client(&fresh.token).await;
    assert!(urls(&mut agent).await.is_empty());
    assert_ne!(app.handed().pop().unwrap(), store);
}

/// A space deleted while no app runs keeps nothing: the next app to start
/// is told to remove its store, also by the next service.
#[tokio::test]
async fn a_store_deleted_with_no_app_running_is_removed_by_the_next_app() {
    let dir = tempfile::tempdir().unwrap();
    let daemon = start(dir.path()).await;
    let mut window = daemon.window(true).await;
    let joined = daemon.join(&mut window, "/a").await;
    let mut owner = daemon.client(&daemon.owner).await;
    owner
        .browser()
        .delete_space(&joined.workspace)
        .await
        .unwrap();
    eventually("the space is gone", || async {
        daemon.space("/a").await.is_none()
    })
    .await;
    drop((owner, window, daemon));

    let daemon = start(dir.path()).await;
    assert!(daemon.sessions().await.is_empty());
    let app = App::start(dir.path());
    let _profile = ProfileHost::attach(daemon.client(&daemon.owner).await)
        .await
        .unwrap();
    eventually("the app removed the store", || async {
        app.forgot().len() == 1
    })
    .await;
}

/// The store of a WebKit workspace that is no space goes with it. With no app
/// running at its end, or with the service gone first, the next app is told
/// to remove it. A running workspace's store and a space's stay.
#[tokio::test]
async fn the_next_app_removes_the_stores_workspaces_left_behind() {
    let dir = tempfile::tempdir().unwrap();
    let daemon = start(dir.path()).await;
    let app = App::start(dir.path());
    let mut window = daemon.window(true).await;
    let joined = daemon.join(&mut window, "/a").await;
    // The first call hands the space to the app.
    let mut agent = daemon.client(&joined.token).await;
    agent.list_tabs().await.unwrap();
    let mut owner = daemon.client(&daemon.owner).await;
    let ended = owner
        .create_workspace_on(WorkspaceOptions::new(WorkspaceEngine::Webkit))
        .await
        .unwrap();
    let left = owner
        .create_workspace_on(WorkspaceOptions::new(WorkspaceEngine::Webkit))
        .await
        .unwrap();
    let [_space, ended_store, left_store] = app.handed().try_into().unwrap();

    drop(app);
    owner.browser().end_session(&ended.workspace).await.unwrap();
    eventually("its store is up for removal", || async {
        let file = spaces_file(dir.path());
        let (deleted, running) = file.split_once("\"workspaces\"").unwrap();
        deleted.contains(&ended_store) && running.contains(&left_store)
    })
    .await;
    // The service has tried, and reached no app.
    tokio::time::sleep(Duration::from_millis(200)).await;
    let app = App::start(dir.path());
    let profile = daemon.client(&daemon.owner).await;
    let profile = ProfileHost::attach(profile).await.unwrap();
    eventually("the next app removed the ended one's store", || async {
        !app.forgot().is_empty()
    })
    .await;
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert_eq!(app.forgot(), [ended_store.as_str()]);
    let sessions = daemon.sessions().await;
    assert!(sessions.iter().any(|s| s.id == left.workspace));

    // Nothing runs as this service goes: it is aborted, as by a kill.
    drop((app, profile, agent, owner, window, daemon));
    let daemon = start(dir.path()).await;
    let app = App::start(dir.path());
    let profile = daemon.client(&daemon.owner).await;
    let _profile = ProfileHost::attach(profile).await.unwrap();
    eventually("the next app removed the left one's store", || async {
        app.forgot().contains(&left_store)
    })
    .await;
    tokio::time::sleep(Duration::from_millis(200)).await;
    let mut forgot = app.forgot();
    forgot.retain(|s| *s != ended_store);
    assert_eq!(forgot, [left_store], "the space's store stays");
    assert!(daemon.space("/a").await.is_some());
}

/// A state directory that cannot be written keeps no WebKit workspace from
/// starting, and the running app still removes its store.
#[tokio::test]
async fn a_workspace_that_cannot_be_written_down_still_loses_its_store() {
    let dir = tempfile::tempdir().unwrap();
    let daemon = start(dir.path()).await;
    let app = App::start(dir.path());
    std::fs::create_dir_all(dir.path().join("files/spaces.json.tmp")).unwrap();
    let mut owner = daemon.client(&daemon.owner).await;
    let grant = owner
        .create_workspace_on(WorkspaceOptions::new(WorkspaceEngine::Webkit))
        .await
        .unwrap();
    owner.browser().end_session(&grant.workspace).await.unwrap();
    eventually("the app removed the store", || async {
        app.forgot() == app.handed()
    })
    .await;
}

/// #255: a store stays listed until an app says it is gone. One the app
/// could not remove is tried again by the next app; one it removed leaves
/// the list while that app keeps running.
#[tokio::test]
async fn a_store_stays_listed_until_an_app_removed_it() {
    let dir = tempfile::tempdir().unwrap();
    let daemon = start(dir.path()).await;
    let app = App::start(dir.path());
    app.removing(Removing::Kept);
    let mut owner = daemon.client(&daemon.owner).await;
    let kept = owner
        .create_workspace_on(WorkspaceOptions::new(WorkspaceEngine::Webkit))
        .await
        .unwrap();
    owner.browser().end_session(&kept.workspace).await.unwrap();
    let [kept_store] = app.handed().try_into().unwrap();
    eventually("the app was told", || async { !app.forgot().is_empty() }).await;
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert!(
        spaces_file(dir.path()).contains(&kept_store),
        "a store WebKit kept stays listed"
    );

    app.removing(Removing::Gone);
    let gone = owner
        .create_workspace_on(WorkspaceOptions::new(WorkspaceEngine::Webkit))
        .await
        .unwrap();
    owner.browser().end_session(&gone.workspace).await.unwrap();
    let gone_store = app.handed().pop().unwrap();
    eventually("a removed store leaves the list", || async {
        !spaces_file(dir.path()).contains(&gone_store)
    })
    .await;
    assert!(spaces_file(dir.path()).contains(&kept_store));
    assert_eq!(
        app.forgot(),
        [kept_store.clone(), gone_store],
        "the same app does not try the kept one again"
    );

    drop(app);
    let app = App::start(dir.path());
    let profile = daemon.client(&daemon.owner).await;
    let _profile = ProfileHost::attach(profile).await.unwrap();
    eventually("the next app removed the kept one", || async {
        !spaces_file(dir.path()).contains(&kept_store)
    })
    .await;
    assert_eq!(app.forgot(), [kept_store]);
}

/// #255: ending a session does not wait for its store's removal, and the
/// store stays listed until the removal is done.
#[tokio::test]
async fn a_slow_removal_holds_up_no_session_end() {
    let dir = tempfile::tempdir().unwrap();
    let daemon = start(dir.path()).await;
    let app = App::start(dir.path());
    app.removing(Removing::After(Duration::from_secs(3)));
    let mut owner = daemon.client(&daemon.owner).await;
    let grant = owner
        .create_workspace_on(WorkspaceOptions::new(WorkspaceEngine::Webkit))
        .await
        .unwrap();
    let [store] = app.handed().try_into().unwrap();
    let ending = std::time::Instant::now();
    owner.browser().end_session(&grant.workspace).await.unwrap();
    assert!(
        ending.elapsed() < Duration::from_secs(2),
        "the end waited {:?}",
        ending.elapsed()
    );
    eventually("the app was told", || async { !app.forgot().is_empty() }).await;
    assert!(spaces_file(dir.path()).contains(&store));
    eventually("the removed store leaves the list", || async {
        !spaces_file(dir.path()).contains(&store)
    })
    .await;
}

/// While the state directory cannot be written, a space the person approved
/// from their profile lets nobody in, since the next service would not know
/// to ask; and a deleted one keeps its store until the delete is written,
/// also when it was the last space.
#[tokio::test]
async fn nothing_is_granted_or_removed_that_the_next_service_would_not_know() {
    let dir = tempfile::tempdir().unwrap();
    let daemon = start(dir.path()).await;
    daemon.service.set_auto_allow_join(true);
    let app = App::start(dir.path());
    let plain = daemon.window(false).await;
    let joined = daemon.ask(&plain, "/a", true).await.unwrap().unwrap();
    let blocked = dir.path().join("files/spaces.json.tmp");
    std::fs::create_dir(&blocked).unwrap();

    let mut profile = daemon.window(true).await;
    let asked = daemon.ask(&profile, "/a", true);
    let (request, _) = profile.requested().await;
    profile
        .host
        .browser()
        .answer_join(request, true)
        .await
        .unwrap();
    assert_eq!(code(asked.await.unwrap()), ErrorCode::Engine);

    let mut owner = daemon.client(&daemon.owner).await;
    owner
        .browser()
        .delete_space(&joined.workspace)
        .await
        .unwrap();
    eventually("the space is gone", || async {
        daemon.space("/a").await.is_none()
    })
    .await;
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert!(app.forgot().is_empty());

    std::fs::remove_dir(&blocked).unwrap();
    daemon.service.save_spaces().await;
    drop((owner, plain, profile, daemon));
    let daemon = start(dir.path()).await;
    assert!(daemon.space("/a").await.is_none());
    let owner = daemon.client(&daemon.owner).await;
    let _profile = ProfileHost::attach(owner).await.unwrap();
    eventually("the app removed the store", || async {
        app.forgot().len() == 1
    })
    .await;
}

/// An own space belongs to a project and needs the app.
#[tokio::test]
async fn a_space_needs_a_project_and_the_app() {
    let dir = tempfile::tempdir().unwrap();
    let daemon = start(dir.path()).await;
    let window = daemon.window(true).await;
    let unnamed = daemon.ask(&window, "", true).await.unwrap();
    assert_eq!(code(unnamed), ErrorCode::BadRequest);

    let other = tempfile::tempdir().unwrap();
    let socket = other.path().join("browser.sock");
    let listener = Listener::bind(&socket).unwrap();
    let (service, _) = Service::new(FakeEngine, other.path().join("files"));
    tokio::spawn(service.serve(listener));
    let mut pairing = Client::pair(&socket).await.unwrap();
    let refused = pairing.request_own_space("w1", "agent", "/a").await;
    assert_eq!(code(refused), ErrorCode::Unsupported);
}

fn cookie(name: &str, domain: &str) -> SiteCookie {
    SiteCookie {
        name: name.into(),
        value: format!("{name}-value"),
        domain: domain.into(),
        path: "/".into(),
        expires: Some(4_000_000_000),
        secure: true,
        http_only: true,
        same_site: None,
    }
}

/// `agent` asks for a.test and the person allows it "always for this site"
/// with `cookies`.
async fn sign_in(
    profile: &mut ProfileHost,
    agent: &mut Client,
    cookies: Vec<SiteCookie>,
) -> SiteSignin {
    let allow = async {
        loop {
            if let Some(Event::SiteSigninRequested { request, .. }) = profile.next().await.unwrap()
            {
                let scope = SigninScope::Site;
                return profile.allow_site_signin(request, scope, cookies).await;
            }
        }
    };
    let (signin, allowed) = tokio::join!(agent.signin().request_site_signin("a.test", None), allow);
    allowed.unwrap();
    signin.unwrap()
}

/// The names of the cookies in `store`, sorted.
fn names(stores: &Stores, store: &str) -> Vec<String> {
    let stores = stores.lock().unwrap();
    let mut names: Vec<_> = stores[store]
        .cookies
        .iter()
        .map(|c| c.name.clone())
        .collect();
    names.sort();
    names
}

/// The cookies the last load of `url` in `store` was sent, once there were
/// `loads` of it.
async fn sent(stores: &Stores, store: &str, url: &str, loads: usize) -> Vec<String> {
    let of = || {
        let stores = stores.lock().unwrap();
        let all = stores[store].loads.iter().filter(|(u, _)| u == url);
        all.map(|(_, sent)| sent.clone()).collect::<Vec<_>>()
    };
    eventually("the page loads", || async { of().len() >= loads }).await;
    of().pop().unwrap()
}

async fn revoke_all(daemon: &Daemon) {
    let mut owner = daemon.client(&daemon.owner).await;
    for approval in owner.signin().list_site_signins().await.unwrap() {
        owner
            .signin()
            .revoke_site_signin(&approval.approval)
            .await
            .unwrap();
    }
}

fn spaces_file(dir: &Path) -> String {
    std::fs::read_to_string(dir.join("files/spaces.json")).unwrap()
}

/// #198: an approved site's cookies, and no other's, land in the space that
/// asked; a revoke deletes them and nothing else there.
#[tokio::test]
async fn a_site_sign_in_is_copied_into_the_space_until_revoked() {
    let dir = tempfile::tempdir().unwrap();
    let daemon = start(dir.path()).await;
    let stores = Stores::default();
    let app = App::on(dir.path(), stores.clone());
    let mut profile = ProfileHost::attach(daemon.client(&daemon.owner).await)
        .await
        .unwrap();
    let mut window = daemon.window(true).await;
    let joined = daemon.join(&mut window, "/a").await;
    let mut agent = daemon.client(&joined.token).await;
    agent.open_tab(Some("https://a.test/")).await.unwrap();
    let store = app.handed().remove(0);
    let own = cookie("own", "a.test");
    let on_disk = |c| {
        stores
            .lock()
            .unwrap()
            .get_mut(&store)
            .unwrap()
            .cookies
            .push(c)
    };
    on_disk(own);

    let given = vec![
        cookie("sid", ".a.test"),
        cookie("host", "www.a.test"),
        cookie("refused", "a.test"),
        cookie("other", "b.test"),
    ];
    let signin = sign_in(&mut profile, &mut agent, given).await;
    assert_eq!(signin.copied, 2);
    assert_eq!(signin.refused, ["refused", "other"]);
    assert_eq!(names(&stores, &store), ["host", "own", "sid"]);
    let file = spaces_file(dir.path());
    assert!(file.contains("\"sid\""), "{file}");
    assert!(!file.contains("sid-value"), "no value is written: {file}");
    assert!(!file.contains("refused"), "{file}");

    revoke_all(&daemon).await;
    assert_eq!(names(&stores, &store), ["own"]);
    assert!(!spaces_file(dir.path()).contains("\"sid\""));
}

/// An approval revoked while no app hosts the space: the next app deletes
/// its cookies before the space's tabs load again.
#[tokio::test]
async fn a_sign_in_revoked_while_the_app_is_gone_is_deleted_before_any_tab_loads() {
    let dir = tempfile::tempdir().unwrap();
    let daemon = start(dir.path()).await;
    let stores = Stores::default();
    let app = App::on(dir.path(), stores.clone());
    let mut profile = ProfileHost::attach(daemon.client(&daemon.owner).await)
        .await
        .unwrap();
    let mut window = daemon.window(true).await;
    let joined = daemon.join(&mut window, "/a").await;
    let mut agent = daemon.client(&joined.token).await;
    let url = "https://a.test/";
    agent.open_tab(Some(url)).await.unwrap();
    let store = app.handed().remove(0);
    sign_in(&mut profile, &mut agent, vec![cookie("sid", ".a.test")]).await;

    drop(app);
    let app = App::on(dir.path(), stores.clone());
    eventually("a new app hosts the space", async || {
        agent.list_tabs().await.is_ok() && !app.handed().is_empty()
    })
    .await;
    let kept = sent(&stores, &store, url, 2).await;
    assert_eq!(kept, ["sid"], "an approval outlives the app");

    drop(app);
    // Until the service noticed, a delete would go to the app that left.
    tokio::time::sleep(Duration::from_millis(200)).await;
    revoke_all(&daemon).await;
    assert_eq!(names(&stores, &store), ["sid"], "no app could delete it");
    let app = App::on(dir.path(), stores.clone());
    eventually("a new app hosts the space", async || {
        agent.list_tabs().await.is_ok() && !app.handed().is_empty()
    })
    .await;
    assert!(sent(&stores, &store, url, 3).await.is_empty());
    assert!(names(&stores, &store).is_empty());
    eventually("the file no longer names it", || async {
        !spaces_file(dir.path()).contains("\"sid\"")
    })
    .await;
}

/// Approvals end with the service, so the next one has their cookies deleted
/// before the space's tabs load. One the space sets itself after that stays.
#[tokio::test]
async fn a_sign_in_does_not_outlive_the_service_that_approved_it() {
    let dir = tempfile::tempdir().unwrap();
    let daemon = start(dir.path()).await;
    let stores = Stores::default();
    let app = App::on(dir.path(), stores.clone());
    let mut profile = ProfileHost::attach(daemon.client(&daemon.owner).await)
        .await
        .unwrap();
    let mut window = daemon.window(true).await;
    let joined = daemon.join(&mut window, "/a").await;
    let mut agent = daemon.client(&joined.token).await;
    let url = "https://a.test/";
    agent.open_tab(Some(url)).await.unwrap();
    let store = app.handed().remove(0);
    sign_in(&mut profile, &mut agent, vec![cookie("sid", ".a.test")]).await;
    saved(dir.path(), url).await;
    drop((agent, window, profile, daemon, app));

    for (loads, expected) in [(2, vec![]), (3, vec!["sid".to_owned()])] {
        let daemon = start(dir.path()).await;
        let _app = App::on(dir.path(), stores.clone());
        let space = daemon.space("/a").await.unwrap();
        let mut owner = daemon.client(&daemon.owner).await;
        owner.browser().revive_session(&space.id).await.unwrap();
        assert_eq!(sent(&stores, &store, url, loads).await, expected);
        eventually("the file no longer names it", || async {
            !spaces_file(dir.path()).contains("\"sid\"")
        })
        .await;
        // The person signs in inside the space.
        let mut stores = stores.lock().unwrap();
        stores.get_mut(&store).unwrap().cookies = vec![cookie("sid", ".a.test")];
    }
}

/// A copy that never ran takes nothing back: the space's own cookie of the
/// same name stays.
#[tokio::test]
async fn a_copy_that_never_ran_leaves_the_spaces_own_cookie() {
    let dir = tempfile::tempdir().unwrap();
    let daemon = start(dir.path()).await;
    let stores = Stores::default();
    let app = App::on(dir.path(), stores.clone());
    let mut profile = ProfileHost::attach(daemon.client(&daemon.owner).await)
        .await
        .unwrap();
    let mut window = daemon.window(true).await;
    let joined = daemon.join(&mut window, "/a").await;
    let mut agent = daemon.client(&joined.token).await;
    let url = "https://a.test/";
    agent.open_tab(Some(url)).await.unwrap();
    let store = app.handed().remove(0);
    let sid = || vec![cookie("sid", ".a.test")];
    stores.lock().unwrap().get_mut(&store).unwrap().cookies = sid();

    let mut asking = daemon.client(&joined.token).await;
    let asked =
        tokio::spawn(async move { asking.signin().request_site_signin("a.test", None).await });
    let request = loop {
        if let Some(Event::SiteSigninRequested { request, .. }) = profile.next().await.unwrap() {
            break request;
        }
    };
    // While the person decides, an app that takes no cookies replaces it.
    drop(app);
    tokio::time::sleep(Duration::from_millis(200)).await;
    let app = App::declaring(dir.path(), stores.clone(), &["open", "navigate"]);
    let allowed = profile.allow_site_signin(request, SigninScope::Site, sid());
    allowed.await.unwrap();
    assert_eq!(code(asked.await.unwrap()), ErrorCode::Unsupported);
    assert!(!spaces_file(dir.path()).contains("\"sid\""));

    drop(app);
    let app = App::on(dir.path(), stores.clone());
    eventually("a new app hosts the space", async || {
        agent.list_tabs().await.is_ok() && !app.handed().is_empty()
    })
    .await;
    assert_eq!(sent(&stores, &store, url, 3).await, ["sid"]);
}

/// A window's store is the person's own: a copy there, and the revoke after
/// it, would change their sign-ins. Nobody is asked.
#[tokio::test]
async fn a_window_takes_no_site_sign_in_whatever_its_host_declares() {
    let dir = tempfile::tempdir().unwrap();
    let daemon = start(dir.path()).await;
    let _profile = ProfileHost::attach(daemon.client(&daemon.owner).await)
        .await
        .unwrap();
    let window = daemon.window(true).await;
    let mut agent = daemon.client(&window.token).await;
    let refused = agent.signin().request_site_signin("a.test", None).await;
    assert_eq!(code(refused), ErrorCode::Unsupported);
}
