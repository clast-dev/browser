//! What the sign-in bridge reports from the page's own changes, and what it
//! must not report or fill. `native_fixtures` types sign-ins in a window.

use std::sync::Arc;

use clast_browser_engine::{Chord, Context, Engine};
use clast_browser_engine_webkit::{Filled, LoginForm, WebKitEngine};
use objc2::MainThreadMarker;
use objc2_foundation::NSRunLoop;
use tokio::runtime::Runtime;

use super::{eval, fill, fixture_url, next, next_form, ref_of, run_on_worker};

pub(super) fn exercise_sign_in(mtm: MainThreadMarker, runtime: &Runtime, run_loop: &NSRunLoop) {
    let engine = WebKitEngine::new(mtm);
    let (context, tab) = run_on_worker(runtime, run_loop, async move {
        let context = engine.create_context().await.unwrap();
        let tab = context.open_tab(None).await.unwrap();
        (Arc::new(context), tab)
    });
    let mut logins = context.logins();
    let view = context.view(mtm, &tab).unwrap();
    let open = |url: String| {
        let (context, tab) = (context.clone(), tab.clone());
        run_on_worker(runtime, run_loop, async move {
            context.navigate(&tab, &url).await.unwrap();
        });
    };

    // A shown login form is reported once, with its tab, page and origin.
    open(fixture_url("sign-in.html"));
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

    // A page that fills and submits its own form reports nothing.
    eval(
        run_loop,
        &view,
        "document.querySelector('[type=email]').value = 'page@example.com'; \
         document.querySelector('[type=password]').value = 'planted'; \
         login.requestSubmit(); done.textContent",
    );
    assert_eq!(eval(run_loop, &view, "done.textContent"), "submitted");
    assert_eq!(next(run_loop, &mut logins), None);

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
    let password = "document.querySelector('[type=password]')";
    eval(
        run_loop,
        &view,
        &format!("{password}.disabled = true; 'ok'"),
    );
    let (_, busy) = next_form(run_loop, &mut logins).expect("the disabled form was reported");
    assert!(!busy.shown);
    assert!(busy.password_field);
    eval(
        run_loop,
        &view,
        &format!("{password}.disabled = false; 'ok'"),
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

    // The shadow root's password field counts as shown once a sign-in
    // happened in it: removing the one in the document reports nothing gone,
    // removing the shadow form does.
    open(fixture_url("sign-in-variants.html"));
    let (shared, tab_id) = (context.clone(), tab.clone());
    run_on_worker(runtime, run_loop, async move {
        let text = shared.snapshot(&tab_id).await.unwrap().text;
        let field = |name: &str| {
            let line = text.lines().find(|line| line.contains(name));
            ref_of(line.unwrap()).to_owned()
        };
        let email = field("\"Shadow email\"");
        let secret = field("\"Shadow password\"");
        shared
            .fill(&tab_id, &email, "shadow@example.com")
            .await
            .unwrap();
        shared.fill(&tab_id, &secret, "shadow1").await.unwrap();
        shared
            .press(&tab_id, Some(&secret), &"Enter".parse::<Chord>().unwrap())
            .await
            .unwrap();
    });
    next(run_loop, &mut logins).expect("the shadow sign-in was reported");
    while next_form(run_loop, &mut logins).is_some() {}
    eval(
        run_loop,
        &view,
        "document.querySelectorAll('[form=outside]').forEach(field => field.remove()); 'ok'",
    );
    assert!(
        next_form(run_loop, &mut logins).is_none_or(|(_, form)| form.password_field),
        "the shadow root's password field still shows"
    );
    eval(
        run_loop,
        &view,
        "document.querySelector('shadow-login').shadowRoot.querySelector('form').remove(); 'ok'",
    );
    let (_, shadow_gone) =
        next_form(run_loop, &mut logins).expect("the shadow form was reported gone");
    assert!(!shadow_gone.password_field);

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
    open(format!("{site}/sandboxed"));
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
    assert!(view.window().is_none(), "the tab stays unparented");
    println!("sign_in_reports_without_a_window passed");
}
