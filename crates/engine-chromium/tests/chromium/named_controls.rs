//! A form answers `form.parentElement` with its control of that name. The
//! walks up from an element must not go back down into it (#844).

use std::time::Duration;

use clast_browser_engine::{
    Area, Context, Engine, OverlayItem, PageScriptValue, PointFrame, Pointer, TabId,
};
use clast_browser_engine_chromium::{
    Chromium, ChromiumContext, LaunchOptions, default_cache_dir, ensure_chrome,
};
use serde_json::{Value, json};

/// A click on the middle of `Card` hits the form in it, not the button.
const PAGE: &str = "data:text/html,<style>*{margin:0}\
    form{width:300px;height:200px} button{width:80px;height:60px}</style>\
    <div role=link aria-label=Card tabindex=0 style='width:300px'>\
      <form onsubmit='return false'><input type=hidden name=NAME>\
        <button type=button aria-label=Pay>Pay</button></form></div>\
    <script>var got = [];\
      for (const type of ['mousedown', 'mouseup', 'click'])\
        addEventListener(type, (e) => got.push(type + ' ' + e.target.localName))\
    </script>";

async fn open(name: &str) -> (Chromium, ChromiumContext, TabId) {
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
    let page = PAGE.replace("NAME", name);
    let tab = context.open_tab(Some(&page)).await.unwrap();
    (chromium, context, tab)
}

/// The ref of the element called `label`, and the page's revision.
async fn find(context: &ChromiumContext, tab: &TabId, label: &str) -> (String, u64) {
    let page = context.snapshot(tab).await.unwrap();
    let named = format!("{label:?} [ref=");
    let after = page.text.split(&named).nth(1);
    let after = after.unwrap_or_else(|| panic!("no {label} in {}", page.text));
    (after.split(']').next().unwrap().to_owned(), page.revision)
}

/// The mouse events the page got since the last call.
async fn events(context: &ChromiumContext, tab: &TabId) -> Value {
    let answer = context.run_page_script(tab, "got.splice(0)", Duration::from_secs(5));
    match answer.await.unwrap().1 {
        PageScriptValue::Returned(value) => value,
        other => panic!("{other:?}"),
    }
}

/// `call`, which must not wait for a script that never ends.
async fn ends<T>(what: &str, call: impl Future<Output = clast_browser_engine::Result<T>>) -> T {
    let answer = tokio::time::timeout(Duration::from_secs(10), call).await;
    let answer = answer.unwrap_or_else(|_| panic!("{what} did not end"));
    answer.unwrap_or_else(|error| panic!("{what}: {error}"))
}

async fn a_control_hides_nothing(name: &str) {
    let (_chromium, context, tab) = open(name).await;
    let (pay, revision) = find(&context, &tab, "Pay").await;
    let (card, _) = find(&context, &tab, "Card").await;
    let on_pay = json!(["mousedown button", "mouseup button", "click button"]);

    let frame = PointFrame::default();
    let click = Pointer::Click([10.0, 10.0]);
    ends(
        "a click by point",
        context.pointer(&tab, &pay, &click, frame),
    )
    .await;
    assert_eq!(events(&context, &tab).await, on_pay);

    let drag = Pointer::Drag(vec![[10.0, 10.0], [40.0, 20.0]]);
    ends("a drag", context.pointer(&tab, &pay, &drag, frame)).await;
    assert_eq!(events(&context, &tab).await, on_pay);

    let area = Area::Element(pay.clone());
    let shot = ends("a screenshot", context.screenshot(&tab, &area)).await;
    assert!(shot.element.is_some(), "the button's own frame is known");

    ends("a click on the card", context.click(&tab, &card)).await;
    let on_form = json!(["mousedown form", "mouseup form", "click form"]);
    assert_eq!(events(&context, &tab).await, on_form);

    let mark = OverlayItem {
        r#ref: pay,
        badge: None,
        outline: true,
    };
    let marks = std::slice::from_ref(&mark);
    let placed = context.set_overlay(&tab, "test", revision, marks);
    let placed = ends("a mark", placed).await;
    assert_eq!(placed.drawn, [mark.r#ref.as_str()]);
    assert_eq!(events(&context, &tab).await, json!([]));
}

#[tokio::test]
async fn a_control_named_parent_element_hides_nothing() {
    a_control_hides_nothing("parentElement").await;
}

#[tokio::test]
async fn a_control_named_parent_node_hides_nothing() {
    a_control_hides_nothing("parentNode").await;
}

#[tokio::test]
async fn a_control_named_assigned_slot_hides_nothing() {
    a_control_hides_nothing("assignedSlot").await;
}

#[tokio::test]
async fn a_control_named_get_root_node_hides_nothing() {
    a_control_hides_nothing("getRootNode").await;
}
