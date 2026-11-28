//! A tab's frame stream (#10), which the service starts while a person
//! drives the tab: a start dropped midway, as a cancelled watch drops it,
//! leaves the tab free for the next stream.

use std::time::{Duration, Instant};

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

/// The watch maps a click by the stream's size while driven and by
/// `viewport` at watch rate: on a page that scrolls, both must name the
/// same viewport, or a click lands elsewhere after the takeover. The page
/// asks for classic scrollbars, which the headless shell still hides.
#[tokio::test]
async fn a_streamed_frame_and_the_viewport_agree_on_a_scrolling_page() {
    let chromium = launch().await;
    let context = chromium.create_context().await.unwrap();
    let tall = "data:text/html,<style>::-webkit-scrollbar{width:15px;height:15px}</style>\
                <body style='height:5000px;width:5000px'>tall</body>";
    let tab = context.open_tab(Some(tall)).await.unwrap();
    let viewport = context.viewport(&tab).await.unwrap();
    let mut stream = context.frames(&tab).await.unwrap();
    let frame = tokio::time::timeout(Duration::from_secs(5), stream.wait_for(Option::is_some))
        .await
        .expect("a frame in time")
        .unwrap()
        .clone()
        .unwrap();
    assert_eq!(frame.css_size, viewport);
}

#[tokio::test]
async fn a_frame_stream_start_dropped_midway_leaves_the_tab_free() {
    let chromium = launch().await;
    let context = chromium.create_context().await.unwrap();
    let tab = context.open_tab(None).await.unwrap();
    // Dropped after each wait in turn, up to one that finishes.
    for micros in (0..3000).step_by(100) {
        let _ = tokio::time::timeout(Duration::from_micros(micros), context.frames(&tab)).await;
        // A stream that did start frees the tab once its task stops it.
        let deadline = Instant::now() + Duration::from_secs(3);
        loop {
            match context.frames(&tab).await {
                Ok(stream) => break drop(stream),
                Err(EngineError::Busy(_)) if Instant::now() < deadline => {
                    tokio::time::sleep(Duration::from_millis(20)).await;
                }
                Err(e) => panic!("a start dropped after {micros} µs kept the tab: {e}"),
            }
        }
    }
}
