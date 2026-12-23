//! WebKit workspaces (#23): the service hands the host token to the Mac app
//! over the app's one-instance socket, starting the app when none answers.
//! A test listener stands in for the app here and attaches with the SDK's
//! host connection, as the app's views do.

use std::os::unix::fs::PermissionsExt as _;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use clast_browser_engine::Engine;
use clast_browser_engine_fake::FakeEngine;
use clast_browser_os::local::Listener;
use clast_browser_sdk::host::{Host, HostCalls, HostSender};
use clast_browser_sdk::{Client, ErrorCode, WorkspaceEngine, WorkspaceOptions};
use clast_browser_service::{Config, Service};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

struct Env {
    socket: PathBuf,
    service: Arc<Service>,
    owner: String,
    dir: tempfile::TempDir,
}

async fn start() -> Env {
    let dir = tempfile::tempdir().unwrap();
    let socket = dir.path().join("browser.sock");
    let listener = Listener::bind(&socket).unwrap();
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
    tokio::spawn(service.clone().serve(listener));
    Env {
        socket,
        service,
        owner,
        dir,
    }
}

impl Env {
    fn instance(&self) -> PathBuf {
        self.dir.path().join("browser.shell.sock")
    }

    async fn owner(&self) -> Client {
        Client::connect(&self.socket, &self.owner).await.unwrap()
    }
}

/// Answers one request line on `instance` with `ok`; the line.
async fn take_request(listener: &Listener) -> String {
    let (stream, _) = listener.accept().await.unwrap();
    let (read, mut write) = stream.into_split();
    let mut line = String::new();
    BufReader::new(read).read_line(&mut line).await.unwrap();
    write.write_all(b"ok\n").await.unwrap();
    line.trim_end().to_owned()
}

/// Answers one `host <token> <store>` request with `ok`; the token and
/// the store.
async fn take_host_and_store(listener: &Listener) -> (String, String) {
    let line = take_request(listener).await;
    let (token, store) = line
        .strip_prefix("host ")
        .expect("a host request")
        .split_once(' ')
        .expect("a WebKit workspace names its store");
    assert_eq!(store.len(), 32, "{store}");
    assert!(store.bytes().all(|b| b.is_ascii_hexdigit()), "{store}");
    (token.to_owned(), store.to_owned())
}

/// Answers one `host <token> <store>` request with `ok`; the token.
async fn take_host_request(listener: &Listener) -> String {
    take_host_and_store(listener).await.0
}

/// The app's side: takes the token, then attaches as the workspace's host.
fn fake_app(
    listener: Listener,
    socket: PathBuf,
) -> tokio::task::JoinHandle<(HostCalls, HostSender)> {
    tokio::spawn(async move {
        let token = take_host_request(&listener).await;
        Host::connect(&socket, &token, "webkit", &["open"])
            .await
            .unwrap()
    })
}

#[tokio::test]
async fn a_running_app_hosts_the_workspace_and_no_client_gets_its_host_token() {
    let env = start().await;
    let app = env.dir.path().join("no-app-to-start");
    env.service.set_webkit_host(app, env.socket.clone(), None);
    let attached = fake_app(Listener::bind(env.instance()).unwrap(), env.socket.clone());

    let grant = env
        .owner()
        .await
        .create_workspace_on(WorkspaceOptions::new(WorkspaceEngine::Webkit))
        .await
        .unwrap();
    assert_eq!(grant.host_token, "", "no client hosts this workspace");
    let _host = attached.await.unwrap();
    let mut agent = Client::connect(&env.socket, &grant.token).await.unwrap();
    assert!(agent.list_tabs().await.unwrap().is_empty());
}

/// The app quits: the next call hands the workspace to an app again, with
/// a fresh host token and the same store, so its site data comes back.
#[tokio::test]
async fn a_workspace_whose_app_quit_is_handed_again_with_its_store() {
    let env = start().await;
    env.service
        .set_webkit_host(env.dir.path().join("no-app"), env.socket.clone(), None);
    let listener = Listener::bind(env.instance()).unwrap();
    let mut owner = env.owner().await;
    let create = tokio::spawn(async move {
        owner
            .create_workspace_on(WorkspaceOptions::new(WorkspaceEngine::Webkit))
            .await
    });
    let (first, store) = take_host_and_store(&listener).await;
    let host = Host::connect(&env.socket, &first, "webkit", &["open"])
        .await
        .unwrap();
    let grant = create.await.unwrap().unwrap();
    let mut agent = Client::connect(&env.socket, &grant.token).await.unwrap();
    assert!(agent.list_tabs().await.unwrap().is_empty());

    drop(host);
    let socket = env.socket.clone();
    let app = tokio::spawn(async move {
        let (token, again) = take_host_and_store(&listener).await;
        let host = Host::connect(&socket, &token, "webkit", &["open"])
            .await
            .unwrap();
        (token, again, host, listener)
    });
    // The host's loss reaches the service a moment after the hang-up.
    let tabs = tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            if let Ok(tabs) = agent.list_tabs().await
                && app.is_finished()
            {
                return tabs;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("the workspace was handed again");
    assert!(tabs.is_empty());
    let (second, again, _host, _listener) = app.await.unwrap();
    assert_eq!(again, store, "the same store");
    assert_ne!(second, first, "a fresh host token");
    let stale = Host::connect(&env.socket, &first, "webkit", &["open"])
        .await
        .err()
        .expect("the first host token is refused");
    assert_eq!(
        stale.code(),
        Some(ErrorCode::Unauthorized),
        "the first host token is gone: {stale}"
    );
}

/// Ending a workspace tells the running app to delete its store, whether a
/// host of it is attached or not: only that request deletes a store, since
/// a closed host connection may be a host the service dropped and hands
/// the workspace to again.
#[tokio::test]
async fn ending_a_workspace_tells_the_app_to_forget_its_store() {
    for attached in [true, false] {
        ending_tells_the_app_to_forget(attached).await;
    }
}

async fn ending_tells_the_app_to_forget(attached: bool) {
    let env = start().await;
    env.service
        .set_webkit_host(env.dir.path().join("no-app"), env.socket.clone(), None);
    env.service.set_end_grace(Duration::ZERO);
    let listener = Listener::bind(env.instance()).unwrap();
    let mut owner = env.owner().await;
    let create = tokio::spawn(async move {
        owner
            .create_workspace_on(WorkspaceOptions::new(WorkspaceEngine::Webkit))
            .await
    });
    let (token, store) = take_host_and_store(&listener).await;
    let host = Host::connect(&env.socket, &token, "webkit", &["open"])
        .await
        .unwrap();
    let grant = create.await.unwrap().unwrap();
    let _host = if attached {
        Some(host)
    } else {
        drop(host);
        tokio::time::sleep(Duration::from_millis(200)).await;
        None
    };

    env.owner()
        .await
        .browser()
        .end_session(&grant.workspace)
        .await
        .unwrap();
    let line = tokio::time::timeout(Duration::from_secs(5), take_request(&listener))
        .await
        .expect("the app was told");
    assert_eq!(line, format!("forget {store}"));
}

/// A call that started a second handoff hangs up mid-handoff, and the
/// workspace ends: `forget` still waits for that handoff (here, its attach
/// deadline), so it never reaches an app that is still opening the store.
#[tokio::test]
async fn forget_waits_for_a_handoff_whose_call_hung_up() {
    let env = start().await;
    env.service
        .set_webkit_host(env.dir.path().join("no-app"), env.socket.clone(), None);
    env.service.set_end_grace(Duration::ZERO);
    let listener = Listener::bind(env.instance()).unwrap();
    let mut owner = env.owner().await;
    let create = tokio::spawn(async move {
        owner
            .create_workspace_on(WorkspaceOptions::new(WorkspaceEngine::Webkit))
            .await
    });
    let (token, store) = take_host_and_store(&listener).await;
    let host = Host::connect(&env.socket, &token, "webkit", &["open"])
        .await
        .unwrap();
    let grant = create.await.unwrap().unwrap();
    drop(host);
    tokio::time::sleep(Duration::from_millis(200)).await;
    let attach = Duration::from_millis(800);
    env.service
        .set_webkit_host_timing(Duration::from_secs(5), attach);

    let agent_token = grant.token.clone();
    let socket = env.socket.clone();
    let call = tokio::spawn(async move {
        let mut agent = Client::connect(&socket, &agent_token).await.unwrap();
        agent.list_tabs().await
    });
    // The app takes the second handoff but never attaches.
    take_host_and_store(&listener).await;
    let handed = std::time::Instant::now();
    call.abort();
    let _ = call.await;

    env.owner()
        .await
        .browser()
        .end_session(&grant.workspace)
        .await
        .unwrap();
    let line = tokio::time::timeout(Duration::from_secs(5), take_request(&listener))
        .await
        .expect("the app was told");
    assert_eq!(line, format!("forget {store}"));
    assert!(
        handed.elapsed() >= attach - Duration::from_millis(100),
        "forget came {:?} after the handoff, before its attach deadline",
        handed.elapsed()
    );
}

#[tokio::test]
async fn with_no_app_running_the_service_starts_one_windowless() {
    let env = start().await;
    let marker = env.dir.path().join("started");
    let app = write_app(env.dir.path(), &marker);
    env.service
        .set_webkit_host(app, env.socket.clone(), Some(env.dir.path().join("state")));
    // The started "app" only leaves a marker; the test then listens as it.
    let instance = env.instance();
    let socket = env.socket.clone();
    let listening = tokio::spawn(async move {
        while !marker.exists() {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        let started = std::fs::read_to_string(&marker).unwrap();
        let host = fake_app(Listener::bind(&instance).unwrap(), socket)
            .await
            .unwrap();
        (started, host)
    });

    let grant = env
        .owner()
        .await
        .create_workspace_on(WorkspaceOptions::new(WorkspaceEngine::Webkit))
        .await
        .unwrap();
    let (started, _host) = listening.await.unwrap();
    let mut lines = started.lines();
    assert_eq!(lines.next(), Some("--engine-host"), "{started}");
    assert_eq!(
        lines.next(),
        Some(env.socket.to_str().unwrap()),
        "the app finds this service"
    );
    assert_eq!(lines.next(), Some(""), "no token in its environment");
    Client::connect(&env.socket, &grant.token).await.unwrap();
}

#[tokio::test]
async fn an_app_that_never_attaches_leaves_no_workspace() {
    let env = start().await;
    env.service
        .set_webkit_host(env.dir.path().join("no-app"), env.socket.clone(), None);
    env.service
        .set_webkit_host_timing(Duration::from_millis(200), Duration::from_millis(300));
    let listener = Listener::bind(env.instance()).unwrap();
    let token = tokio::spawn(async move {
        let (token, store) = take_host_and_store(&listener).await;
        (token, store, listener)
    });

    let refused = env
        .owner()
        .await
        .create_workspace_on(WorkspaceOptions::new(WorkspaceEngine::Webkit))
        .await
        .unwrap_err();
    assert_eq!(refused.code(), Some(ErrorCode::Timeout), "{refused}");
    let (host_token, store, listener) = token.await.unwrap();
    // An app the handoff reached may have opened the store: it goes too.
    let forget = tokio::time::timeout(Duration::from_secs(5), take_request(&listener))
        .await
        .expect("the app was told to forget the store");
    assert_eq!(forget, format!("forget {store}"));
    // The handed token no longer names a workspace.
    let attach = Host::connect(&env.socket, &host_token, "webkit", &["open"]).await;
    assert!(
        attach.is_err(),
        "the refused workspace's host token is gone"
    );
    assert!(
        env.owner()
            .await
            .browser()
            .list_sessions()
            .await
            .unwrap()
            .is_empty()
    );
}

#[tokio::test]
async fn a_creator_that_hangs_up_before_the_app_attaches_leaves_no_workspace() {
    let env = start().await;
    env.service
        .set_webkit_host(env.dir.path().join("no-app"), env.socket.clone(), None);
    env.service
        .set_webkit_host_timing(Duration::from_millis(200), Duration::from_secs(2));
    let listener = Listener::bind(env.instance()).unwrap();
    let mut owner = env.owner().await;
    let create = tokio::spawn(async move {
        owner
            .create_workspace_on(WorkspaceOptions::new(WorkspaceEngine::Webkit))
            .await
    });
    let (host_token, store) = take_host_and_store(&listener).await;
    // The creator hangs up while the service waits for the app to attach.
    create.abort();
    let _ = create.await;

    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            let attach = Host::connect(&env.socket, &host_token, "webkit", &["open"]).await;
            if attach.is_err()
                && env
                    .owner()
                    .await
                    .browser()
                    .list_sessions()
                    .await
                    .unwrap()
                    .is_empty()
            {
                return;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    })
    .await
    .expect("the workspace went with its creator, long before the attach deadline");
    // Its store goes once the handoff, which outlives the creator, ends.
    let forget = tokio::time::timeout(Duration::from_secs(5), take_request(&listener))
        .await
        .expect("the app was told to forget the store");
    assert_eq!(forget, format!("forget {store}"));
}

#[tokio::test]
async fn an_app_that_cannot_start_is_an_engine_error() {
    let env = start().await;
    env.service
        .set_webkit_host(env.dir.path().join("no-app"), env.socket.clone(), None);
    let mut owner = env.owner().await;
    let result = if cfg!(target_os = "macos") {
        owner.create_workspace().await
    } else {
        owner
            .create_workspace_on(WorkspaceOptions::new(WorkspaceEngine::Webkit))
            .await
    };
    let refused = result.unwrap_err();
    assert_eq!(refused.code(), Some(ErrorCode::Engine), "{refused}");
    let detail = refused.to_string();
    assert!(
        detail.contains("could not start") && detail.contains("no-app"),
        "{detail}"
    );
    assert!(detail.contains(r#"engine: "chromium""#), "{detail}");
    assert!(owner.browser().list_sessions().await.unwrap().is_empty());
    assert!(
        !owner
            .create_workspace_on(WorkspaceOptions::new(WorkspaceEngine::Chromium))
            .await
            .unwrap()
            .host_token
            .is_empty()
    );
}

#[tokio::test]
async fn a_service_that_reaches_no_app_refuses_webkit() {
    let env = start().await;
    let refused = env
        .owner()
        .await
        .create_workspace_on(WorkspaceOptions::new(WorkspaceEngine::Webkit))
        .await
        .unwrap_err();
    assert_eq!(refused.code(), Some(ErrorCode::Unsupported), "{refused}");
    assert!(
        refused.to_string().contains("--engine chromium"),
        "{refused}"
    );
}

/// A stand-in app that records its arguments, its service socket and its
/// workspace token variable to `marker`, then exits.
fn write_app(dir: &Path, marker: &Path) -> PathBuf {
    let app = dir.join("clast-browser-shell");
    let script = format!(
        "#!/bin/sh\n{{ echo \"$1\"; echo \"$CLAST_BROWSER_SOCKET\"; echo \"$CLAST_BROWSER_TOKEN\"; }} > '{0}.tmp' && mv '{0}.tmp' '{0}'\n",
        marker.display()
    );
    std::fs::write(&app, script).unwrap();
    std::fs::set_permissions(&app, std::fs::Permissions::from_mode(0o755)).unwrap();
    app
}
