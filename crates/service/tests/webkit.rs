//! WebKit workspaces (#23): the service hands the host token to the Mac app
//! over the app's one-instance socket, starting the app when none answers.
//! A test listener stands in for the app here and attaches with the SDK's
//! host connection, as the app's views do.

use std::os::unix::fs::PermissionsExt as _;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use clast_browser_engine::fake::FakeEngine;
use clast_browser_sdk::host::{Host, HostCalls, HostSender};
use clast_browser_sdk::{Client, ErrorCode};
use clast_browser_service::Service;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::UnixListener;

struct Env {
    socket: PathBuf,
    service: Arc<Service<FakeEngine>>,
    owner: String,
    dir: tempfile::TempDir,
}

async fn start() -> Env {
    let dir = tempfile::tempdir().unwrap();
    let socket = dir.path().join("browser.sock");
    let listener = UnixListener::bind(&socket).unwrap();
    let (service, owner) = Service::new(FakeEngine, dir.path().join("files"));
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

/// Answers one `host <token>` request on `instance` with `ok`; the token.
async fn take_host_request(listener: &UnixListener) -> String {
    let (stream, _) = listener.accept().await.unwrap();
    let (read, mut write) = stream.into_split();
    let mut line = String::new();
    BufReader::new(read).read_line(&mut line).await.unwrap();
    write.write_all(b"ok\n").await.unwrap();
    line.strip_prefix("host ")
        .expect("a host request")
        .trim_end()
        .to_owned()
}

/// The app's side: takes the token, then attaches as the workspace's host.
fn fake_app(
    listener: UnixListener,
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
    let attached = fake_app(
        UnixListener::bind(env.instance()).unwrap(),
        env.socket.clone(),
    );

    let grant = env.owner().await.create_webkit_workspace().await.unwrap();
    assert_eq!(grant.host_token, "", "no client hosts this workspace");
    let _host = attached.await.unwrap();
    let mut agent = Client::connect(&env.socket, &grant.token).await.unwrap();
    assert!(agent.list_tabs().await.unwrap().is_empty());
}

#[tokio::test]
async fn a_joined_agent_gets_its_own_webkit_workspace_from_the_app() {
    let env = start().await;
    env.service
        .set_webkit_host(env.dir.path().join("no-app"), env.socket.clone(), None);
    // The person's window: a workspace whose host made it joinable.
    let window = env.owner().await.create_workspace().await.unwrap();
    let _requests = Client::connect(&env.socket, &window.host_token)
        .await
        .unwrap()
        .subscribe()
        .await
        .unwrap();
    let mut host = Client::connect(&env.socket, &window.host_token)
        .await
        .unwrap();
    host.set_joinable(Some("Clast Browser")).await.unwrap();
    let attached = fake_app(
        UnixListener::bind(env.instance()).unwrap(),
        env.socket.clone(),
    );

    let mut pairing = Client::pair(&env.socket).await.unwrap();
    let joined = pairing
        .request_join(&window.workspace, "agent")
        .await
        .unwrap();
    let _app = attached.await.unwrap();
    assert_ne!(joined.workspace, window.workspace);
    let agent = Client::connect(&env.socket, &joined.token).await.unwrap();
    let own = clast_browser_sdk::Role::Workspace {
        workspace: joined.workspace.clone(),
    };
    assert_eq!(
        agent.role(),
        &own,
        "the app hosts the agent's own workspace"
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
        fake_app(UnixListener::bind(&instance).unwrap(), socket)
            .await
            .unwrap();
        started
    });

    let grant = env.owner().await.create_webkit_workspace().await.unwrap();
    let started = listening.await.unwrap();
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
    let listener = UnixListener::bind(env.instance()).unwrap();
    let token = tokio::spawn(async move { take_host_request(&listener).await });

    let refused = env
        .owner()
        .await
        .create_webkit_workspace()
        .await
        .unwrap_err();
    assert_eq!(refused.code(), Some(ErrorCode::Timeout), "{refused}");
    let host_token = token.await.unwrap();
    // The handed token no longer names a workspace.
    let attach = Host::connect(&env.socket, &host_token, "webkit", &["open"]).await;
    assert!(
        attach.is_err(),
        "the refused workspace's host token is gone"
    );
    assert!(env.owner().await.list_sessions().await.unwrap().is_empty());
}

#[tokio::test]
async fn a_creator_that_hangs_up_before_the_app_attaches_leaves_no_workspace() {
    let env = start().await;
    env.service
        .set_webkit_host(env.dir.path().join("no-app"), env.socket.clone(), None);
    env.service
        .set_webkit_host_timing(Duration::from_millis(200), Duration::from_secs(60));
    let listener = UnixListener::bind(env.instance()).unwrap();
    let mut owner = env.owner().await;
    let create = tokio::spawn(async move { owner.create_webkit_workspace().await });
    let host_token = take_host_request(&listener).await;
    // The creator hangs up while the service waits for the app to attach.
    create.abort();
    let _ = create.await;

    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            let attach = Host::connect(&env.socket, &host_token, "webkit", &["open"]).await;
            if attach.is_err() && env.owner().await.list_sessions().await.unwrap().is_empty() {
                return;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    })
    .await
    .expect("the workspace went with its creator, long before the attach deadline");
}

#[tokio::test]
async fn an_app_that_cannot_start_is_an_engine_error() {
    let env = start().await;
    env.service
        .set_webkit_host(env.dir.path().join("no-app"), env.socket.clone(), None);
    let refused = env
        .owner()
        .await
        .create_webkit_workspace()
        .await
        .unwrap_err();
    assert_eq!(refused.code(), Some(ErrorCode::Engine), "{refused}");
}

#[tokio::test]
async fn a_service_that_reaches_no_app_refuses_webkit() {
    let env = start().await;
    let refused = env
        .owner()
        .await
        .create_webkit_workspace()
        .await
        .unwrap_err();
    assert_eq!(refused.code(), Some(ErrorCode::Unsupported), "{refused}");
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
