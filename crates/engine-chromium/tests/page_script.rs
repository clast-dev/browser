use std::time::Duration;

use clast_browser_engine::{Context, Engine, EngineError};
use clast_browser_engine_chromium::{
    Chromium, ChromiumContext, LaunchOptions, default_cache_dir, ensure_chrome,
};

async fn context() -> (Chromium, ChromiumContext) {
    let chrome = tokio::task::spawn_blocking(|| ensure_chrome(&default_cache_dir()))
        .await
        .unwrap()
        .unwrap();
    let chromium = Chromium::launch(&chrome, &LaunchOptions::default())
        .await
        .unwrap();
    let context = chromium.create_context().await.unwrap();
    (chromium, context)
}

#[tokio::test]
async fn page_script_recovers_after_sync_async_and_idle_timeouts() {
    let (_chromium, context) = context().await;
    let tab = context.open_tab(None).await.unwrap();
    let other = context.open_tab(None).await.unwrap();
    for source in [
        "for (;;) {}",
        "(async () => { await new Promise(resolve => setTimeout(resolve, 10)); for (;;) {} })()",
        "new Promise(() => {})",
    ] {
        let run = context.run_page_script(&tab, source);
        let error = tokio::time::timeout(Duration::from_secs(8), run)
            .await
            .unwrap()
            .unwrap_err();
        assert!(
            matches!(error, EngineError::Timeout(_)),
            "{source}: {error}"
        );
        assert_eq!(context.run_page_script(&tab, "1").await.unwrap().1, 1);
        context.navigate(&tab, "about:blank").await.unwrap();
        assert_eq!(context.run_page_script(&tab, "2").await.unwrap().1, 2);
        assert_eq!(context.run_page_script(&other, "3").await.unwrap().1, 3);
    }
}

#[tokio::test]
async fn page_script_bounds_replies_and_interrupts_on_navigation() {
    let (_chromium, context) = context().await;
    let tab = context.open_tab(None).await.unwrap();
    for source in [
        "'a'.repeat(1 << 20)",
        "Promise.resolve({deep: ['a'.repeat(1 << 20)]})",
    ] {
        let error = context
            .run_page_script(&tab, source)
            .await
            .unwrap_err()
            .to_string();
        assert!(error.contains("too large"), "{error}");
    }
    context
        .run_page_script(&tab, "JSON.stringify = () => 'a'.repeat(1 << 20); 1")
        .await
        .unwrap();
    let error = context
        .run_page_script(&tab, "42")
        .await
        .unwrap_err()
        .to_string();
    assert!(error.contains("too large"), "{error}");
    let run = context.run_page_script(&tab, "document.title = 'running'; new Promise(() => {})");
    let navigate = async {
        while context.tab_info(&tab).await.unwrap().title != "running" {
            tokio::task::yield_now().await;
        }
        context.navigate(&tab, "about:blank").await.unwrap();
    };
    let (result, ()) = tokio::time::timeout(Duration::from_secs(5), async {
        tokio::join!(run, navigate)
    })
    .await
    .unwrap();
    let error = result.unwrap_err();
    assert!(matches!(error, EngineError::Interrupted(_)), "{error}");
    assert_eq!(context.run_page_script(&tab, "4").await.unwrap().1, 4);
}
