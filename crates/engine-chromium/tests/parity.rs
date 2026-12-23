//! #920: Chromium's snapshot of the parity fixtures. The native WebKit
//! fixtures run the same check on macOS.

use clast_browser_engine::{Context, Engine, EngineError, PointFrame, Pointer};
use clast_browser_engine_chromium::{Chromium, LaunchOptions, default_cache_dir, ensure_chrome};

#[path = "../../../tests/support/file_url.rs"]
mod file_url;
#[path = "../../../tests/support/parity.rs"]
mod parity;
use file_url::file_url;

fn fixture_url(name: &str) -> String {
    let fixtures = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../fixtures");
    file_url(fixtures.join(name))
}

/// The fixture, or a copy in `dir` whose frames are empty: the parity
/// expectations stop at the main frame, as WebKit does. `frame_refs.rs` checks
/// what Chromium shows of frames.
fn main_frame_url(dir: &std::path::Path, name: &str) -> String {
    let fixtures = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../fixtures");
    let page = std::fs::read_to_string(fixtures.join(name)).unwrap();
    if !page.contains(" srcdoc=") {
        return fixture_url(name);
    }
    let copy = dir.join(name);
    let parity = copy.parent().unwrap();
    std::fs::create_dir_all(parity).unwrap();
    std::fs::copy(fixtures.join("parity/hit.js"), parity.join("hit.js")).unwrap();
    std::fs::write(&copy, page.replace(" srcdoc=", " data-srcdoc=")).unwrap();
    file_url(copy)
}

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
    let dir = tempfile::tempdir().unwrap();
    let url_of = |name: &str| main_frame_url(dir.path(), name);
    parity::assert_parity("chromium", &context, url_of).await;

    let tab = context
        .open_tab(Some(&fixture_url("parity/draggable.html")))
        .await
        .unwrap();
    let snapshot = context.snapshot(&tab).await.unwrap().text;
    assert_eq!(context.snapshot(&tab).await.unwrap().text, snapshot);
    let reference = |prefix| {
        snapshot
            .lines()
            .find(|line| line.trim_start().starts_with(prefix))
            .and_then(|line| line.split_once("[ref="))
            .and_then(|(_, rest)| rest.strip_suffix(']'))
            .unwrap_or_else(|| panic!("no ref for {prefix:?} in\n{snapshot}"))
    };
    let outer = reference(r#"- group "Outer Inner Nested" [draggable]"#);
    let inner = reference(r#"- group "Inner" [draggable]"#);
    let nested = reference(r#"- button "Nested""#);
    assert_eq!(
        context.snapshot_root(&tab, outer).await.unwrap().text,
        format!(
            "- group \"Outer Inner Nested\" [draggable] [ref={outer}]\n  \
             - text \"Outer\"\n  - group \"Inner\" [draggable] [ref={inner}]\n  \
             - button \"Nested\" [ref={nested}]\n"
        )
    );

    let image = reference("- img [draggable]");
    context
        .pointer(
            &tab,
            image,
            &Pointer::Drag(vec![[2.0, 10.0], [17.0, 10.0]]),
            PointFrame::default(),
        )
        .await
        .unwrap();
    assert!(
        context
            .snapshot(&tab)
            .await
            .unwrap()
            .text
            .contains("Started image drag")
    );
    context.reload(&tab).await.unwrap();
    assert!(matches!(
        context.snapshot_root(&tab, image).await,
        Err(EngineError::StaleRef(_))
    ));

    for fill in [true, false] {
        let tab = context
            .open_tab(Some(&fixture_url("parity/password.html")))
            .await
            .unwrap();
        let snapshot = context.snapshot(&tab).await.unwrap().text;
        let reference = |name| {
            snapshot
                .lines()
                .find(|line| line.contains(name))
                .and_then(|line| line.split_once("[ref="))
                .and_then(|(_, rest)| rest.split_once(']'))
                .map(|(r, _)| r)
                .unwrap_or_else(|| panic!("no ref for {name:?} in\n{snapshot}"))
        };
        let field = reference(r#""Closed password""#);
        let secret = "closed-test-password";
        if fill {
            assert_eq!(context.fill(&tab, field, secret).await.unwrap(), "");
        } else {
            context.type_text(&tab, field, secret).await.unwrap();
        }
        context
            .click(&tab, reference(r#""Show closed password""#))
            .await
            .unwrap();
        let hidden = context.snapshot_root(&tab, field).await.unwrap().text;
        assert!(
            hidden.contains("[secret]") && !hidden.contains(secret),
            "{hidden}"
        );
        let shown = context
            .snapshot_with_revealed_passwords(&tab, Some(field))
            .await
            .unwrap()
            .text;
        assert!(shown.contains(secret), "{shown}");
        context.close_tab(&tab).await.unwrap();
    }
}
