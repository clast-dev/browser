//! #532: an app other than Clast Browser is the visible browser. The first
//! test runs the real service, which starts this test program again as that
//! app ([`the_small_app`]); the others stand in for the apps themselves.

use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use clast_browser_engine::Engine as _;
use clast_browser_engine_fake::FakeEngine;
use clast_browser_os::local;
use clast_browser_sdk::host::{
    AppListener, AppRequest, BrowserApp, Host, HostCalls, HostEvent, HostOp, HostResult, HostSender,
};
use clast_browser_sdk::{
    Client, Endpoint, ErrorCode, Event, JoinRole, WorkspaceEngine, WorkspaceGrant, WorkspaceOptions,
};
use clast_browser_service::{Config, Service};

const WAIT: Duration = Duration::from_secs(20);

async fn within<T>(what: &str, future: impl Future<Output = T>) -> T {
    tokio::time::timeout(WAIT, future)
        .await
        .unwrap_or_else(|_| panic!("{what} within {WAIT:?}"))
}

struct Daemon {
    child: Child,
    dir: tempfile::TempDir,
}

impl Daemon {
    /// The service, copied away from the build directory: no
    /// `clast-browser-shell` is beside it.
    fn start(dir: tempfile::TempDir) -> Self {
        let name = Path::new(env!("CARGO_BIN_EXE_clast-browserd"));
        let program = dir.path().join(name.file_name().unwrap());
        if !program.exists() {
            std::fs::copy(name, &program).unwrap();
        }
        let mut command = Command::new(program);
        command
            .arg("--socket")
            .arg(dir.path().join("b.sock"))
            .arg("--state-dir")
            .arg(dir.path().join("state"))
            .arg("--cache-dir")
            .arg(dir.path().join("cache"))
            .stdin(Stdio::null());
        // #796: a process that another test forks meanwhile can hold the copy
        // open for writing until it runs its own program.
        let mut tries = 0;
        let child = loop {
            match command.spawn() {
                Err(e) if e.kind() == std::io::ErrorKind::ExecutableFileBusy && tries < 100 => {
                    tries += 1;
                    std::thread::sleep(Duration::from_millis(20));
                }
                spawned => break spawned.unwrap(),
            }
        };
        Self { child, dir }
    }

    fn socket(&self) -> PathBuf {
        self.dir.path().join("b.sock")
    }

    async fn owner(&self) -> Client {
        within("the service answers", async {
            loop {
                let token = std::fs::read_to_string(self.dir.path().join("state/owner-token"));
                if let Ok(token) = token
                    && let Ok(owner) = Client::connect(&self.socket(), &token).await
                {
                    return owner;
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await
    }

    fn stop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

impl Drop for Daemon {
    fn drop(&mut self) {
        self.stop();
    }
}

/// The socket [`the_small_app`] listens on.
fn small_app_socket(state_dir: &Path) -> PathBuf {
    state_dir.join("small-app.sock")
}

#[tokio::test(flavor = "multi_thread")]
async fn a_registered_app_opens_the_agents_visible_workspace() {
    let mut daemon = Daemon::start(tempfile::tempdir().unwrap());
    let state = daemon.dir.path().join("state");
    let app = BrowserApp {
        program: std::env::current_exe().unwrap(),
        args: ["browser_app::the_small_app", "--exact", "--ignored"]
            .map(str::to_owned)
            .to_vec(),
        socket: small_app_socket(&state),
    };
    let mut owner = daemon.owner().await;
    assert_eq!(owner.browser().app().await.unwrap(), None);
    owner.browser().set_app(Some(app.clone())).await.unwrap();
    drop(owner);

    // The choice outlives the service.
    daemon.stop();
    let dir = std::mem::replace(&mut daemon.dir, tempfile::tempdir().unwrap());
    std::fs::remove_file(dir.path().join("state/owner-token")).unwrap();
    let daemon = Daemon::start(dir);
    let mut owner = daemon.owner().await;
    assert_eq!(owner.browser().app().await.unwrap(), Some(app));

    let mut agent = Client::pair(&daemon.socket()).await.unwrap();
    assert!(!agent.list_joinable().await.unwrap().host_connected);
    agent.open_browser().await.unwrap();
    let window = within("the app's window", async {
        loop {
            if let [window] = &agent.list_joinable().await.unwrap().workspaces[..] {
                return window.clone();
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await;
    assert_eq!(window.title, "Small app");
    let joining = agent.request_join(&window.workspace, "agent");
    let grant = within("the app's answer", joining).await.unwrap();
    let mut agent = Client::connect(&daemon.socket(), &grant.token)
        .await
        .unwrap();
    let opening = agent.open_tab(Some("https://small.test/"));
    let tab = within("a tab in the app", opening).await.unwrap();
    let tabs = agent.list_tabs().await.unwrap();
    assert_eq!(tabs.len(), 1);
    assert_eq!(tabs[0].tab, tab);
}

/// The registered app of the test above, a process of its own. It ends with
/// the service.
#[tokio::test]
#[ignore = "the service starts it"]
async fn the_small_app() {
    let endpoint = Endpoint::from_env().unwrap();
    let state = endpoint.state_dir.clone().unwrap();
    // Run by hand, there is no such registration to act on.
    let registered = std::fs::read_to_string(state.join("browser-app.json")).unwrap_or_default();
    if !registered.contains("the_small_app") {
        return;
    }
    let mut requests = AppListener::bind(small_app_socket(&state)).unwrap();
    let call = requests.next().await;
    assert_eq!(call.request, AppRequest::Open);
    call.accept().await.unwrap();

    let hosted = WorkspaceOptions::new(WorkspaceEngine::Hosted);
    let mut owner = endpoint.for_person().await.unwrap();
    let grant = owner.create_workspace_on(hosted).await.unwrap();
    let (mut calls, views) = Host::connect(&endpoint.socket, &grant.host_token, "small", &["open"])
        .await
        .unwrap();
    let showing = async {
        while let Ok(Some(call)) = calls.next_call().await {
            if let HostOp::OpenTab { url } = &call.call {
                let url = url.clone().unwrap_or_default();
                let title = "Small".to_owned();
                views
                    .event(&call.tab, HostEvent::Title { url, title })
                    .await
                    .unwrap();
            }
            views.reply(call.id, 1, Ok(HostResult::Done)).await.unwrap();
        }
    };
    let asking = async {
        let connect = || Client::connect(&endpoint.socket, &grant.host_token);
        let mut events = connect().await.unwrap().subscribe().await.unwrap();
        let mut window = connect().await.unwrap();
        window
            .browser()
            .set_joinable(Some("Small app"))
            .await
            .unwrap();
        while let Ok(Some(event)) = events.next().await {
            if let Event::JoinRequested { request, .. } = event {
                window.browser().answer_join(request, true).await.unwrap();
            }
        }
    };
    tokio::join!(showing, asking);
}

/// A service in this process that could start the Mac app, though none is
/// there.
struct Env {
    socket: PathBuf,
    owner: String,
    dir: tempfile::TempDir,
}

async fn start() -> Env {
    let dir = tempfile::tempdir().unwrap();
    let socket = dir.path().join("browser.sock");
    let listener = local::Listener::bind(&socket).unwrap();
    let (service, owner) = Service::unstarted(
        "fake",
        FakeEngine.capabilities(),
        Config {
            files_dir: dir.path().join("files"),
            max_loaded_tabs: None,
            relaunch: None,
            settings: Vec::new(),
        },
    );
    service.set_webkit_host(dir.path().join("no-app"), socket.clone(), None);
    service.set_end_grace(Duration::ZERO);
    tokio::spawn(Arc::clone(&service).serve(listener));
    Env { socket, owner, dir }
}

impl Env {
    async fn owner(&self) -> Client {
        Client::connect(&self.socket, &self.owner).await.unwrap()
    }

    /// An app whose program is a file that never runs: it listens already.
    fn app(&self, name: &str) -> BrowserApp {
        let program = self.dir.path().join(name);
        std::fs::write(&program, "").unwrap();
        BrowserApp {
            socket: program.with_extension("sock"),
            program,
            args: Vec::new(),
        }
    }

    async fn register(&self, app: Option<&BrowserApp>) -> clast_browser_sdk::Result<()> {
        self.owner().await.browser().set_app(app.cloned()).await
    }

    /// A new WebKit workspace, which `app` must host.
    async fn hosted_by(&self, app: &mut AppListener) -> (WorkspaceGrant, String, App) {
        let mut owner = self.owner().await;
        let options = WorkspaceOptions::new(WorkspaceEngine::Webkit);
        let creating = tokio::spawn(async move { owner.create_workspace_on(options).await });
        let (store, host) = self.take(app).await;
        (creating.await.unwrap().unwrap(), store, host)
    }

    /// Hosts the workspace `app` is asked to; its store and the connection.
    async fn take(&self, app: &mut AppListener) -> (String, App) {
        let call = within("a workspace to host", app.next()).await;
        let AppRequest::Host {
            token,
            store: Some(store),
        } = call.request.clone()
        else {
            panic!("expected a workspace, got {:?}", call.request);
        };
        call.accept().await.unwrap();
        let host = Host::connect(&self.socket, &token, "webkit", &["open"]);
        (store, host.await.unwrap())
    }

    async fn end(&self, workspace: &str) {
        let mut owner = self.owner().await;
        owner.browser().end_session(workspace).await.unwrap();
    }
}

type App = (HostCalls, HostSender);

/// The store `app` is told to forget, which it does.
async fn forgotten(app: &mut AppListener) -> String {
    let call = within("a store to forget", app.next()).await;
    let AppRequest::Forget { store } = call.request.clone() else {
        panic!("expected a store to forget, got {:?}", call.request);
    };
    call.accept().await.unwrap();
    store
}

/// Site data is in the app that hosted it. Another app cannot open it, and
/// would say that a store it never had is gone.
#[tokio::test]
async fn a_workspace_stays_with_its_app_when_another_is_registered() {
    let env = start().await;
    let mut mac = AppListener::bind(env.socket.with_extension("shell.sock")).unwrap();
    let app = env.app("other");
    let mut other = AppListener::bind(&app.socket).unwrap();

    let (first, first_store, host) = env.hosted_by(&mut mac).await;
    env.register(Some(&app)).await.unwrap();
    let (second, second_store, _second) = env.hosted_by(&mut other).await;

    // Its app quit: the next call goes to the same app, not to the new one.
    drop(host);
    let mut agent = Client::connect(&env.socket, &first.token).await.unwrap();
    let handed = Arc::new(AtomicBool::new(false));
    let taken = handed.clone();
    // The loss of the host reaches the service a moment later. The call that
    // hands the workspace over returns once the app is attached.
    let calls = tokio::spawn(async move {
        loop {
            if agent.list_tabs().await.is_ok() && taken.load(Ordering::SeqCst) {
                return;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    });
    let (store, _host) = env.take(&mut mac).await;
    handed.store(true, Ordering::SeqCst);
    within("the call that handed it over", calls).await.unwrap();
    assert_eq!(store, first_store);

    env.end(&first.workspace).await;
    assert_eq!(forgotten(&mut mac).await, first_store);
    env.register(None).await.unwrap();
    env.end(&second.workspace).await;
    assert_eq!(forgotten(&mut other).await, second_store);
    let (_, _, _host) = env.hosted_by(&mut mac).await;
}

/// A store its app could not remove comes again when the app next takes a
/// workspace: such an app need not register as the profile host.
#[tokio::test]
async fn a_registered_app_hears_of_the_stores_it_still_has() {
    let env = start().await;
    let app = env.app("other");
    env.register(Some(&app)).await.unwrap();
    let mut listening = AppListener::bind(&app.socket).unwrap();
    let (grant, store, _host) = env.hosted_by(&mut listening).await;
    env.end(&grant.workspace).await;
    let call = within("a store to forget", listening.next()).await;
    let forget = AppRequest::Forget {
        store: store.clone(),
    };
    assert_eq!(call.request, forget);
    call.refuse().await.unwrap();

    let (_, _, _host) = env.hosted_by(&mut listening).await;
    assert_eq!(forgotten(&mut listening).await, store);
}

/// The socket says which app it is: one that moved keeps its workspaces,
/// also once yet another app is registered.
#[tokio::test]
async fn an_app_that_moved_registers_again_and_keeps_its_workspaces() {
    let env = start().await;
    let app = env.app("other");
    env.register(Some(&app)).await.unwrap();
    let mut listening = AppListener::bind(&app.socket).unwrap();
    let (grant, _, host) = env.hosted_by(&mut listening).await;
    drop((host, listening));
    let mut agent = Client::connect(&env.socket, &grant.token).await.unwrap();
    let mut names = async |program: &Path| {
        let program = program.display().to_string();
        within("an error that names the program", async {
            loop {
                if let Err(e) = agent.list_tabs().await
                    && e.to_string().contains(&program)
                {
                    return;
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await;
    };
    let moved = BrowserApp {
        program: env.dir.path().join("moved"),
        ..app.clone()
    };
    std::fs::rename(&app.program, &moved.program).unwrap();
    names(&app.program).await;
    env.register(Some(&moved)).await.unwrap();
    names(&moved.program).await;
    env.register(Some(&env.app("third"))).await.unwrap();
    names(&moved.program).await;
}

/// Another copy of it would say the same, so none is started and nothing is
/// asked twice.
#[tokio::test]
async fn a_registered_app_that_refuses_is_asked_once() {
    let env = start().await;
    let app = env.app("other");
    env.register(Some(&app)).await.unwrap();
    let mut listening = AppListener::bind(&app.socket).unwrap();
    let mut owner = env.owner().await;
    let webkit = WorkspaceOptions::new(WorkspaceEngine::Webkit);
    let refusing = async {
        let call = listening.next().await;
        call.refuse().await.unwrap();
    };
    let creating = owner.create_workspace_on(webkit);
    let (created, ()) = within("the refusal", async { tokio::join!(creating, refusing) }).await;
    let refused = created.unwrap_err().to_string();
    assert!(refused.contains("refused the request"), "{refused}");
    // The failed workspace's store may have been opened.
    forgotten(&mut listening).await;
}

#[tokio::test]
async fn only_the_owner_registers_an_app_that_exists() {
    let env = start().await;
    let app = env.app("other");
    let mut owner = env.owner().await;
    let hosted = WorkspaceOptions::new(WorkspaceEngine::Hosted);
    let grant = owner.create_workspace_on(hosted).await.unwrap();
    let mut clients = Vec::new();
    for role in [JoinRole::Feature, JoinRole::App] {
        let let_in = owner.browser().issue_grant(&grant.workspace, "x", role);
        let token = let_in.await.unwrap().token;
        clients.push(Client::connect(&env.socket, &token).await.unwrap());
    }
    for token in [&grant.token, &grant.host_token] {
        clients.push(Client::connect(&env.socket, token).await.unwrap());
        let v4 = Client::connect_negotiated(&env.socket, token).await;
        clients.push(v4.unwrap());
    }
    for mut client in clients {
        let set = client.browser().set_app(Some(app.clone())).await;
        assert_eq!(set.unwrap_err().code(), Some(ErrorCode::Forbidden));
        let get = client.browser().app().await;
        assert_eq!(get.unwrap_err().code(), Some(ErrorCode::Forbidden));
    }
    let mut pairing = Client::pair(&env.socket).await.unwrap();
    let set = pairing.browser().set_app(Some(app.clone())).await;
    assert!(set.is_err(), "a pairing connection registers nothing");
    let mut pairing = Client::pair(&env.socket).await.unwrap();
    assert!(pairing.browser().app().await.is_err());

    let bad = |change: &dyn Fn(&mut BrowserApp)| {
        let mut bad = app.clone();
        change(&mut bad);
        bad
    };
    for (bad, why) in [
        (
            bad(&|a| a.program = env.dir.path().join("gone")),
            "there is no program at",
        ),
        (
            bad(&|a| a.program = env.dir.path().into()),
            "Contents/MacOS",
        ),
        (bad(&|a| a.program = "app".into()), "absolute"),
        (bad(&|a| a.socket = "app.sock".into()), "absolute"),
        (
            bad(&|a| a.socket = env.socket.clone()),
            "Clast Browser's own",
        ),
        (
            bad(&|a| a.socket = env.socket.with_extension("shell.sock")),
            "Clast Browser's own",
        ),
    ] {
        let refused = env.register(Some(&bad)).await.unwrap_err();
        assert_eq!(refused.code(), Some(ErrorCode::BadRequest), "{refused}");
        assert!(refused.to_string().contains(why), "{refused}");
    }
    let registered = env.owner().await.browser().app().await.unwrap();
    assert_eq!(registered, None);
}

#[tokio::test]
async fn a_registered_app_that_is_gone_says_so() {
    let env = start().await;
    let app = env.app("other");
    env.register(Some(&app)).await.unwrap();
    std::fs::remove_file(&app.program).unwrap();
    let mut pairing = Client::pair(&env.socket).await.unwrap();
    let opened = pairing.open_browser().await.unwrap_err();
    let webkit = WorkspaceOptions::new(WorkspaceEngine::Webkit);
    let created = env.owner().await.create_workspace_on(webkit).await;
    for refused in [opened, created.unwrap_err()] {
        assert_eq!(refused.code(), Some(ErrorCode::Engine), "{refused}");
        let text = refused.to_string();
        let program = app.program.display().to_string();
        assert!(text.contains(&program), "{text}");
        assert!(text.contains("clast-browser app reset"), "{text}");
    }
}
