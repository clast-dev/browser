//! A drag that a navigation stops releases the button in the new document
//! once its parse-time scripts have run (#328): sent on the commit, the
//! release could land before the first script added its listener.

use std::time::Duration;

use clast_browser_engine::{Context, Engine, EngineError, PointFrame, Pointer};
use clast_browser_engine_chromium::{Chromium, LaunchOptions, default_cache_dir, ensure_chrome};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

/// A pad that leaves for `/next` on the third pressed move.
const START: &str = "<!doctype html><title>Start</title>\
<div id=pad role=button aria-label=Pad style='width:300px;height:200px;background:#ddd'></div>\
<script>let moves = 0; pad.addEventListener('pointermove', (e) => {\
 if (e.buttons === 1 && ++moves === 3) location.href = '/next'; });</script>";

/// Sent 400 ms after the head of `/next`: the listener the release must reach.
const NEXT_REST: &str = "<script>addEventListener('mouseup', (e) => {\
 log.textContent = e.isTrusted ? 'up trusted' : 'up untrusted'; });</script>\
<p id=log>waiting</p>";
const NEXT_HEAD: &str = "<!doctype html><title>Next</title>";

#[tokio::test]
async fn the_release_reaches_a_listener_the_new_document_adds_after_its_commit() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    tokio::spawn(async move {
        while let Ok((mut stream, _)) = listener.accept().await {
            tokio::spawn(async move {
                let mut head = [0; 4096];
                let n = stream.read(&mut head).await.unwrap_or(0);
                let next = String::from_utf8_lossy(&head[..n]).starts_with("GET /next ");
                let (now, later) = if next {
                    (NEXT_HEAD, NEXT_REST)
                } else {
                    (START, "")
                };
                let reply = format!(
                    "HTTP/1.1 200 OK\r\ncontent-type: text/html\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{now}",
                    now.len() + later.len()
                );
                let _ = stream.write_all(reply.as_bytes()).await;
                if !later.is_empty() {
                    let _ = stream.flush().await;
                    tokio::time::sleep(Duration::from_millis(400)).await;
                    let _ = stream.write_all(later.as_bytes()).await;
                }
            });
        }
    });
    let exe = tokio::task::spawn_blocking(|| ensure_chrome(&default_cache_dir()))
        .await
        .unwrap()
        .unwrap();
    let opts = LaunchOptions {
        no_sandbox: std::env::var_os("CLAST_BROWSER_NO_SANDBOX").is_some_and(|v| v == "1"),
        ..LaunchOptions::default()
    };
    let chromium = Chromium::launch(&exe, &opts).await.unwrap();
    let ctx = chromium.create_context().await.unwrap();
    let tab = ctx
        .open_tab(Some(&format!("http://127.0.0.1:{port}/start")))
        .await
        .unwrap();
    let pad = ctx.locate(&tab, "#pad").await.unwrap().unwrap().r#ref;

    let path = (0..64)
        .map(|i| [if i % 2 == 0 { 0.05 } else { 0.95 }, 0.5])
        .collect();
    let frac = PointFrame {
        frac: true,
        ..PointFrame::default()
    };
    let err = ctx
        .pointer(&tab, &pad, &Pointer::Drag(path), frac)
        .await
        .expect_err("the navigation stopped the drag");
    assert!(matches!(err, EngineError::Interrupted(_)), "{err:?}");

    let mut log = String::new();
    for _ in 0..50 {
        let text = ctx.snapshot(&tab).await.unwrap().text;
        log = text
            .lines()
            .find_map(|l| l.trim_start().strip_prefix("- text "))
            .unwrap_or_default()
            .trim_matches('"')
            .to_owned();
        // Empty until the rest of the page arrives.
        if !matches!(log.as_str(), "" | "waiting") {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert_eq!(log, "up trusted");
}
