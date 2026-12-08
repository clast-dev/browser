//! #201: inspecting elements in Chromium. The native WebKit fixtures run the
//! same check on macOS.

use clast_browser_engine::Engine;
use clast_browser_engine_chromium::{Chromium, LaunchOptions, default_cache_dir, ensure_chrome};

#[path = "../../../tests/support/inspect.rs"]
mod inspect;

#[tokio::test]
async fn an_inspected_element_reads_like_in_every_other_engine() {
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
    let fixture = concat!(env!("CARGO_MANIFEST_DIR"), "/../../fixtures/inspect.html");
    let path = std::fs::canonicalize(fixture).unwrap();
    inspect::assert_inspects(&context, &format!("file://{}", path.display())).await;
}
