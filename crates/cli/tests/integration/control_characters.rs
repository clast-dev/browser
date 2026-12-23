//! #221: page text cannot drive the terminal the CLI prints to. A fixed
//! service answers, since the fake engine records no requests.

use std::path::Path;

use clast_browser_sdk::Client;
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

/// Clears the screen and moves the cursor home.
const CLEAR: &str = "\u{1b}[2J\u{1b}[H";

/// Answers every connection on `socket` from `reply`, by the op's name.
fn serve(socket: &Path, reply: fn(&str) -> Value) {
    let listener = clast_browser_os::local::Listener::bind(socket).unwrap();
    tokio::spawn(async move {
        while let Ok((stream, _)) = listener.accept().await {
            tokio::spawn(async move {
                let (read, mut write) = stream.into_split();
                let mut lines = BufReader::new(read).lines();
                while let Ok(Some(line)) = lines.next_line().await {
                    let message: Value = serde_json::from_str(&line).unwrap();
                    let answer = match message["op"]["op"].as_str() {
                        None => json!({"type": "welcome", "role": {"kind": "owner"}}),
                        Some(op) => {
                            json!({"type": "response", "id": message["id"], "result": reply(op)})
                        }
                    };
                    let _ = write.write_all(format!("{answer}\n").as_bytes()).await;
                }
            });
        }
    });
}

/// Runs the CLI against the service in `state`: exit code, stdout, stderr.
async fn run(state: &Path, args: &[&str]) -> (i32, String, String) {
    let out = tokio::process::Command::new(env!("CARGO_BIN_EXE_clast-browser"))
        .args(args)
        .env_clear()
        .env("CLAST_BROWSER_SOCKET", state.join("browser.sock"))
        .env("CLAST_BROWSER_STATE_DIR", state)
        .env("CLAST_BROWSER_AUTOSTART", "off")
        .env("CLAST_BROWSER_TOKEN", "token")
        .output()
        .await
        .unwrap();
    (
        out.status.code().unwrap(),
        String::from_utf8(out.stdout).unwrap(),
        String::from_utf8(out.stderr).unwrap(),
    )
}

#[tokio::test]
async fn a_request_body_and_an_error_show_their_control_characters() {
    let state = tempfile::tempdir().unwrap();
    serve(&state.path().join("browser.sock"), |op| match op {
        "request_details" => json!({"ok": {
            "kind": "request_details",
            "id": "r1",
            "origin": "https://example.test",
            "nonce": "n1",
            "resource_type": "fetch",
            "timing": {},
            "steps": [{
                "method": "POST",
                "url": "https://example.test/api",
                "path": "/api",
                "request_headers": [],
                "body": {"text": format!("one\ttwo\n{CLEAR}three")},
            }],
        }}),
        "navigate" => json!({"err": {"code": "navigation_failed", "message": CLEAR}}),
        _ => json!({"ok": {"kind": "done"}}),
    });

    let (code, out, err) = run(state.path(), &["request", "t1", "r1"]).await;
    assert_eq!(code, 0, "{err}");
    assert!(!out.contains('\u{1b}'), "{out:?}");
    assert!(out.contains("<<<untrusted-page-content nonce=n1"), "{out}");
    assert!(out.contains("one\ttwo\n"), "{out:?}");
    assert!(out.contains(r"\u{1b}[2J\u{1b}[Hthree"), "{out}");

    let (code, _, err) = run(state.path(), &["navigate", "t1", "https://example.test"]).await;
    assert_eq!(code, 1, "{err}");
    assert!(!err.contains('\u{1b}'), "{err:?}");
    assert!(err.contains(r"\u{1b}[2J"), "{err}");
}

#[tokio::test]
async fn json_output_keeps_its_bytes() {
    let state = tempfile::tempdir().unwrap();
    let socket = state.path().join("browser.sock");
    // JSON leaves delete and the one-character CSI unescaped.
    serve(&socket, |_| {
        json!({"ok": {"kind": "journal_show", "events": [{
            "id": "e1",
            "at": 1,
            "session": "w1",
            "op": "fill",
            "value": format!("\u{7f}\u{9b}2J{CLEAR}"),
            "outcome": "done",
            "duration_ms": 2,
        }]}})
    });
    std::fs::write(state.path().join("owner-token"), "token").unwrap();
    let mut owner = Client::connect(&socket, "token").await.unwrap();
    let (events, _) = owner.automation().journal_show("w1", None).await.unwrap();

    let (code, out, err) = run(state.path(), &["journal", "show", "w1", "--json"]).await;
    assert_eq!(code, 0, "{err}");
    let event = serde_json::to_string(&events[0]).unwrap();
    assert!(event.contains('\u{9b}'), "{event:?}");
    assert_eq!(out, format!("[{event}\n]\n"));

    let (code, out, err) = run(state.path(), &["journal", "show", "w1"]).await;
    assert_eq!(code, 0, "{err}");
    assert!(out.contains(r"\u{7f}\u{9b}2J\u{1b}[2J"), "{out:?}");
}

#[tokio::test]
async fn site_brief_prints_marked_text_and_saves_json() {
    let state = tempfile::tempdir().unwrap();
    serve(&state.path().join("browser.sock"), |op| {
        if op == "report_context" {
            return json!({"ok": {"kind": "done"}});
        }
        assert_eq!(op, "site_brief");
        json!({"ok": {
            "kind": "site_brief", "nonce": "n1", "untrusted": true,
            "origin": "https://shop.test:8443",
            "pages": ["/item/{id}"], "endpoints": [], "actions": [], "elements": [],
            "gaps": {"no_recorded_actions": 1}
        }})
    });
    let file = state.path().join("brief.json");
    let (code, out, err) = run(
        state.path(),
        &["site-brief", "t1", "--json", file.to_str().unwrap()],
    )
    .await;
    assert_eq!(code, 0, "{err}");
    assert_eq!(
        out.lines().next(),
        Some("<<<untrusted-page-content nonce=n1 origin=https://shop.test:8443>>>")
    );
    assert!(out.contains("Pages: /item/{id}"), "{out}");
    let saved = std::fs::read(file).unwrap();
    let value: serde_json::Value = serde_json::from_slice(&saved).unwrap();
    assert_eq!(value["origin"], "https://shop.test:8443");
    let json: clast_browser_sdk::SiteBrief = serde_json::from_slice(&saved).unwrap();
    assert_eq!(json.pages, ["/item/{id}"]);
    assert!(json.untrusted);
    assert_eq!(
        json.gaps[&clast_browser_sdk::BriefGap::NoRecordedActions],
        1
    );
}
