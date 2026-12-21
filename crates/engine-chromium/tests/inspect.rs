//! #201: inspecting elements in Chromium. The native WebKit fixtures run the
//! same check on macOS.

use clast_browser_engine::Engine;
use clast_browser_engine_chromium::{Chromium, LaunchOptions, default_cache_dir, ensure_chrome};

#[path = "../../../tests/support/file_url.rs"]
mod file_url;
#[path = "../../../tests/support/inspect.rs"]
mod inspect;
use file_url::file_url;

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
    inspect::assert_inspects(&context, &file_url(fixture)).await;
}
