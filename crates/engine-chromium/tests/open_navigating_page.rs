//! A page that goes to another site by script while it opens.

use clast_browser_engine::{Context, Engine};
use clast_browser_engine_chromium::{Chromium, LaunchOptions, default_cache_dir, ensure_chrome};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

/// The new site gets its own renderer, and Chromium refuses some calls while
/// it swaps them. The open must not fail, and close the tab, for that.
#[tokio::test]
async fn a_page_that_leaves_for_another_site_still_opens() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    tokio::spawn(async move {
        while let Ok((mut stream, _)) = listener.accept().await {
            tokio::spawn(async move {
                let mut head = [0; 4096];
                let n = stream.read(&mut head).await.unwrap_or(0);
                let head = String::from_utf8_lossy(&head[..n]);
                let path = head.split(' ').nth(1).unwrap_or("/");
                let body = match path.strip_prefix("/leave/") {
                    Some(ms) => format!(
                        "<script>setTimeout(()=>{{location='http://localhost:{port}/next'}},{ms})</script>"
                    ),
                    None => "<title>next</title>".into(),
                };
                let reply = format!(
                    "HTTP/1.1 200 OK\r\ncontent-type: text/html\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                    body.len()
                );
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
    let context = chromium.create_context().await.unwrap();
    let mut failed = Vec::new();
    for i in 0..100 {
        let url = format!("http://127.0.0.1:{port}/leave/{}", i % 10);
        match context.open_tab(Some(&url)).await {
            Ok(tab) => context.close_tab(&tab).await.unwrap(),
            Err(e) => failed.push((i, e.to_string())),
        }
    }
    assert!(failed.is_empty(), "{} failed: {failed:?}", failed.len());
}
