//! The full-page capture limit. `native_fixtures` checks the pixels.

use clast_browser_engine::{Area, Context, Engine, EngineError};
use clast_browser_engine_webkit::WebKitEngine;
use objc2::MainThreadMarker;
use objc2_foundation::{NSPoint, NSRect, NSRunLoop, NSSize};
use tokio::runtime::Runtime;

use super::{eval, fixture_url, run_on_worker};

pub(super) fn an_oversized_page_is_refused(
    mtm: MainThreadMarker,
    runtime: &Runtime,
    run_loop: &NSRunLoop,
) {
    let engine = WebKitEngine::new(mtm);
    let (context, tab) = run_on_worker(runtime, run_loop, async move {
        let context = engine.create_context().await.unwrap();
        let tab = context.open_tab(None).await.unwrap();
        (std::sync::Arc::new(context), tab)
    });
    let view = context.view(mtm, &tab).unwrap();
    view.setFrame(NSRect::new(NSPoint::ZERO, NSSize::new(480.0, 320.0)));
    let (shared, tab_id) = (context.clone(), tab.clone());
    run_on_worker(runtime, run_loop, async move {
        shared
            .navigate(&tab_id, &fixture_url("full-page.html"))
            .await
            .unwrap();
    });
    eval(
        run_loop,
        &view,
        "document.querySelector('div').style.height = '20000px'; ''",
    );
    let refused = run_on_worker(runtime, run_loop, async move {
        context.screenshot(&tab, &Area::FullPage).await
    });
    assert!(
        matches!(&refused, Err(EngineError::CannotCapture(why)) if why.contains("14400 pixels")),
        "{:?}",
        refused.map(|shot| shot.png.len())
    );
    println!("an_oversized_page_is_refused passed");
}
