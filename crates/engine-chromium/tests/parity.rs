//! #920: Chromium's snapshot of the parity fixtures. The native WebKit
//! fixtures run the same check on macOS.

use clast_browser_engine::Engine;
use clast_browser_engine_chromium::{Chromium, LaunchOptions, default_cache_dir, ensure_chrome};

#[path = "../../../tests/support/parity.rs"]
mod parity;

#[tokio::test]
async fn snapshots_read_and_act_like_every_other_engine() {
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
    parity::assert_parity("chromium", &context, |name| {
        let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../fixtures")
            .join(name)
            .canonicalize()
            .expect("find parity fixture");
        format!("file://{}", path.display())
    })
    .await;
}
