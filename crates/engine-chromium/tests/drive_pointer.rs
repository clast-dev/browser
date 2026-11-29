//! A person's pointer in a driven tab (#15): a press, moves and a release
//! reach the page as one gesture, HTML5 drag and drop included, and a
//! hover reports the cursor the page shows there.

use clast_browser_engine::{Context, DriveInput, Engine, TabId};
use clast_browser_engine_chromium::{
    Chromium, ChromiumContext, LaunchOptions, default_cache_dir, ensure_chrome,
};

async fn open() -> (Chromium, ChromiumContext, TabId) {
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
    let fixture = concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../fixtures/drive-pointer.html"
    );
    let url = format!(
        "file://{}",
        std::fs::canonicalize(fixture).unwrap().display()
    );
    let tab = context.open_tab(Some(&url)).await.unwrap();
    (chromium, context, tab)
}

/// The fixture's log line.
async fn log(context: &ChromiumContext, tab: &TabId) -> String {
    let text = context.snapshot(tab).await.unwrap().text;
    text.lines()
        .find(|l| l.trim_start().starts_with("- text "))
        .map(|l| {
            l.trim_start()
                .trim_start_matches("- text ")
                .trim_matches('"')
        })
        .unwrap_or_default()
        .to_owned()
}

/// Presses at `from`, moves in steps to `to` and releases there.
async fn drag(context: &ChromiumContext, tab: &TabId, from: [f64; 2], to: [f64; 2]) {
    let down = DriveInput::Down { at: from, count: 1 };
    context.drive(tab, &down).await.unwrap();
    for step in 1..=10 {
        let t = f64::from(step) / 10.0;
        let at = [
            from[0] + (to[0] - from[0]) * t,
            from[1] + (to[1] - from[1]) * t,
        ];
        let moved = DriveInput::Move { at, pressed: true };
        assert_eq!(context.drive(tab, &moved).await.unwrap(), None);
    }
    let up = DriveInput::Up { at: to, count: 1 };
    context.drive(tab, &up).await.unwrap();
}

#[tokio::test]
async fn a_press_moves_and_release_drag_a_pointer_captured_knob() {
    let (_chromium, context, tab) = open().await;
    drag(&context, &tab, [40.0, 140.0], [100.0, 150.0]).await;
    assert_eq!(log(&context, &tab).await, "knob 80px,130px");
}

#[tokio::test]
async fn a_press_moves_and_release_drop_an_html5_draggable_on_its_zone() {
    let (_chromium, context, tab) = open().await;
    drag(&context, &tab, [60.0, 40.0], [260.0, 60.0]).await;
    assert_eq!(log(&context, &tab).await, "dragstart | dropped card");
}

#[tokio::test]
async fn a_hover_reports_the_cursor_over_a_link_a_field_text_and_the_pages_own() {
    let (_chromium, context, tab) = open().await;
    let hover = |at: [f64; 2]| {
        let (context, tab) = (&context, &tab);
        async move {
            let moved = DriveInput::Move { at, pressed: false };
            context.drive(tab, &moved).await.unwrap().expect("a cursor")
        }
    };
    assert_eq!(hover([30.0, 212.0]).await, "pointer", "a link");
    assert_eq!(hover([100.0, 252.0]).await, "text", "a field");
    assert_eq!(hover([100.0, 292.0]).await, "default", "an empty box");
    assert_eq!(hover([100.0, 332.0]).await, "crosshair", "the page's own");
    assert_eq!(hover([500.0, 500.0]).await, "default", "the page's blank");
    // The hover reached the page too, not only the cursor lookup.
    assert_eq!(log(&context, &tab).await, "hover");
}

/// A scaled stream's screenshots, taken right from the start, do not
/// disturb an HTML5 drag: the knob still follows the pointer after it.
#[tokio::test]
async fn a_drop_then_a_knob_drag_work_at_density_2() {
    let (_chromium, context, tab) = open().await;
    context.drive(&tab, &DriveInput::Scale(2.0)).await.unwrap();
    let stream = context.frames(&tab).await.unwrap();
    drag(&context, &tab, [60.0, 40.0], [260.0, 60.0]).await;
    drag(&context, &tab, [40.0, 140.0], [100.0, 150.0]).await;
    assert_eq!(
        log(&context, &tab).await,
        "dragstart | dropped card | knob 80px,130px"
    );
    drop(stream);
}
