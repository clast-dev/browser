//! #925: `status` and `stop` before any hello, and the service's own exit.
//! A client of another build may stop the service only while it holds no
//! session; the service exits by itself once it has had no session and no
//! client for a while.

use std::path::Path;
use std::time::Duration;

use clast_browser_engine_fake::FakeEngine;
use clast_browser_sdk::{Client, WorkspaceEngine, WorkspaceOptions};
use clast_browser_service::Service;
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

async fn ask(socket: &Path, message: Value) -> Value {
    let (read, mut write) = clast_browser_os::local::Stream::connect(socket)
        .await
        .unwrap()
        .into_split();
    write
        .write_all(format!("{message}\n").as_bytes())
        .await
        .unwrap();
    let mut line = String::new();
    BufReader::new(read).read_line(&mut line).await.unwrap();
    serde_json::from_str(&line).unwrap()
}

#[tokio::test]
async fn sessions_refuse_a_stop_and_only_the_owner_may_stop() {
    let dir = tempfile::tempdir().unwrap();
    let socket = dir.path().join("browser.sock");
    let listener = clast_browser_os::local::Listener::bind(&socket).unwrap();
    let (service, owner) = Service::new(FakeEngine, dir.path().join("files"));
    tokio::spawn(service.clone().serve(listener));

    let status = ask(&socket, json!({ "type": "status" })).await;
    assert_eq!(status["type"], "status", "{status}");
    assert_eq!(status["sessions"], json!([]));
    assert!(status["protocol_min"].as_u64() <= status["protocol_max"].as_u64());

    let stranger = ask(&socket, json!({ "type": "stop", "token": "nope" })).await;
    assert_eq!(stranger["error"]["code"], "unauthorized", "{stranger}");

    let grant = Client::connect(&socket, &owner)
        .await
        .unwrap()
        .create_workspace()
        .await
        .unwrap();
    let status = ask(&socket, json!({ "type": "status" })).await;
    assert_eq!(status["sessions"], json!([grant.workspace]));
    let busy = ask(&socket, json!({ "type": "stop", "token": owner })).await;
    assert_eq!(busy["error"]["code"], "service_busy", "{busy}");
    assert!(
        busy["error"]["message"]
            .as_str()
            .unwrap()
            .contains(&grant.workspace)
    );
    let stopped = tokio::time::timeout(Duration::from_millis(200), service.stop_requested());
    assert!(stopped.await.is_err(), "a refused stop stops nothing");
}

/// The shell restarts the service under its own hosted workspace: that one
/// workspace is spared by its host token, any other session still keeps
/// the service, and no other token spares anything.
#[tokio::test]
async fn a_stop_spares_only_the_callers_own_hosted_workspace() {
    let dir = tempfile::tempdir().unwrap();
    let socket = dir.path().join("browser.sock");
    let listener = clast_browser_os::local::Listener::bind(&socket).unwrap();
    let (service, owner) = Service::new(FakeEngine, dir.path().join("files"));
    tokio::spawn(service.clone().serve(listener));
    let mut admin = Client::connect(&socket, &owner).await.unwrap();
    let shell = admin
        .create_workspace_on(WorkspaceOptions::new(WorkspaceEngine::Hosted))
        .await
        .unwrap();
    let stop = |spare: &str| json!({ "type": "stop", "token": owner, "spare": spare });

    let agent = admin.create_workspace().await.unwrap();
    for token in [
        shell.token.as_str(),
        &agent.host_token,
        &agent.token,
        "nope",
    ] {
        let refused = ask(&socket, stop(token)).await;
        assert_eq!(refused["error"]["code"], "forbidden", "{token}: {refused}");
    }
    let busy = ask(&socket, stop(&shell.host_token)).await;
    assert_eq!(busy["error"]["code"], "service_busy", "{busy}");
    let message = busy["error"]["message"].as_str().unwrap();
    assert!(message.contains(&agent.workspace), "{message}");
    assert!(!message.contains(&shell.workspace), "{message}");
    let stopped = tokio::time::timeout(Duration::from_millis(200), service.stop_requested());
    assert!(stopped.await.is_err(), "a refused stop stops nothing");

    // With the shell's workspace the only session, the shell may stop it.
    let dir = tempfile::tempdir().unwrap();
    let socket = dir.path().join("browser.sock");
    let listener = clast_browser_os::local::Listener::bind(&socket).unwrap();
    let (service, owner) = Service::new(FakeEngine, dir.path().join("files"));
    tokio::spawn(service.clone().serve(listener));
    let mut admin = Client::connect(&socket, &owner).await.unwrap();
    let shell = admin
        .create_workspace_on(WorkspaceOptions::new(WorkspaceEngine::Hosted))
        .await
        .unwrap();
    let plain = ask(&socket, json!({ "type": "stop", "token": owner })).await;
    assert_eq!(plain["error"]["code"], "service_busy", "{plain}");
    let message = json!({ "type": "stop", "token": owner, "spare": shell.host_token });

    // An agent that joined the shell's window keeps it, by name, until the
    // person revokes its grant.
    let _events = Client::connect(&socket, &shell.host_token)
        .await
        .unwrap()
        .subscribe()
        .await
        .unwrap();
    let mut host = Client::connect(&socket, &shell.host_token).await.unwrap();
    host.browser()
        .set_joinable(Some("Clast Browser"))
        .await
        .unwrap();
    let joined = Client::pair(&socket)
        .await
        .unwrap()
        .request_join(&shell.workspace, "Claude Code")
        .await
        .unwrap();
    let busy = ask(&socket, message.clone()).await;
    assert_eq!(busy["error"]["code"], "service_busy", "{busy}");
    let text = busy["error"]["message"].as_str().unwrap();
    assert!(
        text.contains(&format!("Claude Code ({})", joined.grant)),
        "{text}"
    );
    assert!(!text.contains(&shell.workspace), "{text}");
    host.browser()
        .revoke_grant(None, &joined.grant)
        .await
        .unwrap();

    let stopping = ask(&socket, message).await;
    assert_eq!(stopping, json!({ "type": "stopping" }));
    tokio::time::timeout(Duration::from_secs(1), service.stop_requested())
        .await
        .expect("the stop was signalled");
}

/// `Endpoint::stop_service` as the shell calls it: refused with the agents'
/// session named while one exists, and once only the app's own hosted
/// workspace is left, the service stops and the call returns once its
/// socket is gone.
#[tokio::test]
async fn an_app_stops_the_service_under_its_own_workspace() {
    let dir = tempfile::tempdir().unwrap();
    let socket = dir.path().join("browser.sock");
    let listener = clast_browser_os::local::Listener::bind(&socket).unwrap();
    let (service, owner) = Service::new(FakeEngine, dir.path().join("files"));
    std::fs::write(dir.path().join("owner-token"), &owner).unwrap();
    let serving = tokio::spawn(service.clone().serve(listener));
    let mut admin = Client::connect(&socket, &owner).await.unwrap();
    let shell = admin
        .create_workspace_on(WorkspaceOptions::new(WorkspaceEngine::Hosted))
        .await
        .unwrap();
    let agent = admin.create_workspace().await.unwrap();
    let endpoint = clast_browser_sdk::Endpoint {
        socket: socket.clone(),
        token: None,
        host_token: Some(shell.host_token.clone()),
        state_dir: Some(dir.path().to_owned()),
    };

    let busy = endpoint.stop_service().await.unwrap_err();
    assert_eq!(busy.code(), Some(clast_browser_sdk::ErrorCode::ServiceBusy));
    assert!(busy.to_string().contains(&agent.workspace), "{busy}");
    assert!(!busy.to_string().contains(&shell.workspace), "{busy}");
    serving.abort();

    // With only the app's workspace left, the service stops; the daemon
    // then exits, which the test plays by no longer serving.
    let dir = tempfile::tempdir().unwrap();
    let socket = dir.path().join("browser.sock");
    let listener = clast_browser_os::local::Listener::bind(&socket).unwrap();
    let (service, owner) = Service::new(FakeEngine, dir.path().join("files"));
    std::fs::write(dir.path().join("owner-token"), &owner).unwrap();
    let serving = tokio::spawn(service.clone().serve(listener));
    let shell = Client::connect(&socket, &owner)
        .await
        .unwrap()
        .create_workspace_on(WorkspaceOptions::new(WorkspaceEngine::Hosted))
        .await
        .unwrap();
    tokio::spawn(async move {
        service.stop_requested().await;
        serving.abort();
    });
    let endpoint = clast_browser_sdk::Endpoint {
        socket: socket.clone(),
        token: None,
        host_token: Some(shell.host_token),
        state_dir: Some(dir.path().to_owned()),
    };
    tokio::time::timeout(Duration::from_secs(5), endpoint.stop_service())
        .await
        .expect("returns once the service is gone")
        .unwrap();
    assert!(
        clast_browser_os::local::Stream::connect(&socket)
            .await
            .is_err()
    );
}

#[tokio::test]
async fn an_unused_service_stops_when_asked_or_after_its_idle_time() {
    let dir = tempfile::tempdir().unwrap();
    let socket = dir.path().join("browser.sock");
    let listener = clast_browser_os::local::Listener::bind(&socket).unwrap();
    let (service, owner) = Service::new(FakeEngine, dir.path().join("files"));
    tokio::spawn(service.clone().serve(listener));

    let stopping = ask(&socket, json!({ "type": "stop", "token": owner })).await;
    assert_eq!(stopping, json!({ "type": "stopping" }));
    tokio::time::timeout(Duration::from_secs(1), service.stop_requested())
        .await
        .expect("the stop was signalled");

    // A connected client keeps it; after the client leaves it exits.
    let client = Client::connect(&socket, &owner).await.unwrap();
    let idle = Duration::from_millis(200);
    let exit = tokio::spawn(service.clone().exit_when_unused(idle));
    tokio::time::sleep(idle * 3).await;
    assert!(!exit.is_finished(), "an open connection keeps the service");
    drop(client);
    tokio::time::timeout(Duration::from_secs(10), exit)
        .await
        .expect("exits once unused")
        .unwrap();
}

/// #1253: a client asks for the status and then connects. An exit in between
/// would fail the second connection.
#[tokio::test]
async fn a_service_stays_a_moment_after_it_told_its_status() {
    let dir = tempfile::tempdir().unwrap();
    let socket = dir.path().join("browser.sock");
    let listener = clast_browser_os::local::Listener::bind(&socket).unwrap();
    let (service, _) = Service::new(FakeEngine, dir.path().join("files"));
    tokio::spawn(service.clone().serve(listener));

    let before = std::time::Instant::now();
    let status = ask(&socket, json!({ "type": "status" })).await;
    assert_eq!(status["type"], "status", "{status}");
    service.exit_when_unused(Duration::from_millis(10)).await;
    assert!(before.elapsed() >= Duration::from_secs(2));
}
