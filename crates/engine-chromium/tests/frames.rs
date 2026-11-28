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
