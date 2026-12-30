//! A watched tab whose browser is away for a while.
#![cfg(unix)]

use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use clast_browser_kit::tab_control::sdk::DialogDriver;
use clast_browser_kit::tab_control::{Drive, DriveError, State, Step, Update};
use clast_browser_kit::watched_input::{BROWSER_AWAY, BROWSER_SILENT, INPUT_TIMED_OUT};
use clast_browser_sdk::{DriveInput, Endpoint, Tab};
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::UnixListener;

/// Refuses every request with `code` while `away`.
async fn service(listener: UnixListener, away: Arc<AtomicBool>, code: &'static str) {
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
                        true => json!({"err": {"code": code, "message": "no answer"}}),
                        false if request["op"]["op"] == "drive" => json!({"ok": {"kind": "done"}}),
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

/// The driver of a tab whose [`service`] keeps its files in `dir`.
fn watched_tab(dir: &Path, away: &Arc<AtomicBool>, code: &'static str) -> DialogDriver {
    std::fs::write(dir.join("owner-token"), "person").unwrap();
    let socket = dir.join("browser.sock");
    let listener = UnixListener::bind(&socket).unwrap();
    tokio::spawn(service(listener, away.clone(), code));
    let endpoint = Endpoint {
        socket,
        state_dir: Some(dir.to_owned()),
        token: None,
        host_token: None,
    };
    DialogDriver::new(endpoint, "w1".into(), Tab("t1".into()))
}

/// #1196: control ends then, so what the person reads is why, until they act.
#[tokio::test]
async fn an_input_that_timed_out_says_so_in_plain_words_until_the_person_acts() {
    let dir = tempfile::tempdir().unwrap();
    let away = Arc::new(AtomicBool::new(false));
    let mut driver = watched_tab(dir.path(), &away, "timeout");
    let mut state = State::default();
    driver.take().await.unwrap();
    state.apply(&Update::Driving);
    state.settle(Step::Asked, true);

    away.store(true, Ordering::SeqCst);
    let key = DriveInput::Key { key: "a".into() };
    let Err(DriveError::Failed(why)) = driver.send(key).await else {
        panic!("the input went through");
    };
    assert_eq!(why, INPUT_TIMED_OUT);
    state.apply(&Update::DriveFailed(why));
    state.settle(Step::Other, false);
    driver.hang_up();

    away.store(false, Ordering::SeqCst);
    let back = driver.watched(true).await.unwrap().unwrap();
    state.apply(&Update::Watched(back));
    state.settle(Step::Poll, false);
    assert_eq!(state.error.as_deref(), Some(INPUT_TIMED_OUT));
    driver.take().await.unwrap();
    state.apply(&Update::Driving);
    state.settle(Step::Asked, true);
    assert_eq!(state.error, None);
}

#[tokio::test]
async fn a_browser_that_comes_back_shows_its_dialogs_again() {
    let dir = tempfile::tempdir().unwrap();
    let away = Arc::new(AtomicBool::new(true));
    let mut driver = watched_tab(dir.path(), &away, "host_unavailable");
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
