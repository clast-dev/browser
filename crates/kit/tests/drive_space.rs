//! Space in a watched tab, against a service from before the key.
#![cfg(unix)]

use std::sync::{Arc, Mutex};

use clast_browser_kit::tab_control::sdk::DialogDriver;
use clast_browser_kit::tab_control::{Drive, Sent};
use clast_browser_sdk::{DriveInput, Endpoint, Tab};
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::UnixListener;

/// Answers each request, and refuses the key `Space` as that service does.
async fn old_service(listener: UnixListener, inputs: Arc<Mutex<Vec<Value>>>) {
    let (stream, _) = listener.accept().await.unwrap();
    let (read, mut write) = stream.into_split();
    let mut lines = BufReader::new(read).lines();
    while let Some(line) = lines.next_line().await.unwrap() {
        let request: Value = serde_json::from_str(&line).unwrap();
        let reply = if request["type"] == "hello" {
            json!({"type": "welcome", "role": {"kind": "owner"}})
        } else {
            let input = &request["op"]["input"];
            inputs.lock().unwrap().push(input.clone());
            let space = input["key"]
                .as_str()
                .is_some_and(|key| key.ends_with("Space"));
            let result = match space {
                true => json!({"err": {"code": "bad_request", "message": "a drive key is one of"}}),
                false => json!({"ok": {"kind": "done"}}),
            };
            json!({"type": "response", "id": request["id"], "result": result})
        };
        write
            .write_all(format!("{reply}\n").as_bytes())
            .await
            .unwrap();
    }
}

#[tokio::test]
async fn a_service_that_does_not_know_space_types_it_and_keeps_the_tab() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("owner-token"), "person").unwrap();
    let socket = dir.path().join("browser.sock");
    let inputs = Arc::new(Mutex::new(Vec::new()));
    let listener = UnixListener::bind(&socket).unwrap();
    tokio::spawn(old_service(listener, inputs.clone()));
    let endpoint = Endpoint {
        socket,
        state_dir: Some(dir.path().to_owned()),
        token: None,
        host_token: None,
    };
    let mut driver = DialogDriver::new(endpoint, "w1".into(), Tab("t1".into()));
    driver.take().await.unwrap();
    inputs.lock().unwrap().clear();
    for key in ["Space", "Shift+Space", "Enter"] {
        let sent = driver.send(DriveInput::Key { key: key.into() }).await;
        assert!(matches!(sent, Ok(Sent::Done)), "{key}");
    }
    let key = |key: &str| json!({"kind": "key", "key": key});
    let text = json!({"kind": "text", "text": " "});
    assert_eq!(
        *inputs.lock().unwrap(),
        [
            key("Space"),
            text.clone(),
            key("Shift+Space"),
            text,
            key("Enter")
        ]
    );
    assert!(driver.driving());
}
