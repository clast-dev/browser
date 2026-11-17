//! Tabs never stay behind in the browser. A tab that fails to open is closed:
//! the client never got its id, so nothing else could close it (review
//! finding on 8a04322). A closed tab closes its page, not only its id.

use clast_browser_engine::{Context, Engine, EngineError};
use clast_browser_engine_chromium::{Chromium, LaunchOptions, default_cache_dir, ensure_chrome};

async fn launch() -> Chromium {
    let exe = tokio::task::spawn_blocking(|| ensure_chrome(&default_cache_dir()))
        .await
        .unwrap()
        .unwrap();
    let opts = LaunchOptions {
        no_sandbox: std::env::var_os("CLAST_BROWSER_NO_SANDBOX").is_some_and(|v| v == "1"),
        ..LaunchOptions::default()
    };
    Chromium::launch(&exe, &opts).await.unwrap()
}

#[tokio::test]
async fn a_failed_open_closes_its_target() {
    let chromium = launch().await;
    let context = chromium.create_context().await.unwrap();
    let before = chromium.page_count().await.unwrap();

    // Nothing listens on port 9 (discard) on loopback here.
    for _ in 0..3 {
        let err = context
            .open_tab(Some("http://127.0.0.1:9/"))
            .await
            .unwrap_err();
        assert!(matches!(err, EngineError::NavigationFailed(_)), "{err}");
    }
    // Closing is asynchronous inside Chromium; the count settles shortly.
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    let mut now = chromium.page_count().await.unwrap();
    while now != before && std::time::Instant::now() < deadline {
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        now = chromium.page_count().await.unwrap();
    }
    assert_eq!(now, before, "failed opens left pages behind");

    // A good open still adds exactly one.
    context.open_tab(None).await.unwrap();
    assert_eq!(chromium.page_count().await.unwrap(), before + 1);
}

#[tokio::test]
async fn closing_a_tab_closes_its_page() {
    let chromium = launch().await;
    let context = chromium.create_context().await.unwrap();
    let before = chromium.page_count().await.unwrap();
    let tab = context.open_tab(None).await.unwrap();
    assert_eq!(chromium.page_count().await.unwrap(), before + 1);

    context.close_tab(&tab).await.unwrap();
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    while chromium.page_count().await.unwrap() != before {
        assert!(
            std::time::Instant::now() < deadline,
            "closed tab left its page"
        );
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }
    assert!(context.list_tabs().await.unwrap().is_empty());
}
