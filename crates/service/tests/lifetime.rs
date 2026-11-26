//! #925: `status` and `stop` before any hello, and the service's own exit.
//! A client of another build may stop the service only while it holds no
//! session; the service exits by itself once it has had no session and no
//! client for a while.

use std::path::Path;
use std::time::Duration;

use clast_browser_engine::fake::FakeEngine;
use clast_browser_sdk::Client;
use clast_browser_service::Service;
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

async fn ask(socket: &Path, message: Value) -> Value {
    let (read, mut write) = tokio::net::UnixStream::connect(socket)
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
    let listener = tokio::net::UnixListener::bind(&socket).unwrap();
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

#[tokio::test]
async fn an_unused_service_stops_when_asked_or_after_its_idle_time() {
    let dir = tempfile::tempdir().unwrap();
    let socket = dir.path().join("browser.sock");
    let listener = tokio::net::UnixListener::bind(&socket).unwrap();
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
    tokio::time::timeout(Duration::from_secs(2), exit)
        .await
        .expect("exits once unused")
        .unwrap();
}
