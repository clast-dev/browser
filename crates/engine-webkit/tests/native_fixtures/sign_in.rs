//! A person's sign-in reaches the app on `logins` with its password
//! (#102); a page's own script cannot fake one. A saved login fills a
//! shown login form on its own site only.

use std::sync::{Arc, mpsc};
use std::time::{Duration, Instant};

use clast_browser_engine::{Chord, Context, Engine, EngineError, TabId};
use clast_browser_engine_webkit::{
    Filled, LoginEvent, LoginForm, Password, SignIn, WebKitContext, WebKitEngine, fill_login,
};
use objc2::MainThreadMarker;
use objc2::MainThreadOnly;
use objc2_app_kit::NSView;
use objc2_foundation::{NSPoint, NSRect, NSRunLoop, NSSize};
use objc2_web_kit::WKWebView;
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
    let mut sign_ins = context.logins();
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
            // This engine's fill typed it, as for an agent (#149).
            by_agent: true,
        }
    );
    // Enter submits the form too; the same sign-in is reported once.
    assert_eq!(next(run_loop, &mut sign_ins), None);

    // A password typed with native text input outside an agent's action is
    // the person's, also when an agent presses Enter after it.
    eval(
        run_loop,
        &view,
        "const typed = document.querySelector('[type=password]'); \
         typed.focus(); typed.select(); 'ok'",
    );
    // SAFETY: WKWebView implements NSTextInputClient on the main thread;
    // NSNotFound as the location means the current selection.
    unsafe {
        let text = objc2_foundation::NSString::from_str("by-hand1");
        let selection = objc2_foundation::NSRange::new(isize::MAX as usize, 0);
        let _: () = objc2::msg_send![&*view, insertText: &*text, replacementRange: selection];
    }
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
        shared
            .press(&tab_id, Some(&password), &"Enter".parse::<Chord>().unwrap())
            .await
            .unwrap();
    });
    let (_, by_hand) = next(run_loop, &mut sign_ins).expect("the typed sign-in was reported");
    assert_eq!(by_hand.password, Password("by-hand1".into()));
    assert!(!by_hand.by_agent, "a person's typing");

    // An agent's password that the person only edits stays the agent's.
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
        shared.fill(&tab_id, &password, "agent1").await.unwrap();
    });
    eval(
        run_loop,
        &view,
        "(() => { const field = document.querySelector('[type=password]'); field.focus(); \
         field.setSelectionRange(field.value.length, field.value.length); return 'ok'; })()",
    );
    // SAFETY: as above.
    unsafe {
        let text = objc2_foundation::NSString::from_str("x");
        let selection = objc2_foundation::NSRange::new(isize::MAX as usize, 0);
        let _: () = objc2::msg_send![&*view, insertText: &*text, replacementRange: selection];
    }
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
        shared
            .press(&tab_id, Some(&password), &"Enter".parse::<Chord>().unwrap())
            .await
            .unwrap();
    });
    let (_, edited) = next(run_loop, &mut sign_ins).expect("the edited sign-in was reported");
    assert_eq!(edited.password, Password("agent1x".into()));
    assert!(
        edited.by_agent,
        "an edited agent password stays the agent's"
    );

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
    // The shadow root's password field counts as shown: removing the one in
    // the document reports nothing gone, removing the shadow form does.
    while next_form(run_loop, &mut sign_ins).is_some() {}
    eval(
        run_loop,
        &view,
        "document.querySelectorAll('[form=outside]').forEach(field => field.remove()); 'ok'",
    );
    assert!(
        next_form(run_loop, &mut sign_ins).is_none_or(|(_, form)| form.password_field),
        "the shadow root's password field still shows"
    );
    eval(
        run_loop,
        &view,
        "document.querySelector('shadow-login').shadowRoot.querySelector('form').remove(); 'ok'",
    );
    let (_, shadow_gone) =
        next_form(run_loop, &mut sign_ins).expect("the shadow form was reported gone");
    assert!(!shadow_gone.password_field);

    // A two-step sign-in reports the first step's username with the second
    // step's password (#149). An email that is no first step, such as a
    // newsletter's, is never carried.
    let step = |page: Option<&str>, label: &'static str, value: &'static str| {
        enter(
            runtime,
            run_loop,
            &context,
            &tab,
            page.map(fixture_url),
            label,
            value,
        );
    };
    step(
        Some("sign-in-newsletter.html"),
        "Newsletter email",
        "news@example.com",
    );
    assert_eq!(next(run_loop, &mut sign_ins), None, "an email alone");
    step(Some("sign-in-step-2.html"), "Password", "orphan1");
    let (_, orphan) = next(run_loop, &mut sign_ins).expect("the password step was reported");
    assert_eq!(orphan.username, "", "a newsletter email is no username");

    step(Some("sign-in-step-1.html"), "Email", "step@example.com");
    assert_eq!(next(run_loop, &mut sign_ins), None, "a username alone");
    step(None, "Password", "second1");
    let (_, second) = next(run_loop, &mut sign_ins).expect("the second step was reported");
    assert_eq!(second.username, "step@example.com");
    assert_eq!(second.password, Password("second1".into()));
    assert_eq!(second.page, fixture_url("sign-in-step-2.html"));
    // A retry on the same password page keeps it, also after the page hid
    // its form while it checked; another page does not.
    eval(run_loop, &view, "second.hidden = true; 'ok'");
    let (_, checking) = next_form(run_loop, &mut sign_ins).expect("the hidden form");
    assert!(!checking.password_field);
    eval(run_loop, &view, "second.hidden = false; 'ok'");
    step(None, "Password", "second2");
    let (_, retry) = next(run_loop, &mut sign_ins).expect("the retry was reported");
    assert_eq!(retry.username, "step@example.com");
    let again = format!("{}?again", fixture_url("sign-in-step-2.html"));
    enter(
        runtime,
        run_loop,
        &context,
        &tab,
        Some(again),
        "Password",
        "second3",
    );
    let (_, later) = next(run_loop, &mut sign_ins).expect("the later page was reported");
    assert_eq!(later.username, "", "one password page uses the first step");

    // One form with both steps, its password field hidden on the first.
    step(Some("sign-in-combined.html"), "Email", "both@example.com");
    assert_eq!(next(run_loop, &mut sign_ins), None, "the first step alone");
    step(None, "Password", "combined1");
    let (_, combined) = next(run_loop, &mut sign_ins).expect("the combined form was reported");
    assert_eq!(combined.username, "both@example.com");
    assert_eq!(combined.password, Password("combined1".into()));
    // Once the tab left the password page, a later password-only sign-in
    // on the site, as a remembered-account page, names no account.
    eval(run_loop, &view, "both.remove(); 'ok'");
    let (_, finished) = next_form(run_loop, &mut sign_ins).expect("the finished form");
    assert!(!finished.password_field);
    step(Some("sign-in-step-2.html"), "Password", "remembered1");
    let (_, remembered) = next(run_loop, &mut sign_ins).expect("the remembered sign-in");
    assert_eq!(remembered.username, "", "a finished flow carries nothing");

    // A Next button outside the first step's form, tied by `form`, counts.
    step(
        Some("sign-in-step-1-outside.html"),
        "Email",
        "outside@example.com",
    );
    step(None, "Password", "outside1");
    let (_, outside) = next(run_loop, &mut sign_ins).expect("the outside-button flow");
    assert_eq!(outside.username, "outside@example.com");
    println!("a_persons_sign_in_reaches_the_app passed");

    // A shown login form is reported once. The app fills a saved login into
    // it only on the form's own site, and submitting it reports the filled
    // login like a typed one.
    let mut logins = context.logins();
    let shared = context.clone();
    let tab_id = tab.clone();
    run_on_worker(runtime, run_loop, async move {
        shared
            .navigate(&tab_id, &fixture_url("sign-in.html"))
            .await
            .unwrap();
    });
    let (from, form) = next_form(run_loop, &mut logins).expect("the login form was reported");
    assert_eq!(from, tab);
    assert_eq!(
        form,
        LoginForm {
            origin: "file://".into(),
            page: fixture_url("sign-in.html"),
            shown: true,
            password_field: true,
        }
    );
    assert_eq!(next_form(run_loop, &mut logins), None);
    eval(
        run_loop,
        &view,
        "window.inputs = 0; addEventListener('input', () => inputs++); 'ok'",
    );
    let values = "[document.querySelector('[type=email]').value, \
                  document.querySelector('[type=password]').value, inputs].join(' ')";
    assert_eq!(
        fill(run_loop, &view, "https://example.com"),
        Filled::OtherSite
    );
    assert_eq!(eval(run_loop, &view, values), "  0");
    assert_eq!(fill(run_loop, &view, "file://"), Filled::Filled);
    assert_eq!(eval(run_loop, &view, values), "ada@example.com saved1 2");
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
        shared
            .press(&tab_id, Some(&password), &"Enter".parse::<Chord>().unwrap())
            .await
            .unwrap();
    });
    let (_, filled) = next(run_loop, &mut logins).expect("the filled sign-in was reported");
    assert_eq!(filled.username, "ada@example.com");
    assert_eq!(filled.password, Password("saved1".into()));

    // A form that goes away is reported gone, and again when it shows.
    eval(run_loop, &view, "login.hidden = true; 'ok'");
    let (_, gone) = next_form(run_loop, &mut logins).expect("the form was reported gone");
    assert!(!gone.shown);
    assert!(!gone.password_field);
    eval(run_loop, &view, "login.hidden = false; 'ok'");
    let (_, back) = next_form(run_loop, &mut logins).expect("the form was reported again");
    assert!(back.shown);
    assert!(back.password_field);

    // A page that disables its form while it submits leaves nothing to
    // fill, but its password field still shows (#149).
    eval(
        run_loop,
        &view,
        "document.querySelector('[type=password]').disabled = true; 'ok'",
    );
    let (_, busy) = next_form(run_loop, &mut logins).expect("the disabled form was reported");
    assert!(!busy.shown);
    assert!(busy.password_field);
    eval(
        run_loop,
        &view,
        "document.querySelector('[type=password]').disabled = false; 'ok'",
    );
    let (_, again) = next_form(run_loop, &mut logins).expect("the enabled form was reported");
    assert!(again.shown);

    // A new address while the form shows is reported with the form.
    eval(run_loop, &view, "location.hash = 'step-2'; 'ok'");
    let (_, moved) = next_form(run_loop, &mut logins).expect("the new address was reported");
    assert!(moved.shown);
    assert_eq!(
        moved.page,
        format!("{}#step-2", fixture_url("sign-in.html"))
    );

    // A page that changes its DOM every 100 ms does not postpone the check.
    eval(
        run_loop,
        &view,
        "window.busy = setInterval(() => done.textContent = Date.now(), 100); \
         login.hidden = true; 'ok'",
    );
    let (_, busy) = next_form(run_loop, &mut logins).expect("the busy page reported its form");
    assert!(!busy.shown);

    // A read-only password field is not a form to fill until the page makes
    // it editable.
    let password = "document.querySelector('[type=password]')";
    eval(
        run_loop,
        &view,
        &format!("clearInterval(busy); {password}.readOnly = true; login.hidden = false; 'ok'"),
    );
    let (_, read_only) = next_form(run_loop, &mut logins).expect("the shown field was reported");
    assert!(!read_only.shown);
    assert!(read_only.password_field);
    eval(
        run_loop,
        &view,
        &format!("{password}.readOnly = false; 'ok'"),
    );
    let (_, editable) = next_form(run_loop, &mut logins).expect("the editable form was reported");
    assert!(editable.shown);

    // A form hidden with `visibility` is gone.
    eval(run_loop, &view, "login.style.visibility = 'hidden'; 'ok'");
    let (_, invisible) = next_form(run_loop, &mut logins).expect("the invisible form was reported");
    assert!(!invisible.shown);
    eval(run_loop, &view, "login.style.visibility = ''; 'ok'");
    let (_, visible) = next_form(run_loop, &mut logins).expect("the visible form was reported");
    assert!(visible.shown);

    // A page that renders its password field anew on the username's input
    // gets the password in the new field.
    eval(
        run_loop,
        &view,
        &format!(
            "document.querySelector('[type=email]').addEventListener('input', () => {{ \
               const fresh = document.createElement('input'); fresh.type = 'password'; \
               {password}.replaceWith(fresh); }}, {{ once: true }}); 'ok'"
        ),
    );
    assert_eq!(fill(run_loop, &view, "file://"), Filled::Filled);
    assert_eq!(
        eval(run_loop, &view, &format!("{password}.value")),
        "saved1"
    );

    // A Show password control that turns the field into text keeps the form
    // (#157), also when nobody typed or filled into the field yet.
    eval(
        run_loop,
        &view,
        &format!(
            "window.revealed = document.createElement('input'); revealed.type = 'password'; \
             {password}.replaceWith(revealed); 'ok'"
        ),
    );
    assert_eq!(next_form(run_loop, &mut logins), None);
    eval(run_loop, &view, "revealed.type = 'text'; 'ok'");
    assert_eq!(
        next_form(run_loop, &mut logins),
        None,
        "a revealed password field keeps the form"
    );
    assert_eq!(fill(run_loop, &view, "file://"), Filled::Filled);
    assert_eq!(eval(run_loop, &view, "revealed.value"), "saved1");
    eval(run_loop, &view, "revealed.type = 'password'; 'ok'");

    // A new document without a form says so once it loads, which withdraws
    // the previous document's offer.
    let shared = context.clone();
    let tab_id = tab.clone();
    run_on_worker(runtime, run_loop, async move {
        shared
            .navigate(&tab_id, &fixture_url("counter.html"))
            .await
            .unwrap();
    });
    let (_, absent) = next_form(run_loop, &mut logins).expect("the new document reported no form");
    assert!(!absent.shown);
    assert_eq!(absent.page, fixture_url("counter.html"));

    // Going back shows the login form again, also when WebKit restores the
    // page from its back/forward cache.
    let shared = context.clone();
    let tab_id = tab.clone();
    run_on_worker(runtime, run_loop, async move {
        shared.back(&tab_id).await.unwrap();
    });
    let (_, restored) = next_form(run_loop, &mut logins).expect("the restored form was reported");
    assert!(restored.shown);

    // A sandboxed document has its site's address but an opaque origin:
    // nothing fills it.
    let server = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let site = format!("http://{}", server.local_addr().unwrap());
    std::thread::spawn(move || {
        use std::io::{Read as _, Write as _};
        let body = "<form><input type=email><input type=password></form>";
        for mut stream in server.incoming().flatten() {
            let _ = stream.read(&mut [0; 4096]);
            let _ = write!(
                stream,
                "HTTP/1.1 200 OK\r\nContent-Type: text/html\r\n\
                 Content-Security-Policy: sandbox allow-scripts\r\n\
                 Content-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
        }
    });
    let shared = context.clone();
    let tab_id = tab.clone();
    let sandboxed = format!("{site}/sandboxed");
    run_on_worker(runtime, run_loop, async move {
        shared.navigate(&tab_id, &sandboxed).await.unwrap();
    });
    assert_eq!(eval(run_loop, &view, "String(self.origin)"), "null");
    assert_eq!(fill(run_loop, &view, &site), Filled::OtherSite);
    assert_eq!(
        eval(
            run_loop,
            &view,
            "document.querySelector('[type=password]').value"
        ),
        ""
    );
    println!("a_saved_login_fills_the_form passed");
    window.close();
}

/// The next event `pick` takes, pumping AppKit for up to a second while
/// none arrives. Events it does not take are skipped.
fn next_event<T>(
    run_loop: &NSRunLoop,
    logins: &mut Receiver<(TabId, LoginEvent)>,
    pick: impl Fn(LoginEvent) -> Option<T>,
) -> Option<(TabId, T)> {
    let deadline = Instant::now() + Duration::from_secs(1);
    while Instant::now() < deadline {
        match logins.try_recv() {
            Ok((tab, event)) => {
                if let Some(picked) = pick(event) {
                    return Some((tab, picked));
                }
            }
            Err(TryRecvError::Empty) => pump(run_loop),
            Err(error) => panic!("login stream: {error}"),
        }
    }
    None
}

/// The next sign-in.
fn next(
    run_loop: &NSRunLoop,
    logins: &mut Receiver<(TabId, LoginEvent)>,
) -> Option<(TabId, SignIn)> {
    next_event(run_loop, logins, |event| match event {
        LoginEvent::SignedIn(sign_in) => Some(sign_in),
        LoginEvent::Form(_) => None,
    })
}

/// The next shown login form.
fn next_form(
    run_loop: &NSRunLoop,
    logins: &mut Receiver<(TabId, LoginEvent)>,
) -> Option<(TabId, LoginForm)> {
    next_event(run_loop, logins, |event| match event {
        LoginEvent::Form(form) => Some(form),
        LoginEvent::SignedIn(_) => None,
    })
}

/// Fills the login `ada@example.com` / `saved1` for `origin` into `view`.
fn fill(run_loop: &NSRunLoop, view: &WKWebView, origin: &str) -> Filled {
    let (send, receive) = mpsc::channel();
    fill_login(view, origin, "ada@example.com", "saved1", move |result| {
        send.send(result).unwrap();
    });
    let deadline = Instant::now() + Duration::from_secs(5);
    while Instant::now() < deadline {
        if let Ok(result) = receive.try_recv() {
            return result.unwrap();
        }
        pump(run_loop);
    }
    panic!("the fill did not finish");
}

/// Opens `page` when given, waits for the field labelled `label`, fills
/// `value` into it and presses Enter there.
fn enter(
    runtime: &Runtime,
    run_loop: &NSRunLoop,
    context: &Arc<WebKitContext>,
    tab: &TabId,
    page: Option<String>,
    label: &'static str,
    value: &'static str,
) {
    let (shared, tab) = (context.clone(), tab.clone());
    run_on_worker(runtime, run_loop, async move {
        if let Some(page) = page {
            shared.navigate(&tab, &page).await.unwrap();
        }
        let quoted = format!("\"{label}\"");
        let mut text = String::new();
        for _ in 0..100 {
            match shared.snapshot(&tab).await {
                Ok(snapshot) => text = snapshot.text,
                // The step before may still be loading this page.
                Err(EngineError::Engine(e)) if e.contains("page changed during snapshot") => {}
                Err(e) => panic!("{e}"),
            }
            if text.contains(&quoted) {
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        let field = ref_of(text.lines().find(|line| line.contains(&quoted)).unwrap()).to_owned();
        shared.fill(&tab, &field, value).await.unwrap();
        shared
            .press(&tab, Some(&field), &"Enter".parse::<Chord>().unwrap())
            .await
            .unwrap();
    });
}
