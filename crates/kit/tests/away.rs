//! A watched tab whose browser is away for a while.
#![cfg(unix)]

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use clast_browser_kit::tab_control::sdk::DialogDriver;
use clast_browser_kit::tab_control::{Drive, DriveError};
use clast_browser_kit::watched_input::{BROWSER_AWAY, BROWSER_SILENT};
use clast_browser_sdk::{Endpoint, Tab};
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::UnixListener;

async fn service(listener: UnixListener, away: Arc<AtomicBool>) {
    while let Ok((stream, _)) = listener.accept().await {
        let away = away.clone();
        tokio::spawn(async move {
            let (read, mut write) = stream.into_split();
            let mut lines = BufReader::new(read).lines();
            while let Ok(Some(line)) = lines.next_line().await {
                let request: Value = serde_json::from_str(&line).unwrap();
                let reply = if request["type"] == "hello" {
                    json!({"type": "welcome", "role": {"kind": "owner"}})
                } else {
                    let result = match away.load(Ordering::SeqCst) {
                        true => json!({"err": {"code": "host_unavailable", "message": "no host"}}),
                        false => json!({"ok": {"kind": "watched_dialog",
                            "dialog": {"id": 1, "dialog": {"kind": "alert",
                                "message": {"origin": "", "nonce": "n", "text": "Hello"}}},
                            "driving": false}}),
                    };
                    json!({"type": "response", "id": request["id"], "result": result})
                };
                write
                    .write_all(format!("{reply}\n").as_bytes())
                    .await
                    .unwrap();
            }
        });
    }
}

#[tokio::test]
async fn a_browser_that_comes_back_shows_its_dialogs_again() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("owner-token"), "person").unwrap();
    let socket = dir.path().join("browser.sock");
    let away = Arc::new(AtomicBool::new(true));
    let listener = UnixListener::bind(&socket).unwrap();
    tokio::spawn(service(listener, away.clone()));
    let endpoint = Endpoint {
        socket,
        state_dir: Some(dir.path().to_owned()),
        token: None,
        host_token: None,
    };
    let mut driver = DialogDriver::new(endpoint, "w1".into(), Tab("t1".into()));
    let lost = driver.watched(true).await;
    assert!(
        matches!(&lost, Err(DriveError::Failed(message)) if message == BROWSER_AWAY),
        "{lost:?}"
    );
    assert!(driver.polls(), "it is asked again");
    driver.hang_up();
    // Said about what the person did, it stays when the browser is back.
    let refused = driver.take().await;
    assert!(
        matches!(&refused, Err(DriveError::Failed(message)) if message == BROWSER_SILENT),
        "{refused:?}"
    );
    driver.hang_up();

    away.store(false, Ordering::SeqCst);
    let back = driver.watched(true).await.unwrap().unwrap();
    assert_eq!(back.dialog.unwrap().id, 1);
}
