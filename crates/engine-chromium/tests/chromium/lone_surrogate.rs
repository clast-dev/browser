//! A lone UTF-16 surrogate in page text reaches the snapshot as U+FFFD.
//! Chromium escapes it as `\uD800` in its reply, which `serde_json`
//! refuses; the reply used to be dropped, so the snapshot hung until its
//! timeout.

use std::time::Duration;

use clast_browser_engine::{Context, Engine, EngineError, PointFrame, Pointer, Refusal};
use clast_browser_engine_chromium::{Chromium, LaunchOptions, default_cache_dir, ensure_chrome};

#[tokio::test]
async fn a_lone_surrogate_in_page_text_does_not_hang_the_snapshot() {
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
    let page = "data:text/html,<button id=b>ok</button><script>b.textContent='x\\uD800y'</script>";
    let tab = context.open_tab(Some(page)).await.unwrap();

    let snap = tokio::time::timeout(Duration::from_secs(10), context.snapshot(&tab))
        .await
        .expect("snapshot hung")
        .unwrap();
    assert!(snap.text.contains("x\u{FFFD}y"), "{}", snap.text);
}

async fn context() -> (Chromium, impl Context) {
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
    (chromium, context)
}

fn line_ref(text: &str, needle: &str) -> String {
    let line = text
        .lines()
        .find(|line| line.contains(needle))
        .unwrap_or_else(|| panic!("snapshot has no {needle}: {text}"));
    let (_, rest) = line.split_once("[ref=").expect("a ref");
    rest.split_once(']').expect("a ref").0.to_owned()
}

/// A page script's own JSON carries the surrogate as a `\uD800` escape
/// inside the reply's string, which is decoded a second time.
#[tokio::test]
async fn select_option_reads_a_label_with_a_lone_surrogate() {
    let (_chromium, context) = context().await;
    let page = "data:text/html,<select><option value=v>x</option></select>\
        <script>document.querySelector('option').label='x\\uD800y'</script>";
    let tab = context.open_tab(Some(page)).await.unwrap();
    let text = context.snapshot(&tab).await.unwrap().text;
    let select = line_ref(&text, "combobox");

    let shown = context.select_option(&tab, &select, "v").await.unwrap();
    assert_eq!(
        (shown.value.as_str(), shown.label.as_str()),
        ("v", "x\u{FFFD}y")
    );
}

/// The pointer check names the covering element by a slice of its id;
/// cut inside an emoji, the slice ends in half a surrogate pair.
#[tokio::test]
async fn the_covered_refusal_names_an_element_whose_id_is_cut_inside_a_pair() {
    let (_chromium, context) = context().await;
    let page = "data:text/html,\
        <button style='position:absolute;left:0;top:0;width:100px;height:40px'>Hidden</button>\
        <div id=c style='position:absolute;left:0;top:0;width:200px;height:100px'></div>\
        <script>c.id='a'.repeat(75)+'\\uD83D\\uDE00'</script>";
    let tab = context.open_tab(Some(page)).await.unwrap();
    let text = context.snapshot(&tab).await.unwrap().text;
    let hidden = line_ref(&text, "button \"Hidden\"");

    let frame = PointFrame {
        border: true,
        frac: true,
        observed: None,
    };
    let refused = context
        .pointer(&tab, &hidden, &Pointer::Click([0.5, 0.5]), frame)
        .await;
    // `div#` and 75 units leave the emoji's high surrogate at unit 80.
    let by = format!("div#{}\u{FFFD} covers the point", "a".repeat(75));
    match refused {
        Err(EngineError::PointRefused(_, Refusal::Covered, message)) => {
            assert!(message.contains(&by), "{message}");
        }
        other => panic!("not refused as covered: {other:?}"),
    }
}
