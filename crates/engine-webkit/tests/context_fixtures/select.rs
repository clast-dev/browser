use clast_browser_engine::{Context, Engine, EngineError};
use clast_browser_engine_webkit::WebKitEngine;
use objc2::MainThreadMarker;
use objc2_foundation::NSRunLoop;
use tokio::runtime::Runtime;

use super::{eval, fixture_url, ref_of, run_on_worker};

/// A select hidden after its ref was issued takes no focus, so nothing is
/// chosen: Chromium's DOM.focus refuses it the same way.
pub(super) fn a_hidden_select_is_refused(
    mtm: MainThreadMarker,
    runtime: &Runtime,
    run_loop: &NSRunLoop,
) {
    let engine = WebKitEngine::new(mtm);
    let (context, tab, size) = run_on_worker(runtime, run_loop, async move {
        let context = engine.create_context().await.unwrap();
        let tab = context
            .open_tab(Some(&fixture_url("controls.html")))
            .await
            .unwrap();
        let text = context.snapshot(&tab).await.unwrap().text;
        let line = text.lines().find(|line| line.contains("\"Size\""));
        let size = ref_of(line.unwrap()).to_owned();
        (context, tab, size)
    });
    let view = context.view(mtm, &tab).unwrap();
    eval(
        run_loop,
        &view,
        "size.value = 's'; size.style.display = 'none'; ''",
    );
    let (_context, hidden) = run_on_worker(runtime, run_loop, async move {
        let hidden = context.select_option(&tab, &size, "m").await;
        (context, hidden)
    });
    assert!(
        matches!(hidden, Err(EngineError::NotInteractable(..))),
        "{hidden:?}"
    );
    assert_eq!(eval(run_loop, &view, "size.value"), "s");
    println!("a_hidden_select_is_refused passed");
}

/// The Chromium engine's semantics (service acceptance test of the same
/// name): a value first, then a label; `input` and `change` only when the
/// shown option changes.
pub(super) async fn select_option_chooses_by_value_or_label_with_change_events(
    engine: &WebKitEngine,
) {
    let context = engine.create_context().await.unwrap();
    let tab = context
        .open_tab(Some(&fixture_url("controls.html")))
        .await
        .unwrap();
    let snap = context.snapshot(&tab).await.unwrap().text;
    let line_ref = |needle: &str| {
        let line = snap
            .lines()
            .find(|line| line.contains(needle))
            .unwrap_or_else(|| panic!("snapshot has no {needle}: {snap}"));
        ref_of(line).to_owned()
    };
    let size = line_ref("\"Size\"");

    let chosen = context.select_option(&tab, &size, "Medium").await.unwrap();
    assert_eq!(
        (chosen.value.as_str(), chosen.label.as_str()),
        ("m", "Medium")
    );
    // A value wins over another option's label.
    let chosen = context.select_option(&tab, &size, "Small").await.unwrap();
    assert_eq!(
        (chosen.value.as_str(), chosen.label.as_str()),
        ("Small", "Tiny")
    );
    // The option already shown: no events.
    context.select_option(&tab, &size, "Small").await.unwrap();
    let after = context.snapshot(&tab).await.unwrap().text;
    assert!(
        after.contains("input m change m input Small change Small\""),
        "{after}"
    );

    for (r, option) in [
        (size.clone(), "Large"),
        (size.clone(), "xl"),
        (size.clone(), "Nope"),
        // The select in a disabled fieldset is not here: this engine's
        // snapshot gives a disabled control no ref.
        (line_ref("\"Many\""), "b"),
        (line_ref("textbox \"Note\""), "Small"),
    ] {
        let result = context.select_option(&tab, &r, option).await;
        assert!(
            matches!(result, Err(EngineError::NotInteractable(..))),
            "{option}: {result:?}"
        );
    }
    let unchanged = context.snapshot(&tab).await.unwrap().text;
    assert!(
        unchanged.contains("change Small\"") && !unchanged.contains("change l"),
        "{unchanged}"
    );
    assert!(matches!(
        context.select_option(&tab, "e999999", "s").await,
        Err(EngineError::UnknownRef(_))
    ));
    // The select that replaces itself on focus is not tried here: this
    // view is in no key window, so WebKit fires no focus handler. The
    // service acceptance test covers it on Chromium.

    context
        .navigate(&tab, &fixture_url("other.html"))
        .await
        .unwrap();
    let stale = context.select_option(&tab, &size, "s").await;
    assert!(matches!(stale, Err(EngineError::StaleRef(_))), "{stale:?}");

    // A label holding half a surrogate pair reads back with U+FFFD.
    context
        .navigate(&tab, &fixture_url("lone-surrogate.html"))
        .await
        .unwrap();
    let text = context.snapshot(&tab).await.unwrap().text;
    let pick = text
        .lines()
        .find(|line| line.contains("combobox"))
        .map(|line| ref_of(line).to_owned())
        .unwrap_or_else(|| panic!("no select: {text}"));
    let chosen = context.select_option(&tab, &pick, "v").await.unwrap();
    assert_eq!(
        (chosen.value.as_str(), chosen.label.as_str()),
        ("v", "x\u{FFFD}y")
    );
    context.close_tab(&tab).await.unwrap();
    println!("select_option_chooses_by_value_or_label_with_change_events passed");
}
