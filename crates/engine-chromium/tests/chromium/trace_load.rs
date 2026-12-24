//! A trace stopped right after a load of another site (#707).

use clast_browser_engine::{Context, Engine};
use clast_browser_engine_chromium::{Chromium, LaunchOptions, default_cache_dir, ensure_chrome};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

/// The other site gets a renderer of its own, which may not have joined the
/// trace yet. Its load is in the summary, or the summary says it is not.
#[tokio::test]
async fn a_trace_stopped_right_after_a_load_has_it_or_says_so() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    tokio::spawn(async move {
        while let Ok((mut stream, _)) = listener.accept().await {
            tokio::spawn(async move {
                let mut head = [0; 4096];
                let _ = stream.read(&mut head).await;
                let reply = "HTTP/1.1 200 OK\r\ncontent-type: text/html\r\ncontent-length: 11\r\nconnection: close\r\n\r\n<p>here</p>";
                let _ = stream.write_all(reply.as_bytes()).await;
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
    let dir = tempfile::tempdir().unwrap();
    let out = dir.path().join("trace.json");
    for _ in 0..5 {
        let context = chromium.create_context().await.unwrap();
        let first = format!("http://127.0.0.1:{port}/");
        let tab = context.open_tab(Some(&first)).await.unwrap();
        context.trace_start(&tab).await.unwrap();
        let other = format!("http://localhost:{port}/");
        context.navigate(&tab, &other).await.unwrap();
        let summary = context.trace_stop(&tab, &out).await.unwrap();
        assert_eq!(
            summary.load.load_ms.is_none(),
            summary.incomplete,
            "{summary:?}"
        );
    }
}
