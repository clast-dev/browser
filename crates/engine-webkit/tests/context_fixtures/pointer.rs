//! What pointer placement refuses, before any input. `native_fixtures` sends
//! the input.

use clast_browser_engine::{Context, Engine, EngineError, Refusal, TabId};
use clast_browser_engine_webkit::{Mouse, WebKitContext, WebKitEngine};
use objc2::MainThreadMarker;
use objc2_foundation::{NSPoint, NSRect, NSRunLoop, NSSize};
use tokio::runtime::Runtime;

use super::{eval, fixture_url, ref_of, run_on_worker, wait};

fn line_ref(text: &str, needle: &str) -> String {
    let line = text
        .lines()
        .find(|line| line.contains(needle))
        .unwrap_or_else(|| panic!("snapshot has no {needle}: {text}"));
    ref_of(line).to_owned()
}

pub(super) fn exercise_pointer(mtm: MainThreadMarker, runtime: &Runtime, run_loop: &NSRunLoop) {
    let engine = WebKitEngine::new(mtm);
    let (context, tab) = run_on_worker(runtime, run_loop, async move {
        let context = engine.create_context().await.unwrap();
        let tab = context.open_tab(None).await.unwrap();
        (std::sync::Arc::new(context), tab)
    });
    let view = context.view(mtm, &tab).unwrap();
    view.setFrame(NSRect::new(NSPoint::ZERO, NSSize::new(640.0, 480.0)));
    let (shared, tab_id) = (context.clone(), tab.clone());
    run_on_worker(runtime, run_loop, async move {
        shared
            .navigate(&tab_id, &fixture_url("pointer.html"))
            .await
            .unwrap();
    });

    // A press meant for another document is refused at dispatch, with no
    // event, however recently its revision was checked. A press for this
    // document does reach the page.
    let before = eval(run_loop, &view, "log.textContent");
    let (shared, tab_id) = (context.clone(), tab.clone());
    run_on_worker(runtime, run_loop, async move {
        assert!(matches!(
            shared
                .mouse_in(&tab_id, Mouse::Down([40.0, 40.0]), Some(u64::MAX))
                .await,
            Err(EngineError::StaleRevision(_))
        ));
    });
    assert_eq!(eval(run_loop, &view, "log.textContent"), before);
    let (shared, tab_id) = (context.clone(), tab.clone());
    run_on_worker(runtime, run_loop, async move {
        shared
            .mouse(&tab_id, Mouse::Down([40.0, 40.0]))
            .await
            .unwrap();
        shared
            .mouse(&tab_id, Mouse::Up([40.0, 40.0]))
            .await
            .unwrap();
    });
    wait(run_loop, || {
        (eval(run_loop, &view, "log.textContent") != before).then_some(())
    });

    // Refusals name the cause and the input path, before any event.
    let (shared, tab_id) = (context.clone(), tab.clone());
    run_on_worker(runtime, run_loop, refusals(shared, tab_id));

    // The covering element is named by a slice of its id. Cut inside an
    // emoji, the slice ends in half a surrogate pair.
    eval(
        run_loop,
        &view,
        // Inline, the cover keeps the place its `#cover` rule gave it.
        "cover.style.cssText = 'position: absolute; inset: 0'; \
         cover.id = 'a'.repeat(75) + '\\uD83D\\uDE00'; ''",
    );
    let (shared, tab_id) = (context.clone(), tab.clone());
    let refused = run_on_worker(runtime, run_loop, async move {
        let text = shared.snapshot(&tab_id).await.unwrap().text;
        let hidden = line_ref(&text, "button \"Hidden\"");
        shared
            .place(&tab_id, &hidden, vec![[0.5, 0.5]], false, true, true)
            .await
    });
    eval(
        run_loop,
        &view,
        "const c = document.querySelector('[id^=aaa]'); c.id = 'cover'; c.style.cssText = ''; ''",
    );
    // `div#` and 75 units leave the emoji's high surrogate at unit 80.
    let by = format!("div#{}\u{FFFD} covers the point", "a".repeat(75));
    assert!(
        matches!(&refused, Err(EngineError::PointRefused(_, Refusal::Covered, m)) if m.contains(&by)),
        "{refused:?}"
    );

    // A point below the fold is scrolled into view before it is placed.
    let (shared, tab_id) = (context.clone(), tab.clone());
    run_on_worker(runtime, run_loop, async move {
        let text = shared.snapshot(&tab_id).await.unwrap().text;
        let far = line_ref(&text, "button \"Far\"");
        let placed = shared
            .place(&tab_id, &far, vec![[0.5, 0.5]], false, true, true)
            .await
            .unwrap();
        assert!(placed.points[0][1] < 480.0, "{:?}", placed.points);
    });
    assert!(view.window().is_none(), "the tab stays unparented");
    println!("placement_refuses_before_any_input passed");
}

async fn refusals(context: std::sync::Arc<WebKitContext>, tab: TabId) {
    let text = context.snapshot(&tab).await.unwrap().text;
    let refused = |r: &str, frac: bool, point: [f64; 2]| {
        let (context, tab, r) = (context.clone(), tab.clone(), r.to_owned());
        async move {
            match context
                .place(&tab, &r, vec![point], false, frac, true)
                .await
            {
                Err(EngineError::PointRefused(_, kind, message)) => {
                    assert!(message.ends_with("(input: native)"), "{message}");
                    (kind, message)
                }
                other => panic!("{r} was not refused: {other:?}"),
            }
        }
    };
    let hidden = line_ref(&text, "button \"Hidden\"");
    let (kind, message) = refused(&hidden, true, [0.5, 0.5]).await;
    assert_eq!(kind, Refusal::Covered);
    assert!(message.contains("div#cover"), "{message}");
    let tilted = line_ref(&text, "button \"Tilted\"");
    assert_eq!(
        refused(&tilted, true, [0.5, 0.5]).await.0,
        Refusal::Transformed
    );
    let board = line_ref(&text, "canvas \"Board\"");
    assert_eq!(
        refused(&board, true, [1.5, 0.5]).await.0,
        Refusal::OutsideBox
    );
    assert!(matches!(
        context
            .place(&tab, "e999999", vec![], false, false, false)
            .await,
        Err(EngineError::UnknownRef(_))
    ));
}
