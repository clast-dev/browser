//! Which callbacks WebKit delivers to a view in no window. This decides
//! what these fixtures can check and what stays in `native_fixtures`.
//!
//! Delivered: script messages from a content world, timers, trusted input
//! from a fill and a key press, and so the sign-in detection. Dialog,
//! console, network and picker callbacks arrive too, as the fixtures here
//! that wait for them show. Not delivered: animation frames, since the page
//! counts as hidden. Focus events arrive on macOS 26 and not on macOS 27, so
//! no fixture here may depend on them.

use std::sync::Arc;
use std::time::{Duration, Instant};

use clast_browser_engine::{Chord, Context, Engine};
use clast_browser_engine_webkit::{Password, WebKitEngine};
use objc2::MainThreadMarker;
use objc2_foundation::NSRunLoop;
use tokio::runtime::Runtime;

use super::{eval, fixture_url, next, next_form, ref_of, run_on_worker, wait};

pub(super) fn exercise_callbacks(mtm: MainThreadMarker, runtime: &Runtime, run_loop: &NSRunLoop) {
    let engine = WebKitEngine::new(mtm);
    let (context, tab) = run_on_worker(runtime, run_loop, async move {
        let context = engine.create_context().await.unwrap();
        let tab = context.open_tab(None).await.unwrap();
        (Arc::new(context), tab)
    });
    let mut logins = context.logins();
    let view = context.view(mtm, &tab).unwrap();
    assert!(view.window().is_none());

    let (shared, tab_id) = (context.clone(), tab.clone());
    run_on_worker(runtime, run_loop, async move {
        shared
            .navigate(&tab_id, &fixture_url("sign-in.html"))
            .await
            .unwrap();
    });
    next_form(run_loop, &mut logins).expect("a script message arrived");

    // The context stays here: dropping it would close the tab and its events.
    let context_of_tab = context.clone();
    run_on_worker(runtime, run_loop, async move {
        let context = context_of_tab;
        let text = context.snapshot(&tab).await.unwrap().text;
        let field = |name: &str| {
            let line = text.lines().find(|line| line.contains(name));
            ref_of(line.unwrap()).to_owned()
        };
        let (email, password) = (field("\"Email\""), field("\"Password\""));
        context.fill(&tab, &email, "ada@example.com").await.unwrap();
        context.fill(&tab, &password, "hunter2").await.unwrap();
        context
            .press(&tab, Some(&password), &"Enter".parse::<Chord>().unwrap())
            .await
            .unwrap();
    });
    let (_, sign_in) = next(run_loop, &mut logins).expect("the sign-in was detected");
    assert_eq!(sign_in.password, Password("hunter2".into()));

    eval(
        run_loop,
        &view,
        "window.seen = []; requestAnimationFrame(() => seen.push('frame')); \
         setTimeout(() => seen.push('timer'), 50); \
         document.querySelector('[type=email]').focus(); 'ok'",
    );
    let quiet = Instant::now() + Duration::from_secs(1);
    wait(run_loop, || (Instant::now() >= quiet).then_some(()));
    assert_eq!(
        eval(
            run_loop,
            &view,
            "[document.activeElement.type, document.hasFocus(), document.visibilityState, \
             ...seen].join(' ')",
        ),
        "email false hidden timer",
        "a view in no window got other callbacks than these fixtures assume"
    );
    assert!(view.window().is_none(), "the tab stays unparented");
    println!("an_unparented_view_delivers_these_callbacks passed");
}
