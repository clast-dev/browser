//! A lone UTF-16 surrogate in page text reaches the snapshot as U+FFFD.
//! Chromium escapes it as `\uD800` in its reply, which `serde_json`
//! refuses; the reply used to be dropped, so the snapshot hung until its
//! timeout.

use std::time::Duration;

use clast_browser_engine::{Context, Engine};
use clast_browser_engine_chromium::{Chromium, LaunchOptions, default_cache_dir, ensure_chrome};

#[tokio::test]
async fn a_lone_surrogate_in_page_text_does_not_hang_the_snapshot() {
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
    let page = "data:text/html,<button id=b>ok</button><script>b.textContent='x\\uD800y'</script>";
    let tab = context.open_tab(Some(page)).await.unwrap();

    let snap = tokio::time::timeout(Duration::from_secs(10), context.snapshot(&tab))
        .await
        .expect("snapshot hung")
        .unwrap();
    assert!(snap.text.contains("x\u{FFFD}y"), "{}", snap.text);
}
