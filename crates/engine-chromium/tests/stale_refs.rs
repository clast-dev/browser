//! A workflow resolves a step's selector again only after
//! `StaleBeforeInput`, so an input call answers that only while the page has
//! seen none of its input.

use clast_browser_engine::{Context, Engine, EngineError, PointFrame, Pointer};
use clast_browser_engine_chromium::{Chromium, LaunchOptions, default_cache_dir, ensure_chrome};

#[tokio::test]
async fn only_a_ref_refused_before_any_input_says_so() {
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
    // The pointer's move removes the button before the press.
    let page = "data:text/html,<button onmousemove='this.remove()'>Go</button>";
    let tab = ctx.open_tab(Some(page)).await.unwrap();
    let button = || async { ctx.locate(&tab, "button").await.unwrap().unwrap().r#ref };

    let moved = ctx.click(&tab, &button().await).await;
    assert!(matches!(moved, Err(EngineError::StaleRef(_))), "{moved:?}");

    ctx.navigate(&tab, page).await.unwrap();
    let r = button().await;
    ctx.navigate(&tab, page).await.unwrap();
    let enter = "Enter".parse().unwrap();
    let point = Pointer::Click([1.0, 1.0]);
    for (call, refused) in [
        ("click", ctx.click(&tab, &r).await),
        ("type", ctx.type_text(&tab, &r, "a").await),
        ("press", ctx.press(&tab, Some(&r), &enter).await),
        ("fill", ctx.fill(&tab, &r, "a").await.map(drop)),
        ("select", ctx.select_option(&tab, &r, "a").await.map(drop)),
        ("paste", ctx.paste(&tab, Some(&r), "a").await),
        (
            "pointer",
            ctx.pointer(&tab, &r, &point, PointFrame::default()).await,
        ),
    ] {
        assert!(
            matches!(refused, Err(EngineError::StaleBeforeInput(_))),
            "{call}: {refused:?}"
        );
    }
}
