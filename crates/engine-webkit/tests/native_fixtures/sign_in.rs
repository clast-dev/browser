//! A person's sign-in reaches the app on `sign_ins` with its password
//! (#102); a page's own script cannot fake one.

use std::sync::Arc;
use std::time::{Duration, Instant};

use clast_browser_engine::{Chord, Context, Engine, TabId};
use clast_browser_engine_webkit::{Password, SignIn, WebKitEngine};
use objc2::MainThreadMarker;
use objc2::MainThreadOnly;
use objc2_app_kit::NSView;
use objc2_foundation::{NSPoint, NSRect, NSRunLoop, NSSize};
use tokio::runtime::Runtime;
use tokio::sync::broadcast::{Receiver, error::TryRecvError};

use super::picker::eval;
use super::{fixture_url, pump, ref_of, run_on_worker, test_window, wait_for_occlusion};

pub(super) fn exercise_sign_in(mtm: MainThreadMarker, runtime: &Runtime, run_loop: &NSRunLoop) {
    let engine = WebKitEngine::new(mtm);
    let (context, tab) = run_on_worker(runtime, run_loop, async move {
        let context = engine.create_context().await.unwrap();
        context.require_window_for_input();
        let tab = context
            .open_tab(Some(&fixture_url("sign-in.html")))
            .await
            .unwrap();
        (Arc::new(context), tab)
    });
    let mut sign_ins = context.sign_ins();
    let view = context.view(mtm, &tab).unwrap();
    let frame = NSRect::new(NSPoint::ZERO, NSSize::new(480.0, 320.0));
    let window = test_window(mtm, frame);
    let parent = NSView::initWithFrame(NSView::alloc(mtm), frame);
    window.setContentView(Some(&parent));
    view.setFrame(frame);
    parent.addSubview(&view);
    window.orderFrontRegardless();
    wait_for_occlusion(run_loop, &window, false);

    // A page that fills and submits its own form reports nothing.
    eval(
        run_loop,
        &view,
        "document.querySelector('[type=email]').value = 'page@example.com'; \
         document.querySelector('[type=password]').value = 'planted'; \
         login.requestSubmit(); done.textContent",
    );
    assert_eq!(eval(run_loop, &view, "done.textContent"), "submitted");
    assert_eq!(next(run_loop, &mut sign_ins), None);

    let shared = context.clone();
    let tab_id = tab.clone();
    run_on_worker(runtime, run_loop, async move {
        let text = shared.snapshot(&tab_id).await.unwrap().text;
        let field =
            |name: &str| ref_of(text.lines().find(|line| line.contains(name)).unwrap()).to_owned();
        let (email, password) = (field("\"Email\""), field("\"Password\""));
        shared
            .fill(&tab_id, &email, "ada@example.com")
            .await
            .unwrap();
        shared.fill(&tab_id, &password, "hunter2").await.unwrap();
        shared
            .press(&tab_id, Some(&password), &"Enter".parse::<Chord>().unwrap())
            .await
            .unwrap();
    });
    let (from, sign_in) = next(run_loop, &mut sign_ins).expect("the sign-in was reported");
    assert_eq!(from, tab);
    assert_eq!(
        sign_in,
        SignIn {
            origin: "file://".into(),
            username: "ada@example.com".into(),
            password: Password("hunter2".into()),
            page: fixture_url("sign-in.html"),
        }
    );
    // Enter submits the form too; the same sign-in is reported once.
    assert_eq!(next(run_loop, &mut sign_ins), None);

    // The page swaps the typed password for its own and submits: the field
    // no longer holds what the person typed, so nothing is reported.
    eval(
        run_loop,
        &view,
        "document.querySelector('[type=password]').value = 'planted'; \
         login.requestSubmit(); 'ok'",
    );
    assert_eq!(next(run_loop, &mut sign_ins), None);

    // Show password turns the field into text; typing there still counts as
    // the password, not the username.
    eval(
        run_loop,
        &view,
        "document.querySelector('[type=password]').type = 'text'; 'ok'",
    );
    let shared = context.clone();
    let tab_id = tab.clone();
    run_on_worker(runtime, run_loop, async move {
        let text = shared.snapshot(&tab_id).await.unwrap().text;
        let password = ref_of(
            text.lines()
                .find(|line| line.contains("\"Password\""))
                .unwrap(),
        )
        .to_owned();
        shared.fill(&tab_id, &password, "hunter3").await.unwrap();
        shared
            .press(&tab_id, Some(&password), &"Enter".parse::<Chord>().unwrap())
            .await
            .unwrap();
    });
    let (_, revealed) = next(run_loop, &mut sign_ins).expect("the revealed sign-in was reported");
    assert_eq!(revealed.username, "ada@example.com");
    assert_eq!(revealed.password, Password("hunter3".into()));

    // Inputs tied to their form by its `form` attribute, and a form inside
    // a shadow root, report too.
    for (prefix, password) in [("Outside", "outside1"), ("Shadow", "shadow1")] {
        let shared = context.clone();
        let tab_id = tab.clone();
        run_on_worker(runtime, run_loop, async move {
            if prefix == "Outside" {
                shared
                    .navigate(&tab_id, &fixture_url("sign-in-variants.html"))
                    .await
                    .unwrap();
            }
            let text = shared.snapshot(&tab_id).await.unwrap().text;
            let field = |name: String| {
                ref_of(text.lines().find(|line| line.contains(&name)).unwrap()).to_owned()
            };
            let email = field(format!("\"{prefix} email\""));
            let secret = field(format!("\"{prefix} password\""));
            shared
                .fill(&tab_id, &email, &format!("{prefix}@example.com"))
                .await
                .unwrap();
            shared.fill(&tab_id, &secret, password).await.unwrap();
            shared
                .press(&tab_id, Some(&secret), &"Enter".parse::<Chord>().unwrap())
                .await
                .unwrap();
        });
        let (_, sign_in) = next(run_loop, &mut sign_ins)
            .unwrap_or_else(|| panic!("the {prefix} sign-in was reported"));
        assert_eq!(sign_in.username, format!("{prefix}@example.com"));
        assert_eq!(sign_in.password, Password(password.into()));
    }
    println!("a_persons_sign_in_reaches_the_app passed");
    window.close();
}

/// The next sign-in, pumping AppKit for up to a second while none arrives.
fn next(run_loop: &NSRunLoop, sign_ins: &mut Receiver<(TabId, SignIn)>) -> Option<(TabId, SignIn)> {
    let deadline = Instant::now() + Duration::from_secs(1);
    while Instant::now() < deadline {
        match sign_ins.try_recv() {
            Ok(sign_in) => return Some(sign_in),
            Err(TryRecvError::Empty) => pump(run_loop),
            Err(error) => panic!("sign-in stream: {error}"),
        }
    }
    None
}
