use clast_browser_engine::{
    Area, Capability, Context, Engine, EngineError, Located, Result, TabId,
};
use clast_browser_engine_webkit::WebKitEngine;
use objc2::MainThreadMarker;
use objc2_foundation::NSRunLoop;
use tokio::runtime::Runtime;

use super::{
    assert_rendered_png, assert_unknown_tab, exercise_hosted_page, fixture_url, ref_of,
    run_on_worker,
};

/// A tab in no window navigates, snapshots, captures, clicks, types and
/// describes. `native_fixtures` runs the same page in a window.
pub(super) fn an_unparented_view_is_driven(
    mtm: MainThreadMarker,
    runtime: &Runtime,
    run_loop: &NSRunLoop,
) {
    let engine = WebKitEngine::new(mtm);
    let (context, tab) = run_on_worker(runtime, run_loop, async move {
        let context = engine.create_context().await.expect("create context");
        let tab = context.open_tab(None).await.expect("open tab");
        (context, tab)
    });
    let view = context.view(mtm, &tab).expect("get the tab's view");
    let (_context, _tab) = run_on_worker(runtime, run_loop, async move {
        exercise_hosted_page(&context, &tab, "unparented")
            .await
            .expect("drive the unparented view");
        (context, tab)
    });
    assert!(view.window().is_none(), "the tab stays unparented");
    println!("an_unparented_view_is_driven passed");
}

pub(super) async fn exercise_engine(engine: WebKitEngine) {
    let [counter_url, other_url, form_url, covered_url, tall_url] = [
        "counter.html",
        "other.html",
        "form.html",
        "covered.html",
        "tall.html",
    ]
    .map(fixture_url);
    use Capability::{History, Input, Navigate, Open, Screenshot, Snapshot};

    let expected = [
        Open,
        Navigate,
        Capability::SetViewport,
        History,
        Snapshot,
        Capability::SnapshotRoot,
        Input,
        Capability::Press,
        Capability::KeyHold,
        Capability::Fill,
        Capability::SelectOption,
        Capability::Paste,
        Capability::Upload,
        Screenshot,
        Capability::Pick,
        Capability::Markers,
        Capability::Anchor,
        Capability::AnchorLookup,
        Capability::Overlay,
        Capability::Locate,
        Capability::Describe,
        Capability::Inspect,
        Capability::Dialogs,
        Capability::Console,
        Capability::Network,
        Capability::RequestDetails,
        Capability::ResponseBody,
        Capability::Traffic,
    ];
    let advertised = engine.capabilities();
    assert!(
        advertised.len() == expected.len() && expected.iter().all(|cap| advertised.contains(cap)),
        "expected {expected:?}, got {advertised:?}"
    );

    let context = engine
        .create_context()
        .await
        .expect("create WebKit context");
    assert!(
        context
            .list_tabs()
            .await
            .expect("list empty context")
            .is_empty()
    );
    let counter = context
        .open_tab(Some(&counter_url))
        .await
        .expect("open counter fixture");
    let other = context
        .open_tab(Some(&other_url))
        .await
        .expect("open other fixture");
    assert_ne!(counter, other);

    let info = context
        .tab_info(&counter)
        .await
        .expect("read opened tab info");
    assert_eq!(info.url, counter_url);
    assert_eq!(info.title, "Counter");
    assert!(info.revision > 0, "the first document commits a revision");
    assert!(!info.can_go_back && !info.can_go_forward);
    let tabs = context.list_tabs().await.expect("list opened tabs");
    let listed: Vec<_> = tabs
        .iter()
        .map(|(id, info)| (id, info.url.as_str(), info.title.as_str()))
        .collect();
    assert_eq!(
        listed,
        [
            (&counter, counter_url.as_str(), "Counter"),
            (&other, other_url.as_str(), "Other"),
        ]
    );

    let snapshot = context
        .snapshot(&counter)
        .await
        .expect("snapshot counter fixture");
    assert_eq!(snapshot.url, counter_url);
    assert_eq!(snapshot.revision, info.revision);
    assert!(snapshot.text.contains("Count: 0"), "{}", snapshot.text);
    let button = snapshot
        .text
        .lines()
        .find(|line| line.contains("Add one"))
        .unwrap_or_else(|| panic!("counter snapshot has no Add one button: {}", snapshot.text));
    let reference = ref_of(button);
    let subtree = context
        .snapshot_root(&counter, reference)
        .await
        .expect("snapshot the button's subtree");
    assert_eq!(subtree.revision, info.revision);
    assert!(
        subtree.text.starts_with("- button \"Add one\"") && !subtree.text.contains("Count"),
        "{}",
        subtree.text
    );
    assert!(matches!(
        context.snapshot_root(&counter, "e999999").await,
        Err(EngineError::UnknownRef(_))
    ));
    let screenshot = context
        .screenshot(&counter, &Area::Viewport)
        .await
        .expect("capture viewport");
    assert_eq!(screenshot.revision, info.revision);
    assert_rendered_png("viewport", &screenshot.png);
    let full = context
        .screenshot(&counter, &Area::FullPage)
        .await
        .expect("capture fitting full page");
    assert_rendered_png("full page", &full.png);
    assert_unsupported_operations(&context, &counter).await;
    assert_locates(&context, &counter, reference).await;

    context
        .click(&counter, reference)
        .await
        .expect("click Add one");
    let snapshot = context
        .snapshot(&counter)
        .await
        .expect("snapshot after click");
    assert!(snapshot.text.contains("Count: 1"), "{}", snapshot.text);
    assert!(matches!(
        context.click(&counter, "e999999").await,
        Err(EngineError::UnknownRef(_))
    ));

    context
        .navigate(&counter, &other_url)
        .await
        .expect("navigate existing tab");
    let info = context
        .tab_info(&counter)
        .await
        .expect("read navigated tab info");
    assert_eq!(info.url, other_url);
    assert_eq!(info.title, "Other");
    let snapshot = context
        .snapshot(&counter)
        .await
        .expect("snapshot navigated tab");
    assert_eq!(snapshot.url, other_url);
    assert!(snapshot.text.contains("Elsewhere"), "{}", snapshot.text);
    assert!(!snapshot.text.contains("Add one"), "{}", snapshot.text);
    let stale = context.click(&counter, reference).await;
    assert!(matches!(stale, Err(EngineError::StaleRef(_))), "{stale:?}");
    let stale = context.is_visible(&counter, reference).await;
    assert!(matches!(stale, Err(EngineError::StaleRef(_))), "{stale:?}");

    context
        .navigate(&counter, &form_url)
        .await
        .expect("navigate to form");
    let snapshot = context.snapshot(&counter).await.expect("snapshot form");
    let field = snapshot
        .text
        .lines()
        .find(|line| line.contains("textbox \"Name\""))
        .unwrap_or_else(|| panic!("form snapshot has no Name textbox: {}", snapshot.text));
    context
        .type_text(&counter, ref_of(field), "Ada")
        .await
        .expect("type into Name");
    let snapshot = context
        .snapshot(&counter)
        .await
        .expect("snapshot typed form");
    assert!(snapshot.text.contains("Hello Ada"), "{}", snapshot.text);
    assert!(
        snapshot.text.contains(r#"textbox "Name" ["#) && snapshot.text.contains(r#"]: "Ada""#),
        "snapshot shows the typed value: {}",
        snapshot.text
    );
    let field_shot = context
        .screenshot(&counter, &Area::Element(ref_of(field).to_owned()))
        .await
        .expect("capture Name field");
    assert_rendered_png("Name field", &field_shot.png);

    context
        .navigate(&counter, &covered_url)
        .await
        .expect("navigate to covered fixture");
    let snapshot = context.snapshot(&counter).await.expect("snapshot covered");
    let line = |label: &str| {
        snapshot
            .text
            .lines()
            .find(|line| line.contains(label))
            .unwrap_or_else(|| panic!("no {label} in {}", snapshot.text))
            .to_owned()
    };
    let (under, agree) = (line("\"Under\""), line("\"Agree\""));
    // A covered element still counts as visible; one hidden by CSS does not.
    let mask = context
        .locate(&counter, "#under")
        .await
        .expect("locate Under");
    assert_eq!(
        mask.as_ref().map(|m| m.r#ref.as_str()),
        Some(ref_of(&under)),
        "the snapshot's ref"
    );
    assert!(
        context
            .is_visible(&counter, ref_of(&under))
            .await
            .expect("check Under")
    );
    let hidden = context
        .locate(&counter, "span[style]")
        .await
        .expect("locate the hidden span")
        .expect("the hidden span exists")
        .r#ref;
    assert!(
        !context
            .is_visible(&counter, &hidden)
            .await
            .expect("check the span")
    );
    let covered = context.click(&counter, ref_of(&under)).await;
    assert!(
        matches!(covered, Err(EngineError::NotInteractable(..))),
        "{covered:?}"
    );
    context
        .click(&counter, ref_of(&agree))
        .await
        .expect("check Agree");
    assert!(
        snapshot
            .text
            .lines()
            .any(|line| line.contains("button \"Close\" [ref=")),
        "hidden descendants stay out of names: {}",
        snapshot.text
    );
    let far = line("\"Far\"");
    context
        .click(&counter, ref_of(&far))
        .await
        .expect("click below the fold on a smooth-scrolling page");
    let snapshot = context.snapshot(&counter).await.expect("snapshot checked");
    assert!(snapshot.text.contains("far pressed"), "{}", snapshot.text);
    assert!(
        snapshot.text.contains("nothing pressed"),
        "{}",
        snapshot.text
    );
    assert!(
        snapshot
            .text
            .lines()
            .any(|line| line.contains("\"Agree\" [checked]")),
        "{}",
        snapshot.text
    );

    // A control larger than the viewport is pressed where it is visible.
    context
        .navigate(&counter, &tall_url)
        .await
        .expect("navigate to tall fixture");
    let snapshot = context.snapshot(&counter).await.expect("snapshot tall");
    let long = snapshot
        .text
        .lines()
        .find(|line| line.contains("\"Long button\""))
        .unwrap_or_else(|| panic!("no Long button in {}", snapshot.text));
    context
        .click(&counter, ref_of(long))
        .await
        .expect("click oversized button");
    let snapshot = context
        .snapshot(&counter)
        .await
        .expect("snapshot pressed tall");
    assert!(
        snapshot.text.contains("\"Long button pressed\""),
        "{}",
        snapshot.text
    );

    // A same-document load must still complete rather than time out.
    let before = context.tab_info(&counter).await.expect("read tall info");
    let fragment = format!("{tall_url}#later");
    context
        .navigate(&counter, &fragment)
        .await
        .expect("navigate to fragment");
    let after = context
        .tab_info(&counter)
        .await
        .expect("read fragment info");
    assert_eq!(after.url, fragment);
    assert_eq!(
        after.revision, before.revision,
        "a fragment keeps the revision"
    );
    assert!(
        before.revision > info.revision,
        "each document has a new revision"
    );
    assert!(after.can_go_back, "earlier documents are in history");

    context
        .close_tab(&counter)
        .await
        .expect("close counter tab");
    let tabs = context.list_tabs().await.expect("list remaining tabs");
    assert_eq!(tabs.len(), 1);
    assert_eq!(tabs[0].0, other);
    assert_unknown_tab(&counter, context.tab_info(&counter).await);
    assert_unknown_tab(&counter, context.navigate(&counter, &counter_url).await);
    assert_unknown_tab(&counter, context.snapshot(&counter).await);
    assert_unknown_tab(
        &counter,
        context.screenshot(&counter, &Area::Viewport).await,
    );
    assert_unknown_tab(&counter, context.close_tab(&counter).await);
    context.close_tab(&other).await.expect("close other tab");
    assert!(
        context
            .list_tabs()
            .await
            .expect("list closed context")
            .is_empty()
    );
}

/// #819: CSS selectors resolve as on Chromium, in the snapshot's ref series.
async fn assert_locates(context: &impl Context, tab: &TabId, reference: &str) {
    let found = context.locate(tab, "button").await.expect("locate button");
    assert_eq!(
        found,
        Some(Located {
            r#ref: reference.to_owned(),
            more: false
        }),
        "a snapshot's ref is kept, and the button is the one match"
    );
    let several = context.locate(tab, "body *").await.expect("locate several");
    assert!(several.is_some_and(|s| s.more), "several elements match");
    let heading = context
        .locate(tab, "#h")
        .await
        .expect("locate heading")
        .expect("the heading exists")
        .r#ref;
    assert_ne!(heading, reference);
    let again = context
        .locate(tab, "h1")
        .await
        .expect("locate heading again");
    assert_eq!(
        again.as_ref().map(|a| a.r#ref.as_str()),
        Some(heading.as_str()),
        "one element, one ref"
    );
    assert!(
        context
            .is_visible(tab, &heading)
            .await
            .expect("check heading")
    );
    let shown = context
        .snapshot_root(tab, &heading)
        .await
        .expect("snapshot the located heading");
    assert!(shown.text.contains("Count: 0"), "{}", shown.text);
    assert_eq!(
        context
            .locate(tab, "#missing")
            .await
            .expect("locate nothing"),
        None
    );
    assert!(
        matches!(
            context.locate(tab, "p[").await,
            Err(EngineError::InvalidSelector(ref s)) if s == "p["
        ),
        "a selector that does not parse"
    );
    assert!(matches!(
        context.is_visible(tab, "e999999").await,
        Err(EngineError::UnknownRef(_))
    ));
}

async fn assert_unsupported_operations(context: &impl Context, tab: &TabId) {
    use Capability::{Budget, ChromiumRecord, ChromiumTrace};

    let artifacts = tempfile::tempdir().expect("create disposable artifact directory");
    let trace = artifacts.path().join("trace.json");
    let recording = artifacts.path().join("capture.webm");
    assert_unsupported(ChromiumTrace, context.trace_start(tab).await);
    assert_unsupported(ChromiumTrace, context.trace_stop(tab, &trace).await);
    assert_unsupported(ChromiumRecord, context.record_start(tab, &recording).await);
    assert_unsupported(ChromiumRecord, context.record_stop(tab).await);
    assert!(!trace.exists() && !recording.exists());

    let unknown = context.response_body(tab, "request", 10).await.unwrap_err();
    assert!(
        matches!(unknown, EngineError::UnknownRequest(_)),
        "{unknown}"
    );
    assert_unsupported(Budget, context.usage().await);
    assert_unsupported(Budget, context.set_max_loaded_tabs(Some(1)));
}

#[track_caller]
fn assert_unsupported<T: std::fmt::Debug>(expected: Capability, result: Result<T>) {
    assert!(
        matches!(result, Err(EngineError::Unsupported(actual)) if actual == expected),
        "expected Unsupported({expected:?}), got {result:?}"
    );
}
