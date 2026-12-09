// WebKit needs the process's main thread even when it opens no window.
#[cfg(target_os = "macos")]
#[path = "../../../tests/support/request_details_http.rs"]
mod request_fixture;

#[cfg(target_os = "macos")]
fn main() {
    use std::time::Duration;

    use clast_browser_engine::{Context, Engine};
    use clast_browser_engine_webkit::WebKitEngine;
    use objc2::MainThreadMarker;
    use objc2::rc::autoreleasepool;
    use objc2_app_kit::{NSApplication, NSApplicationActivationPolicy};
    use objc2_foundation::{NSDate, NSRunLoop};

    let mtm = MainThreadMarker::new().unwrap();
    let app = NSApplication::sharedApplication(mtm);
    app.setActivationPolicy(NSApplicationActivationPolicy::Prohibited);
    app.finishLaunching();
    let runtime = tokio::runtime::Runtime::new().unwrap();
    let engine = WebKitEngine::new(mtm);
    let requests = runtime.spawn(async move {
        tokio::time::timeout(Duration::from_secs(20), async {
            let context = engine.create_context().await.unwrap();
            let url = request_fixture::api().await;
            let tab = context.open_tab(Some(&url)).await.unwrap();
            while context.tab_info(&tab).await.unwrap().title != "Sent" {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
            let log = context.network(&tab).await.unwrap();
            let long = log
                .entries
                .iter()
                .find(|row| row.url.ends_with("/api/long"))
                .unwrap();
            let details = context.request_details(&tab, &long.id).await.unwrap();
            let body = details.steps[0].body.as_ref().unwrap();
            assert_eq!(body.size, Some(70_000));
            assert!(body.truncated);
            assert_eq!(body.bytes.as_deref().map(<[u8]>::len), Some(64 << 10));
            (context, tab)
        })
        .await
        .expect("unparented WebKit recorded the request")
    });
    let appkit = NSRunLoop::mainRunLoop();
    while !requests.is_finished() {
        autoreleasepool(|_| appkit.runUntilDate(&NSDate::dateWithTimeIntervalSinceNow(0.01)));
    }
    let (context, tab) = runtime.block_on(requests).unwrap();
    assert!(context.view(mtm, &tab).unwrap().window().is_none());
    println!("an_unparented_view_caps_large_outgoing_request_bodies passed");
}

#[cfg(not(target_os = "macos"))]
fn main() {}
