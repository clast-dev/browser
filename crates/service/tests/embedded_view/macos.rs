use std::future::Future;
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use block2::RcBlock;
use clast_browser_engine_fake::FakeEngine;
use clast_browser_sdk::{
    Area, Client, ErrorCode, Event, FindBy, Gesture, InputPath, Level, LoadState, NetworkFilter,
    Notice, Origin, Snapshot, SnapshotScope, Step, Subscription, Tab, Target, Unit, UploadSource,
    WorkspaceEngine, WorkspaceGrant, WorkspaceOptions, new_action_id,
};
use clast_browser_service::Service;
use clast_browser_view::{AppKitHost, Bounds, ViewEvent, ViewHost, ViewNavigation};
use objc2::rc::{Retained, autoreleasepool};
use objc2::runtime::AnyObject;
use objc2::{MainThreadMarker, MainThreadOnly};
use objc2_app_kit::{
    NSApplication, NSBackingStoreType, NSEvent, NSEventModifierFlags, NSEventType, NSScreen,
    NSView, NSWindow, NSWindowStyleMask,
};
use objc2_foundation::{NSDate, NSError, NSPoint, NSRect, NSRunLoop, NSSize, NSString};
use objc2_web_kit::WKWebView;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::TcpListener;
use tokio::sync::broadcast::error::RecvError;

const FIRST: &str = "data:text/html,%3Ctitle%3EFirst%3C/title%3E%3Ch1%3EFirst%20document%3C/h1%3E";
const SECOND: &str =
    "data:text/html,%3Ctitle%3ESecond%3C/title%3E%3Ch1%3ESecond%20document%3C/h1%3E";
/// An upper-casing field, and the last keydown the page saw.
const KEYS_PAGE: &str = concat!(
    "data:text/html,%3Ctitle%3EKeys%3C%2Ftitle%3E%3Cinput%20aria-label%3D%22Name%22%20",
    "value%3D%22old%22%20oninput%3D%22this.value%20%3D%20this.value.toUpperCase%28%29%22%3E",
    "%3Cp%20id%3D%22k%22%3E%3C%2Fp%3E%3Cscript%3EaddEventListener%28%22keydown%22%2C%20",
    "%28e%29%20%3D%3E%20%7B%20k.textContent%20%3D%20e.isTrusted%20%2B%20%22%20%22%20%2B%20",
    "e.key%3B%20%7D%29%3B%3C%2Fscript%3E",
);
const PICK_PAGE: &str = concat!(
    "data:text/html,%3Cbutton%20style%3D%22position%3Aabsolute%3Btop%3A20px%3B",
    "left%3A20px%3Bwidth%3A100px%3Bheight%3A50px%22%3EPick%20me%3C%2Fbutton%3E",
);
const FRAME: Bounds = Bounds {
    x: 12.0,
    y: 16.0,
    width: 420.0,
    height: 290.0,
};

pub(super) fn run() {
    let mtm = MainThreadMarker::new().unwrap();
    let application = NSApplication::sharedApplication(mtm);
    application.finishLaunching();
    let runtime = tokio::runtime::Runtime::new().unwrap();
    let daemon = runtime.block_on(Daemon::start());
    let grant = runtime.block_on(daemon.workspace());
    // The app's own connections use the host token.
    let token = grant.host_token.clone();
    // With its files asked through the service, which its loss ends too.
    let connect = AppKitHost::connect_for_agents(mtm, daemon.socket(), &token, None, None);
    let mut host = drive(&runtime, connect).unwrap();
    let mut events = host.take_view_events().unwrap();
    assert_eq!(events.try_recv(), Ok(ViewEvent::Attached));
    let mut clients = drive(&runtime, Clients::connect(daemon.socket(), &grant));
    assert_eq!(events.try_recv(), Ok(ViewEvent::Ready(clients.tab.clone())));
    let window = test_window(mtm, NSWindowStyleMask::Titled);
    let parent = window.contentView().unwrap();
    // After missed `Ready` events: a view in no window is parked, and the
    // app still mounts it from there.
    host.park_unmounted().unwrap();
    // `select_tab` succeeds only for a view in a window, here the
    // backstage; a view in none would answer `view_not_mounted`.
    drive(&runtime, clients.agent.select_tab(&clients.tab)).unwrap();
    host.mount(&clients.tab, &parent, FRAME).unwrap();
    assert_eq!(parent.subviews().count(), 1);
    // A mounted view stays where the app put it.
    host.park_unmounted().unwrap();
    assert_eq!(
        parent.subviews().count(),
        1,
        "parking left the mounted view"
    );
    resize_focus_inspect_and_detach(&host, &clients.tab, &window, &parent, &daemon);
    viewport_follows_the_tab(&runtime, &mut clients, &host, &parent);

    let revision = drive(
        &runtime,
        embedded_tab_navigates_through_the_sdk(&mut clients),
    );
    {
        let visible = parent
            .subviews()
            .firstObject()
            .unwrap()
            .downcast::<WKWebView>()
            .unwrap();
        // SAFETY: the fixture owns the AppKit thread.
        assert_eq!(unsafe { visible.title() }.unwrap().to_string(), "Second");
    }
    let actions = host.agent_actions(&clients.tab);
    assert!(
        actions
            .iter()
            .any(|a| a.action == "Go to data:text/html" && a.failure.is_none()),
        "the action log records the agent's navigation: {actions:?}"
    );
    println!("embedded_tab_navigates_through_the_sdk passed");
    let revision = two_clients_keep_the_same_tab_across_view_sleep(
        &runtime,
        &mut clients,
        &host,
        &parent,
        revision,
    );
    println!("two_clients_keep_the_same_tab_across_view_sleep passed");

    assert_eq!(events.try_recv(), Ok(ViewEvent::Slept(clients.tab.clone())));
    assert_eq!(events.try_recv(), Ok(ViewEvent::Ready(clients.tab.clone())));
    host.mount(&clients.tab, &parent, FRAME).unwrap();
    assert_eq!(parent.subviews().count(), 1);
    assert_eq!(
        parent.subviews().firstObject().unwrap().frame().size,
        NSSize::new(393.0, 852.0),
        "the tab keeps its viewport through navigation and sleep"
    );
    drive(&runtime, clients.agent.set_viewport(&clients.tab, None)).unwrap();
    assert_eq!(
        parent.subviews().firstObject().unwrap().frame().size,
        NSSize::new(FRAME.width, FRAME.height)
    );
    println!("agent_wake_notifies_app_to_remount passed");
    let mut pick_events = drive(&runtime, async {
        let events = Client::connect(daemon.socket(), &token)
            .await
            .unwrap()
            .subscribe()
            .await
            .unwrap();
        clients.app.pick_start(&clients.tab).await.unwrap();
        events
    });
    drop(host);
    drive(&runtime, async {
        clients.wait_for_host_loss(revision).await;
        assert_eq!(events.recv().await, Err(RecvError::Closed));
    });
    assert_eq!(
        parent.subviews().count(),
        0,
        "host loss detaches the native view"
    );
    let replacement = AppKitHost::connect(mtm, daemon.socket(), &token);
    let mut host = drive(
        &runtime,
        two_clients_keep_the_same_tab_across_host_loss(&mut clients, revision, replacement),
    );
    drive(
        &runtime,
        sdk_pick_settles_across_reattach(&mut clients, &mut pick_events),
    );
    let mut events = host.take_view_events().unwrap();
    assert_eq!(events.try_recv(), Ok(ViewEvent::Attached));
    assert_eq!(events.try_recv(), Ok(ViewEvent::Ready(clients.tab.clone())));
    host.mount(&clients.tab, &parent, FRAME).unwrap();
    drive(&runtime, clients.app.close_tab(&clients.tab)).unwrap();
    assert_eq!(parent.subviews().count(), 0);
    println!("two_clients_keep_the_same_tab_across_host_loss passed");
    drive(
        &runtime,
        embedded_tab_history_works_through_the_sdk(&mut clients),
    );
    // A sweep that found the tab idle before the agent's input leaves it;
    // one that did so after puts the parked view to sleep.
    let found_idle = Instant::now();
    let tab = drive(&runtime, input_reaches_an_unmounted_view(&mut clients));
    let slept = |found_idle| {
        let sleep = host.sleep_if_idle(&tab, found_idle, |_| true);
        drive(&runtime, sleep).unwrap()
    };
    assert!(!slept(found_idle), "an agent acted since");
    assert!(slept(Instant::now()));
    drive(&runtime, clients.app.close_tab(&tab)).unwrap();
    println!("idle_sleep_spares_a_tab_an_agent_just_used passed");
    let tab = drive(&runtime, input_reaches_an_unmounted_view(&mut clients));
    host.mount(&tab, &parent, FRAME).unwrap();
    drive(
        &runtime,
        sdk_press_and_fill_reach_the_hosted_view(&mut clients, &tab),
    );
    println!("sdk_press_and_fill_reach_the_hosted_view passed");
    let tab = drive(&runtime, clients.app.open_tab(Some(&pointer_page()))).unwrap();
    host.mount(&tab, &parent, FRAME).unwrap();
    drive(
        &runtime,
        sdk_pointer_reaches_the_hosted_view(&mut clients, &tab),
    );
    println!("sdk_pointer_reaches_the_hosted_view passed");
    let tab = drive(
        &runtime,
        clients.app.open_tab(Some(&fixture_page("workflow.html"))),
    )
    .unwrap();
    host.mount(&tab, &parent, FRAME).unwrap();
    drive(
        &runtime,
        sdk_selector_workflow_runs_on_the_hosted_view(&mut clients, &tab),
    );
    println!("sdk_selector_workflow_runs_on_the_hosted_view passed");
    let tab = drive(
        &runtime,
        clients.app.open_tab(Some(&fixture_page("controls.html"))),
    )
    .unwrap();
    host.mount(&tab, &parent, FRAME).unwrap();
    drive(
        &runtime,
        sdk_select_option_reaches_the_hosted_view(&mut clients, &tab),
    );
    let tab = drive(
        &runtime,
        clients.app.open_tab(Some(&fixture_page("controls.html"))),
    )
    .unwrap();
    host.mount(&tab, &parent, FRAME).unwrap();
    drive(
        &runtime,
        sdk_upload_at_the_size_limit_reaches_the_hosted_view(&mut clients, &tab),
    );
    drive(&runtime, clients.app.close_tab(&tab)).unwrap();
    println!("sdk_upload_at_the_size_limit_reaches_the_hosted_view passed");
    let tab = drive(
        &runtime,
        clients
            .app
            .open_tab(Some(&fixture_page("parity/password.html"))),
    )
    .unwrap();
    host.mount(&tab, &parent, FRAME).unwrap();
    drive(
        &runtime,
        sdk_fill_never_returns_a_password(&mut clients, &tab),
    );
    println!("sdk_fill_never_returns_a_password passed");
    println!("sdk_select_option_reaches_the_hosted_view passed");
    let tab = drive(
        &runtime,
        clients.app.open_tab(Some(&fixture_page("inspect.html"))),
    )
    .unwrap();
    host.mount(&tab, &parent, FRAME).unwrap();
    drive(
        &runtime,
        sdk_inspect_reads_the_hosted_view(&mut clients, &tab),
    );
    println!("sdk_inspect_reads_the_hosted_view passed");
    let tab = drive(
        &runtime,
        clients.app.open_tab(Some(&fixture_page("dialogs.html"))),
    )
    .unwrap();
    host.mount(&tab, &parent, FRAME).unwrap();
    drive(
        &runtime,
        sdk_answer_dialog_reaches_the_hosted_view(&mut clients, &tab),
    );
    println!("sdk_answer_dialog_reaches_the_hosted_view passed");
    let tab = drive(
        &runtime,
        clients.app.open_tab(Some(&fixture_page("console.html"))),
    )
    .unwrap();
    drive(
        &runtime,
        sdk_console_reads_the_hosted_view(&mut clients, &tab, 0),
    );
    host.mount(&tab, &parent, FRAME).unwrap();
    drive(&runtime, async {
        let steps = serde_json::json!([
            { "step": "fill", "selector": "input", "text": "hunter 2&2" },
            { "step": "click", "selector": "#keep" },
        ]);
        let steps: Vec<Step> = serde_json::from_value(steps).unwrap();
        let report = clients
            .agent
            .automation()
            .workflow(&tab, steps)
            .await
            .unwrap();
        assert_eq!(report.failed, None, "{report:?}");
    });
    // Sleep keeps what the tab logged, and waking the page adds to it. What
    // was typed before it stays hidden.
    drive(&runtime, host.sleep(&tab)).unwrap();
    drive(&runtime, async {
        let asleep = clients
            .agent
            .inspect()
            .console(&tab, None)
            .await
            .unwrap()
            .messages;
        assert_eq!(asleep.last().unwrap().text.text, "kept [secret]");
        let sent = sdk_requests(&mut clients, &tab).await;
        assert_eq!(sent, [fixture_page("console.html")]);
        clients.agent.snapshot(&tab).await.unwrap();
        sdk_console_reads_the_hosted_view(&mut clients, &tab, asleep.len()).await;
        let awake = clients
            .agent
            .inspect()
            .console(&tab, None)
            .await
            .unwrap()
            .messages;
        assert_eq!(awake[..asleep.len()], asleep);
        let again = &awake[asleep.len()..];
        assert!(
            again.iter().any(|m| m.text.text == "kept [secret]"),
            "{again:?}"
        );
        assert_eq!(sdk_requests(&mut clients, &tab).await.len(), 2);
        clients.app.close_tab(&tab).await.unwrap();
    });
    println!("sdk_console_reads_the_hosted_view passed");
    let tab = drive(
        &runtime,
        clients.app.open_tab(Some(&fixture_page("dialogs.html"))),
    )
    .unwrap();
    host.mount(&tab, &parent, FRAME).unwrap();
    drive(
        &runtime,
        a_dialog_before_the_input_refuses_the_click(&mut clients, &tab),
    );
    println!("a_dialog_before_the_input_refuses_the_click passed");
    drive(
        &runtime,
        a_hosted_open_onto_a_dialog_keeps_the_tab(&mut clients),
    );
    println!("a_hosted_open_onto_a_dialog_keeps_the_tab passed");
    // A view woken for a call reopens onto its dialog: the call that woke
    // it is refused, not reported as having opened the dialog.
    let tab = drive(
        &runtime,
        clients
            .app
            .open_tab(Some(&fixture_page("dialog-on-load.html"))),
    )
    .expect("the open succeeds");
    host.mount(&tab, &parent, FRAME).unwrap();
    drive(&runtime, clients.agent.answer_dialog(&tab, true, None)).unwrap();
    drive(&runtime, host.sleep(&tab)).unwrap();
    drive(&runtime, async {
        let refused = clients.agent.snapshot(&tab).await.unwrap_err();
        assert!(
            !matches!(refused, clast_browser_sdk::Error::DialogOpened(_)),
            "the snapshot never ran: {refused}"
        );
        assert_eq!(refused.code(), Some(ErrorCode::DialogOpen), "{refused}");
        assert!(refused.to_string().contains("loading"), "{refused}");
        clients.agent.answer_dialog(&tab, true, None).await.unwrap();
        let page = clients.agent.snapshot(&tab).await.unwrap().content.text;
        assert!(page.contains("loaded"), "{page}");
        clients.app.close_tab(&tab).await.unwrap();
    });
    println!("a_view_woken_onto_a_dialog_refuses_the_call passed");
    let shot_window = test_window(mtm, NSWindowStyleMask::Titled);
    shot_window.center();
    if let Some(screen) = NSScreen::screens(mtm)
        .to_vec()
        .into_iter()
        .find(|screen| screen.backingScaleFactor() > 1.0)
    {
        let display = screen.visibleFrame();
        let mut frame = shot_window.frame();
        frame.origin.x = display.origin.x + (display.size.width - frame.size.width) / 2.0;
        frame.origin.y = display.origin.y + (display.size.height - frame.size.height) / 2.0;
        shot_window.setFrame_display(frame, true);
    }
    shot_window.orderFrontRegardless();
    let shot_parent = shot_window.contentView().unwrap();
    let tab = drive(&runtime, clients.app.open_tab(Some(&pointer_page()))).unwrap();
    host.mount(&tab, &shot_parent, FRAME).unwrap();
    let (host, board) = sdk_pointer_refuses_pre_reattach_observation(
        &runtime,
        &daemon,
        &token,
        host,
        &shot_parent,
        &mut clients.agent,
        &tab,
    );
    let view = shot_parent
        .subviews()
        .firstObject()
        .unwrap()
        .downcast::<WKWebView>()
        .unwrap();
    let board = drive(
        &runtime,
        sdk_element_screenshot_maps_to_pointer(&mut clients, &tab, board),
    );
    evaluate(
        &view,
        "document.querySelector('#board').style.width = '280px'",
    );
    drive(
        &runtime,
        stale_screenshot_refuses_pointer(&mut clients, &tab, board),
    );
    println!(
        "sdk_element_screenshot_maps_to_pointer passed at backing scale {}",
        shot_window.backingScaleFactor()
    );
    shot_window.close();
    let tab = drive(
        &runtime,
        clients.app.open_tab(Some(&fixture_page("full-page.html"))),
    )
    .unwrap();
    host.mount(&tab, &parent, FRAME).unwrap();
    drive(
        &runtime,
        sdk_full_page_screenshot_reaches_below_the_view(&mut clients, &tab),
    );
    println!("sdk_full_page_screenshot_reaches_below_the_view passed");
    let tab = drive(
        &runtime,
        clients.app.open_tab(Some(&fixture_page("drag.html"))),
    )
    .unwrap();
    host.mount(&tab, &parent, FRAME).unwrap();
    drive(&runtime, sdk_html_drag_drops_or_stops(&mut clients, &tab));
    println!("sdk_html_drag_drops_or_stops passed");
    let tab = drive(&runtime, clients.app.open_tab(Some(&pointer_page()))).unwrap();
    host.mount(&tab, &parent, FRAME).unwrap();
    drive(
        &runtime,
        sdk_pointer_holds_release(&mut clients, &tab, daemon.socket(), &grant.token),
    );
    println!("sdk_pointer_holds_release passed");
    pointer_hold_expires_in_the_native_view(mtm, &runtime);
    drive(&runtime, async {
        let board = pointer_board(&mut clients.agent, &tab).await;
        pointer_at(
            &mut clients.agent,
            &tab,
            &board,
            Gesture::Down { x: 30.0, y: 40.0 },
        )
        .await;
        pointer_at(
            &mut clients.agent,
            &tab,
            &board,
            Gesture::Move { x: 90.0, y: 140.0 },
        )
        .await;
    });
    host.unmount(&tab).unwrap();
    drive(&runtime, async {
        wait_for_rect(&mut clients.agent, &tab, [30.0, 40.0, 90.0, 140.0]).await;
    });
    host.mount(&tab, &parent, FRAME).unwrap();
    drive(&runtime, async {
        let board = pointer_board(&mut clients.agent, &tab).await;
        let error = clients
            .agent
            .pointer(
                &tab,
                &board,
                Gesture::Move { x: 72.0, y: 112.0 },
                Origin::Content,
                Unit::Px,
            )
            .await
            .unwrap_err();
        assert_eq!(error.code(), Some(ErrorCode::Interrupted), "{error}");
        assert!(error.to_string().contains("input: native"), "{error}");
        pointer_at(
            &mut clients.agent,
            &tab,
            &board,
            Gesture::Down { x: 50.0, y: 50.0 },
        )
        .await;
        pointer_at(
            &mut clients.agent,
            &tab,
            &board,
            Gesture::Up { x: 80.0, y: 80.0 },
        )
        .await;
        clients.app.close_tab(&tab).await.unwrap();
    });
    println!("unmount_releases_the_hosted_pointer passed");
    drive(
        &runtime,
        slow_navigation_does_not_block_another_tab(&daemon, &token, &mut clients),
    );
    println!("slow_navigation_does_not_block_another_tab passed");
    drive(
        &runtime,
        sdk_stop_interrupts_a_hosted_load(&daemon, &token, &mut clients),
    );
    drive(
        &runtime,
        a_close_ends_a_load_that_hangs(&daemon, &token, &host, &mut clients),
    );
    println!("a_close_ends_a_load_that_hangs passed");
    drive(
        &runtime,
        an_open_cut_off_by_its_client_leaves_no_hosted_tab(&daemon, &token, &mut clients),
    );
    println!("an_open_cut_off_by_its_client_leaves_no_hosted_tab passed");
    // Use the picker fixture's window setup so the synthesized first click
    // reaches WebKit even when this test app is not active.
    let input_window = test_window(mtm, NSWindowStyleMask::Borderless);
    input_window.center();
    page_initiated_navigation_reaches_the_sdk(
        &runtime,
        &daemon,
        &token,
        &host,
        &input_window,
        &mut clients,
    );
    sdk_picker_delivers_native_input(
        &runtime,
        &daemon,
        &token,
        &host,
        &input_window,
        &mut clients,
    );
    sdk_pick_settles_when_hosted_view_sleeps(&runtime, &daemon, &token, &host, &input_window);
    sleep_captures_the_page_after_a_held_tab_navigates(&runtime, &host, &parent, &mut clients);
    app_navigations_are_the_persons_in_history(&runtime, &daemon, &host, &parent, &mut clients);
    input_window.close();
    window.close();
}

fn sleep_captures_the_page_after_a_held_tab_navigates(
    runtime: &tokio::runtime::Runtime,
    host: &AppKitHost,
    parent: &NSView,
    clients: &mut Clients,
) {
    let tab = drive(runtime, async {
        let tab = clients.app.open_tab(Some(FIRST)).await.unwrap();
        clients.app.browser().take_over(&tab).await.unwrap();
        tab
    });
    host.mount(&tab, parent, FRAME).unwrap();

    drive(runtime, async {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/slow", listener.local_addr().unwrap());
        let (navigation, still) = tokio::join!(
            host.navigate_view(&tab, ViewNavigation::Address(url.clone())),
            async {
                let mut stream = accept_held_request(&listener).await;
                let sleep = host.sleep(&tab);
                tokio::pin!(sleep);
                assert!(
                    tokio::time::timeout(Duration::from_secs(1), &mut sleep)
                        .await
                        .is_err(),
                    "sleep finished while the held tab was still navigating"
                );
                stream.get_mut()
                    .write_all(b"HTTP/1.1 200 OK\r\nContent-Type: text/html\r\nContent-Length: 4\r\nConnection: close\r\n\r\nSlow")
                    .await.unwrap();
                sleep.await
            }
        );
        navigation.unwrap();
        assert!(still.unwrap().starts_with(b"\x89PNG\r\n\x1a\n"));
        assert_eq!(clients.agent.tab_info(&tab).await.unwrap().url, url);
        clients.app.close_tab(&tab).await.unwrap();
    });
    println!("sleep_captures_the_page_after_a_held_tab_navigates passed");
}

/// #118: a navigation the app starts in a hosted view is the person's in
/// history even on a tab an agent opened and nobody holds; an agent's own
/// navigation stays the agent's, so it is not recorded by default. That
/// holds after an app Back between same-URL `pushState` entries, which
/// commits nothing.
fn app_navigations_are_the_persons_in_history(
    runtime: &tokio::runtime::Runtime,
    daemon: &Daemon,
    host: &AppKitHost,
    parent: &NSView,
    clients: &mut Clients,
) {
    let (tab, origin, server) = drive(runtime, async {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let origin = format!("http://{}", listener.local_addr().unwrap());
        let server = runtime.spawn(async move {
            while let Ok((stream, _)) = listener.accept().await {
                tokio::spawn(serve_navigation_fixture(stream));
            }
        });
        let opened = format!("{origin}/linked?opened");
        let tab = clients.agent.open_tab(Some(&opened)).await.unwrap();
        (tab, origin, server)
    });
    host.mount(&tab, parent, FRAME).unwrap();
    let view = parent
        .subviews()
        .lastObject()
        .unwrap()
        .downcast::<WKWebView>()
        .unwrap();
    let persons_page = format!("{origin}/first");
    drive(
        runtime,
        host.navigate_view(&tab, ViewNavigation::Address(persons_page.clone())),
    )
    .unwrap();
    evaluate(&view, "history.pushState({}, '', location.href)");
    evaluate(&view, "history.pushState({}, '', location.href)");
    drive(runtime, host.navigate_view(&tab, ViewNavigation::Back)).unwrap();
    drive(runtime, async {
        let mut owner = daemon.owner().await;
        let agents_page = format!("{origin}/redirected?agent");
        clients.agent.navigate(&tab, &agents_page).await.unwrap();
        // A later person entry orders the agent's commit before the read.
        let last = format!("{origin}/linked?person");
        host.navigate_view(&tab, ViewNavigation::Address(last.clone()))
            .await
            .unwrap();
        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        let entries = loop {
            let entries = owner.browser().history(None, None).await.unwrap();
            if entries.iter().any(|e| e.url == last) {
                break entries;
            }
            assert!(
                tokio::time::Instant::now() < deadline,
                "no person entry in {entries:?}"
            );
            tokio::time::sleep(Duration::from_millis(50)).await;
        };
        let person = entries.iter().find(|e| e.url == persons_page).unwrap();
        assert_eq!(person.agent, None);
        assert!(
            entries.iter().all(|e| e.url != agents_page),
            "the agent's navigation was recorded: {entries:?}"
        );
        clients.app.close_tab(&tab).await.unwrap();
    });
    server.abort();
    println!("app_navigations_are_the_persons_in_history passed");
}

async fn sdk_pick_settles_across_reattach(clients: &mut Clients, events: &mut Subscription) {
    let cancelled = Event::PickCancelled {
        tab: clients.tab.0.clone(),
    };
    assert_eq!(next_pick_event(events).await, cancelled);
    clients.app.pick_start(&clients.tab).await.unwrap();
    clients.app.pick_cancel(&clients.tab).await.unwrap();
    assert_eq!(next_pick_event(events).await, cancelled);
    println!("sdk_pick_settles_across_reattach passed");
}

fn sdk_pick_settles_when_hosted_view_sleeps(
    runtime: &tokio::runtime::Runtime,
    daemon: &Daemon,
    token: &str,
    host: &AppKitHost,
    window: &NSWindow,
) {
    let (mut client, tab, mut events) = drive(runtime, async {
        let mut client = Client::connect(daemon.socket(), token).await.unwrap();
        let tab = client.open_tab(Some(PICK_PAGE)).await.unwrap();
        let events = Client::connect(daemon.socket(), token)
            .await
            .unwrap()
            .subscribe()
            .await
            .unwrap();
        client.pick_start(&tab).await.unwrap();
        (client, tab, events)
    });
    host.mount(&tab, &window.contentView().unwrap(), FRAME)
        .unwrap();
    drive(runtime, host.sleep(&tab)).unwrap();
    drive(runtime, async {
        assert!(matches!(next_pick_event(&mut events).await,
            Event::PickCancelled { tab: id } if id == tab.0));
        client.close_tab(&tab).await.unwrap();
    });
    println!("sdk_pick_settles_when_hosted_view_sleeps passed");
}

/// #189: agents act in a tab the app does not show. Returns that tab.
async fn input_reaches_an_unmounted_view(clients: &mut Clients) -> Tab {
    let tab = clients.app.open_tab(Some(KEYS_PAGE)).await.unwrap();
    let snapshot = clients.agent.snapshot(&tab).await.unwrap().content.text;
    let field = snapshot
        .lines()
        .find(|line| line.contains("textbox \"Name\""))
        .and_then(|line| line.split_once("[ref="))
        .and_then(|(_, rest)| rest.split_once(']'))
        .map(|(r, _)| r.to_owned())
        .unwrap_or_else(|| panic!("no Name field: {snapshot}"));
    clients.agent.click(&tab, &field).await.unwrap();
    clients.agent.press(&tab, None, "a").await.unwrap();
    let page = clients.agent.snapshot(&tab).await.unwrap().content.text;
    assert!(page.contains("true a"), "a trusted key arrived: {page}");
    println!("input_reaches_an_unmounted_view passed");
    tab
}

/// The real host declares `press` and `fill` and runs them on its view.
async fn sdk_press_and_fill_reach_the_hosted_view(clients: &mut Clients, tab: &Tab) {
    let tab = tab.clone();
    let snapshot = clients.agent.snapshot(&tab).await.unwrap();
    let field = snapshot
        .content
        .text
        .lines()
        .find(|line| line.contains("textbox \"Name\""))
        .and_then(|line| line.split_once("[ref="))
        .and_then(|(_, rest)| rest.split_once(']'))
        .map(|(r, _)| r.to_owned())
        .unwrap_or_else(|| panic!("no Name field: {}", snapshot.content.text));
    let value = clients.agent.fill(&tab, &field, "abc").await.unwrap();
    assert_eq!(value.text, "ABC", "the page's value, read back");
    clients
        .agent
        .press(&tab, Some(&field), "Enter")
        .await
        .unwrap();
    let after = clients.agent.snapshot(&tab).await.unwrap();
    assert!(
        after.content.text.contains("true Enter"),
        "{}",
        after.content.text
    );
    clients.app.close_tab(&tab).await.unwrap();
}

/// #148: what the SDK receives from `fill` on a hosted WebKit tab never
/// holds the person's password, even when the page refuses the edit, while
/// an ordinary field still reads back.
async fn sdk_fill_never_returns_a_password(clients: &mut Clients, tab: &Tab) {
    let snapshot = clients.agent.snapshot(tab).await.unwrap().content.text;
    let field = |name: &str| {
        snapshot
            .lines()
            .find(|line| line.contains(&format!("\"{name}\"")))
            .and_then(|line| line.split_once("[ref="))
            .and_then(|(_, rest)| rest.split_once(']'))
            .map(|(r, _)| r.to_owned())
            .unwrap_or_else(|| panic!("no {name} field: {snapshot}"))
    };
    for name in ["Kept password", "Focus password", "Shown password"] {
        let value = clients.agent.fill(tab, &field(name), "x").await.unwrap();
        assert_eq!(value.text, "", "{name}");
    }
    let value = clients.agent.fill(tab, &field("Nickname"), "Ada").await;
    assert_eq!(value.unwrap().text, "Ada");
    clients.app.close_tab(tab).await.unwrap();
}

/// #201: an element by ref and by selector, with the service's role
/// candidate and redaction, and a selector of the reply in a workflow.
async fn sdk_inspect_reads_the_hosted_view(clients: &mut Clients, tab: &Tab) {
    let agent = &mut clients.agent;
    let snapshot = agent.snapshot(tab).await.unwrap().content.text;
    let buy = snapshot
        .lines()
        .find(|line| line.contains("\"Buy now\""))
        .and_then(|line| line.split_once("[ref="))
        .and_then(|(_, rest)| rest.split_once(']'))
        .map(|(r, _)| r.to_owned())
        .unwrap_or_else(|| panic!("no Buy now button: {snapshot}"));
    let by_ref = agent
        .inspect()
        .element(tab, Target::Ref(buy), None, None)
        .await;
    let by_selector = Target::Selector("button".into());
    let by_selector = agent.inspect().element(tab, by_selector, None, None).await;
    let (by_ref, by_selector) = (by_ref.unwrap(), by_selector.unwrap());
    assert_eq!(by_ref.candidates, by_selector.candidates);
    assert_eq!(by_ref.html, by_selector.html);
    let role = FindBy::Role {
        role: "button".into(),
        name: "Buy now".into(),
    };
    assert!(by_ref.candidates.iter().any(|c| c.by == role));
    let FindBy::TestId { selector } = &by_ref.candidates[0].by else {
        panic!("{:?}", by_ref.candidates)
    };
    let click = Step::Click {
        target: Target::Selector(selector.clone()),
    };
    assert_eq!(
        agent
            .automation()
            .workflow(tab, [click])
            .await
            .unwrap()
            .failed,
        None
    );

    let page = Target::Selector("html".into());
    let page = agent
        .inspect()
        .element(tab, page, Some(20), Some(1 << 18))
        .await;
    let page = page.unwrap().html;
    assert!(!page.contains("fixture-"), "{page}");
    assert!(page.contains("/p/2?token=[redacted]"), "{page}");
    let invalid = Target::Selector("a[".into());
    let invalid = agent
        .inspect()
        .element(tab, invalid, None, None)
        .await
        .unwrap_err();
    assert_eq!(invalid.code(), Some(ErrorCode::BadRequest));
    clients.app.close_tab(tab).await.unwrap();
}

/// #947: the real host declares `select_option` and `paste`, so they reach
/// the view instead of failing as unsupported.
async fn sdk_select_option_reaches_the_hosted_view(clients: &mut Clients, tab: &Tab) {
    let snapshot = clients.agent.snapshot(tab).await.unwrap().content.text;
    let size = snapshot
        .lines()
        .find(|line| line.contains("\"Size\""))
        .and_then(|line| line.split_once("[ref="))
        .and_then(|(_, rest)| rest.split_once(']'))
        .map(|(r, _)| r.to_owned())
        .unwrap_or_else(|| panic!("no Size select: {snapshot}"));
    let (value, label) = clients
        .agent
        .select_option(tab, &size, "Medium")
        .await
        .unwrap();
    assert_eq!((value.text.as_str(), label.text.as_str()), ("m", "Medium"));
    let (value, label) = clients.agent.select_option(tab, &size, "s").await.unwrap();
    assert_eq!((value.text.as_str(), label.text.as_str()), ("s", "Small"));
    let error = clients
        .agent
        .select_option(tab, &size, "Nope")
        .await
        .unwrap_err();
    assert_eq!(error.code(), Some(ErrorCode::NotInteractable), "{error}");
    let note = snapshot
        .lines()
        .find(|line| line.contains("textbox \"Note\""))
        .and_then(|line| line.split_once("[ref="))
        .and_then(|(_, rest)| rest.split_once(']'))
        .map(|(r, _)| r.to_owned())
        .unwrap_or_else(|| panic!("no Note field: {snapshot}"));
    clients.agent.paste(tab, Some(&note), "hi").await.unwrap();
    let after = clients.agent.snapshot(tab).await.unwrap().content.text;
    assert!(
        after.contains("input m change m input s change s synthetic paste hi insertText"),
        "{after}"
    );
    assert!(
        after.contains(&format!("textbox \"Note\" [ref={note}]: \"hi\"")),
        "{after}"
    );
    clients.app.close_tab(tab).await.unwrap();
}

/// #190: a file at the 50 MB limit reaches a file input whole, with its name
/// and type; two files for an input that takes one are refused.
async fn sdk_upload_at_the_size_limit_reaches_the_hosted_view(clients: &mut Clients, tab: &Tab) {
    let snapshot = clients.agent.snapshot(tab).await.unwrap().content.text;
    let doc = snapshot
        .lines()
        .find(|line| line.contains("\"Doc\""))
        .and_then(|line| line.split_once("[ref="))
        .and_then(|(_, rest)| rest.split_once(']'))
        .map(|(r, _)| r.to_owned())
        .unwrap_or_else(|| panic!("no Doc input: {snapshot}"));
    let size = clast_browser_sdk::MAX_UPLOAD_BYTES;
    let bytes: Vec<u8> = (0..size).map(|i| (i % 251) as u8).collect();
    let sum = bytes
        .iter()
        .fold(0u64, |s, &b| (s + u64::from(b)) % 1_000_000_007);
    let file = |name: &str, bytes: Vec<u8>| UploadSource {
        name: name.into(),
        mime: "application/zip".into(),
        bytes,
    };
    let started = std::time::Instant::now();
    clients
        .agent
        .upload(tab, &doc, &[file("limit.zip", bytes)])
        .await
        .unwrap();
    println!("uploaded {size} bytes in {:?}", started.elapsed());
    let want = format!("input doc limit.zip:{size}:application/zip:{sum}");
    let deadline = std::time::Instant::now() + Duration::from_secs(20);
    loop {
        let page = clients.agent.snapshot(tab).await.unwrap().content.text;
        if page.contains(&want) {
            break;
        }
        assert!(std::time::Instant::now() < deadline, "{page}");
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    let two = [file("a", vec![1]), file("b", vec![2])];
    let error = clients.agent.upload(tab, &doc, &two).await.unwrap_err();
    assert_eq!(error.code(), Some(ErrorCode::NotInteractable), "{error}");
}

/// #957: a page's prompt reaches the agent through the real host, blocks
/// the tab until answered, and takes the answer.
async fn sdk_answer_dialog_reaches_the_hosted_view(clients: &mut Clients, tab: &Tab) {
    let snapshot = clients.agent.snapshot(tab).await.unwrap().content.text;
    let name = snapshot
        .lines()
        .find(|line| line.contains("button \"Name\""))
        .and_then(|line| line.split_once("[ref="))
        .and_then(|(_, rest)| rest.split_once(']'))
        .map(|(r, _)| r.to_owned())
        .unwrap_or_else(|| panic!("no Name button: {snapshot}"));
    let error = clients.agent.click(tab, &name).await.unwrap_err();
    let clast_browser_sdk::Error::DialogOpened(dialog) = &error else {
        panic!("expected DialogOpened, got {error}");
    };
    assert_eq!(dialog.message.text, "Your name?");
    assert_eq!(
        dialog.default_prompt.as_ref().map(|p| p.text.as_str()),
        Some("anon")
    );
    let refused = clients.agent.snapshot(tab).await.unwrap_err();
    assert_eq!(refused.code(), Some(ErrorCode::DialogOpen), "{refused}");
    clients
        .agent
        .answer_dialog(tab, true, Some("Ada"))
        .await
        .unwrap();
    let after = clients.agent.snapshot(tab).await.unwrap().content.text;
    assert!(after.contains("prompt Ada"), "{after}");
    let none = clients
        .agent
        .answer_dialog(tab, false, None)
        .await
        .unwrap_err();
    assert_eq!(none.code(), Some(ErrorCode::NoDialog), "{none}");
    clients.app.close_tab(tab).await.unwrap();
}

/// The addresses the tab asked for.
async fn sdk_requests(clients: &mut Clients, tab: &Tab) -> Vec<String> {
    let log = clients
        .agent
        .inspect()
        .network(tab, Default::default())
        .await;
    log.unwrap().requests.into_iter().map(|r| r.url).collect()
}

/// Waits for the page to finish logging after the first `seen` messages, then
/// reads its errors and warnings.
async fn sdk_console_reads_the_hosted_view(clients: &mut Clients, tab: &Tab, seen: usize) {
    let done = async {
        loop {
            let log = clients.agent.inspect().console(tab, None).await.unwrap();
            if log.messages.len() > seen
                && log.messages.last().is_some_and(|m| m.text.text == "done")
            {
                return;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    };
    eventually(done).await;
    let warnings = clients
        .agent
        .inspect()
        .console(tab, Some(Level::Warning))
        .await;
    let warnings = warnings.unwrap().messages;
    let first = &warnings[0];
    assert_eq!(
        (first.level, first.text.text.as_str()),
        (Level::Warning, "warn")
    );
    assert_eq!(first.url.as_deref(), Some(&*fixture_page("console.html")));
    let last = &warnings[warnings.len() - 1];
    assert_eq!(last.level, Level::Error);
    assert!(last.text.text.contains("Error: rejected"), "{last:?}");
}

/// The page's timer opens a dialog while the agent cursor moves to the
/// button: the click never runs, and is not reported as done.
async fn a_dialog_before_the_input_refuses_the_click(clients: &mut Clients, tab: &Tab) {
    let agent = &mut clients.agent;
    let snapshot = agent.snapshot(tab).await.unwrap().content.text;
    let button = |name: &str| {
        snapshot
            .lines()
            .find(|line| line.contains(&format!("button \"{name}\"")))
            .and_then(|line| line.split_once("[ref="))
            .and_then(|(_, rest)| rest.split_once(']'))
            .map(|(r, _)| r.to_owned())
            .unwrap_or_else(|| panic!("no {name} button: {snapshot}"))
    };
    // On a busy machine the timer can fire before the click reaches the app,
    // or after it ran: neither tells, so the race is run again.
    let mut ran = 0;
    for _ in 0..10 {
        agent.click(tab, &button("Later")).await.unwrap();
        let action = clast_browser_sdk::new_action_id();
        agent.set_action(action.clone());
        let clicked = agent.click(tab, &button("Count")).await;
        let receipt = agent.automation().receipt(&action).await.unwrap();
        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        while let Err(e) = agent.answer_dialog(tab, true, None).await {
            assert_eq!(e.code(), Some(ErrorCode::NoDialog), "{e}");
            assert!(tokio::time::Instant::now() < deadline, "no dialog");
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        let Err(refused) = clicked else {
            ran += 1;
            continue;
        };
        assert!(
            matches!(refused, clast_browser_sdk::Error::Service(_)),
            "the click never ran: {refused:?}"
        );
        assert_eq!(refused.code(), Some(ErrorCode::DialogOpen), "{refused}");
        assert_eq!(
            receipt.state,
            clast_browser_sdk::ReceiptState::Failed,
            "{receipt:?}"
        );
        let after = agent.snapshot(tab).await.unwrap().content.text;
        assert!(!after.contains(&format!("count {}", ran + 1)), "{after}");
        if !receipt.before_dispatch {
            clients.app.close_tab(tab).await.unwrap();
            return;
        }
    }
    panic!("no dialog opened between the click's arrival and its input");
}

/// #957: a page that alerts while it loads opens, as on Chromium: the tab
/// stays, the service knows of the dialog, and the answer unblocks it.
async fn a_hosted_open_onto_a_dialog_keeps_the_tab(clients: &mut Clients) {
    let tab = clients
        .app
        .open_tab(Some(&fixture_page("dialog-on-load.html")))
        .await
        .expect("the open succeeds");
    let refused = clients.agent.snapshot(&tab).await.unwrap_err();
    assert_eq!(refused.code(), Some(ErrorCode::DialogOpen), "{refused}");
    assert!(refused.to_string().contains("loading"), "{refused}");
    clients.agent.answer_dialog(&tab, true, None).await.unwrap();
    let page = clients.agent.snapshot(&tab).await.unwrap().content.text;
    assert!(page.contains("loaded"), "{page}");
    clients.app.close_tab(&tab).await.unwrap();
}

/// The shared pointer fixture page, as a file URL.
fn pointer_page() -> String {
    fixture_page("pointer.html")
}

/// A shared fixture page, as a file URL.
fn fixture_page(name: &str) -> String {
    let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../fixtures")
        .join(name)
        .canonicalize()
        .unwrap_or_else(|e| panic!("find the {name} fixture: {e}"));
    format!("file://{}", path.display())
}

/// #819: the selector workflow Chromium's acceptance test runs passes on
/// hosted WebKit too: type and click by selector, wait for a delayed
/// element, assert its text, then wait across the navigation a click starts.
async fn sdk_selector_workflow_runs_on_the_hosted_view(clients: &mut Clients, tab: &Tab) {
    let steps: Vec<Step> = serde_json::from_value(serde_json::json!([
        { "step": "type", "selector": "#who", "text": "Ada" },
        { "step": "click", "selector": "#save" },
        { "step": "wait", "visible": { "selector": "#done" }, "timeout_ms": 5000 },
        { "step": "assert", "text": "Saved Ada" },
        { "step": "click", "selector": "a" },
        { "step": "wait", "visible": { "selector": "#h" }, "timeout_ms": 5000 },
        { "step": "assert", "text": "Count: 0" },
    ]))
    .unwrap();
    let report = clients
        .agent
        .automation()
        .workflow(tab, steps)
        .await
        .unwrap();
    assert_eq!(report.failed, None, "{report:?}");
    assert_eq!(report.passed, 7);
    assert_eq!(report.url, Some(fixture_page("counter.html")));

    let steps: Vec<Step> = serde_json::from_value(serde_json::json!([
        { "step": "click", "selector": "#missing" },
    ]))
    .unwrap();
    let report = clients
        .agent
        .automation()
        .workflow(tab, steps)
        .await
        .unwrap();
    assert_eq!(report.failed.unwrap().error.code, ErrorCode::NoMatch);
    let steps: Vec<Step> = serde_json::from_value(serde_json::json!([
        { "step": "assert", "visible": { "selector": "p[" } },
    ]))
    .unwrap();
    let report = clients
        .agent
        .automation()
        .workflow(tab, steps)
        .await
        .unwrap();
    assert_eq!(report.failed.unwrap().error.code, ErrorCode::BadRequest);
    clients.app.close_tab(tab).await.unwrap();
}

/// #817: the real host declares `pointer` and sends native mouse events
/// to its view: a box dragged at content-box fractions reads back from the
/// canvas, and refusals name the cause and the input path.
async fn sdk_pointer_reaches_the_hosted_view(clients: &mut Clients, tab: &Tab) {
    let snapshot = clients.agent.snapshot(tab).await.unwrap().content.text;
    let find = |needle: &str| {
        snapshot
            .lines()
            .find(|line| line.contains(needle))
            .and_then(|line| line.split_once("[ref="))
            .and_then(|(_, rest)| rest.split_once(']'))
            .map(|(r, _)| r.to_owned())
            .unwrap_or_else(|| panic!("no {needle}: {snapshot}"))
    };
    let board = find("canvas \"Board\"");
    let path = vec![[0.1, 0.2], [0.3, 0.7]];
    let input = clients
        .agent
        .pointer(
            tab,
            &board,
            Gesture::Drag { path },
            Origin::Content,
            Unit::Frac,
        )
        .await
        .unwrap();
    assert_eq!(input, InputPath::Native);
    let page = clients.agent.snapshot(tab).await.unwrap().content.text;
    assert!(page.contains("rect 30,40,90,140 trusted"), "{page}");
    let hidden = find("button \"Hidden\"");
    let error = clients
        .agent
        .pointer(
            tab,
            &hidden,
            Gesture::Click { x: 0.5, y: 0.5 },
            Origin::Content,
            Unit::Frac,
        )
        .await
        .unwrap_err();
    assert_eq!(error.code(), Some(ErrorCode::Covered), "{error}");
    let message = error.to_string();
    assert!(
        message.contains("div#cover") && message.contains("input: native"),
        "{message}"
    );
    clients.app.close_tab(tab).await.unwrap();
}

async fn pointer_board(client: &mut Client, tab: &Tab) -> String {
    let snapshot = client.snapshot(tab).await.unwrap().content.text;
    pointer_board_ref(&snapshot)
}

fn pointer_board_ref(snapshot: &str) -> String {
    snapshot
        .lines()
        .find(|line| line.contains("canvas \"Board\""))
        .and_then(|line| line.split_once("[ref="))
        .and_then(|(_, rest)| rest.split_once(']'))
        .map(|(r, _)| r.to_owned())
        .unwrap_or_else(|| panic!("no board: {snapshot}"))
}

fn sdk_pointer_refuses_pre_reattach_observation(
    runtime: &tokio::runtime::Runtime,
    daemon: &Daemon,
    token: &str,
    host: AppKitHost,
    parent: &NSView,
    client: &mut Client,
    tab: &Tab,
) -> (AppKitHost, String) {
    let (old_board, shot) = drive(runtime, async {
        let board = pointer_board(client, tab).await;
        let shot = client
            .screenshot_of(tab, Area::Element(board.clone()))
            .await
            .unwrap();
        (board, shot)
    });
    let observation = shot.element.unwrap().observation;
    drop(host);
    drive(runtime, wait_for_host_loss(client, tab));
    let mtm = MainThreadMarker::new().unwrap();
    let host = drive(runtime, AppKitHost::connect(mtm, daemon.socket(), token)).unwrap();
    let reloaded = drive(
        runtime,
        assert_reloaded(client, tab, shot.revision, &pointer_page()),
    );
    let board = pointer_board_ref(&reloaded.content.text);
    host.mount(tab, parent, FRAME).unwrap();

    drive(runtime, async {
        for (reference, expected) in [
            (&old_board, ErrorCode::StaleRef),
            (&board, ErrorCode::GeometryChanged),
        ] {
            let error = client
                .pointer_observed(
                    tab,
                    reference,
                    Gesture::Click { x: 20.0, y: 20.0 },
                    Origin::Content,
                    Unit::Px,
                    Some(&observation),
                )
                .await
                .unwrap_err();
            assert_eq!(error.code(), Some(expected), "{error}");
            if expected == ErrorCode::GeometryChanged {
                assert!(error.to_string().contains("no event was sent"), "{error}");
            }
        }
        let page = client.snapshot(tab).await.unwrap().content.text;
        assert!(!page.contains("click "), "unexpected click: {page}");
    });
    println!("sdk_pointer_refuses_pre_reattach_observation passed");
    (host, board)
}

async fn sdk_element_screenshot_maps_to_pointer(
    clients: &mut Clients,
    tab: &Tab,
    board: String,
) -> (String, Gesture, String) {
    let shot = clients
        .agent
        .screenshot_of(tab, Area::Element(board.clone()))
        .await
        .unwrap();
    let element = shot.element.expect("host measures the screenshot's frame");
    assert_eq!(element.scale, 1.0);
    let crop = element.content;
    assert_eq!(
        [crop.x, crop.y, crop.width, crop.height],
        [15.0, 15.0, 300.0, 200.0]
    );

    let mut reader = png::Decoder::new(std::io::Cursor::new(shot.png))
        .read_info()
        .unwrap();
    let mut pixels = vec![0; reader.output_buffer_size().unwrap()];
    let info = reader.next_frame(&mut pixels).unwrap();
    assert_eq!((info.width, info.height), (330, 230));
    let red: Vec<_> = pixels[..info.buffer_size()]
        .chunks_exact(info.color_type.samples())
        .enumerate()
        .filter(|(_, pixel)| pixel[0] > 220 && pixel[1] < 40 && pixel[2] < 40)
        .map(|(i, _)| i)
        .collect();
    assert_eq!(red.len(), 9, "the fixture paints a 3x3 red mark");
    let width = info.width as usize;
    let x = (red[4] % width) as f64 - crop.x;
    let y = (red[4] / width) as f64 - crop.y;
    assert_eq!((x, y), (217.0, 133.0));
    let click = Gesture::Click { x, y };
    assert_eq!(
        clients
            .agent
            .pointer_observed(
                tab,
                &board,
                click.clone(),
                Origin::Content,
                Unit::Px,
                Some(&element.observation)
            )
            .await
            .unwrap(),
        InputPath::Native
    );
    eventually(async {
        loop {
            let page = clients.agent.snapshot(tab).await.unwrap().content.text;
            if let Some((_, tail)) = page.rsplit_once("click ") {
                let point = tail.split(['"', ' ']).next().unwrap();
                let (at_x, at_y) = point.split_once(',').unwrap();
                let at_x = at_x.parse::<f64>().unwrap();
                let at_y = at_y.parse::<f64>().unwrap();
                assert!(
                    (at_x - x).abs() <= 1.0 && (at_y - y).abs() <= 1.0,
                    "clicked ({at_x}, {at_y}), expected ({x}, {y})"
                );
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await;
    (board, click, element.observation)
}

async fn stale_screenshot_refuses_pointer(
    clients: &mut Clients,
    tab: &Tab,
    (board, click, observation): (String, Gesture, String),
) {
    let error = clients
        .agent
        .pointer_observed(
            tab,
            &board,
            click,
            Origin::Content,
            Unit::Px,
            Some(&observation),
        )
        .await
        .unwrap_err();
    assert_eq!(error.code(), Some(ErrorCode::GeometryChanged), "{error}");
    assert!(error.to_string().contains("no event was sent"), "{error}");
    clients.app.close_tab(tab).await.unwrap();
}

/// All of a page taller than the view, and the limit for one too tall.
async fn sdk_full_page_screenshot_reaches_below_the_view(clients: &mut Clients, tab: &Tab) {
    let shot = clients.agent.screenshot_of(tab, Area::FullPage).await;
    let reader = png::Decoder::new(std::io::Cursor::new(shot.unwrap().png))
        .read_info()
        .unwrap();
    assert_eq!(reader.info().height, 2100);
    let tall = fixture_page("tall.html");
    clients.agent.navigate(tab, &tall).await.unwrap();
    let error = clients.agent.screenshot_of(tab, Area::FullPage).await;
    let error = error.unwrap_err();
    assert_eq!(error.code(), Some(ErrorCode::Unsupported), "{error}");
    assert!(error.to_string().contains("14400 pixels"), "{error}");
    clients.app.close_tab(tab).await.unwrap();
}

/// An HTML drag drops its data in one `drag`; a takeover in mid-drag ends
/// it over the same target without a drop.
async fn sdk_html_drag_drops_or_stops(clients: &mut Clients, tab: &Tab) {
    let drag = |path: Vec<[f64; 2]>| -> Vec<Step> {
        serde_json::from_value(serde_json::json!([
            { "step": "pointer", "selector": "body", "gesture": { "kind": "drag", "path": path } },
        ]))
        .unwrap()
    };
    let scope = SnapshotScope {
        interactive: true,
        ..Default::default()
    };
    let cards = clients.agent.snapshot_scoped(tab, scope).await.unwrap();
    let cards = cards.content.text;
    for card in [
        "- group \"A\" [draggable] [ref=",
        "- group \"B\" [draggable] [ref=",
    ] {
        assert!(cards.contains(card), "{card} in\n{cards}");
    }

    let over_b = [315.0, 115.0];
    let steps = drag(vec![[95.0, 115.0], over_b]);
    let report = clients
        .agent
        .automation()
        .workflow(tab, steps)
        .await
        .unwrap();
    assert_eq!(report.failed, None, "{report:?}");
    let page = clients.agent.snapshot(tab).await.unwrap().content.text;
    assert!(page.contains("drop:b=card dragend:a=move"), "{page}");

    clients
        .app
        .navigate(tab, &fixture_page("drag.html"))
        .await
        .unwrap();
    // As many moves as a drag sends, nearly all of them over B: the takeover
    // comes once the page saw the drag get there, long before its end.
    let mut path = vec![[95.0, 115.0], over_b];
    path.extend([[285.0, 115.0], over_b].repeat(120));
    let (agent, app) = (&mut clients.agent, &mut clients.app);
    let (report, taken) = tokio::join!(agent.automation().workflow(tab, drag(path)), async {
        let over: Vec<Step> = serde_json::from_value(serde_json::json!([
            { "step": "wait", "text": "dragenter:b" },
        ]))
        .unwrap();
        let reached = app.automation().workflow(tab, over).await.unwrap();
        assert_eq!(reached.failed, None, "{reached:?}");
        app.browser().take_over(tab).await
    });
    taken.unwrap();
    let failed = report.unwrap().failed.expect("the takeover stops the drag");
    assert_eq!(failed.error.code, ErrorCode::Interrupted, "{failed:?}");
    let page = clients.agent.snapshot(tab).await.unwrap().content.text;
    assert!(page.contains("dragenter:b"), "{page}");
    assert!(page.contains("dragleave:b dragend:a=none"), "{page}");
    assert!(!page.contains("drop:"), "{page}");
    clients.app.browser().hand_back(tab).await.unwrap();
    clients.app.close_tab(tab).await.unwrap();
}

async fn pointer_at(client: &mut Client, tab: &Tab, board: &str, gesture: Gesture) {
    assert_eq!(
        client
            .pointer(tab, board, gesture, Origin::Content, Unit::Px)
            .await
            .unwrap(),
        InputPath::Native
    );
}

async fn wait_for_rect(client: &mut Client, tab: &Tab, expected: [f64; 4]) {
    wait_for_rect_with_timeout(client, tab, expected, Duration::from_secs(3)).await;
}

async fn wait_for_rect_with_timeout(
    client: &mut Client,
    tab: &Tab,
    expected: [f64; 4],
    timeout: Duration,
) {
    let deadline = tokio::time::Instant::now() + timeout;
    loop {
        let text = client.snapshot(tab).await.unwrap().content.text;
        let rect = text
            .split_once("rect ")
            .and_then(|(_, rest)| rest.split_once(" trusted"))
            .filter(|(_, rest)| !rest.starts_with(" unpressed"))
            .and_then(|(rect, _)| {
                rect.split(',')
                    .map(str::parse::<f64>)
                    .collect::<Result<Vec<_>, _>>()
                    .ok()
            });
        if rect.is_some_and(|rect| {
            rect.len() == 4
                && rect
                    .iter()
                    .zip(expected)
                    .all(|(v, want)| (v - want).abs() <= 1.0)
        }) {
            return;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "expected {expected:?}: {text}"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

async fn sdk_pointer_holds_release(
    clients: &mut Clients,
    tab: &Tab,
    socket: &std::path::Path,
    agent_token: &str,
) {
    let board = pointer_board(&mut clients.agent, tab).await;
    let down = Gesture::Down { x: 30.0, y: 40.0 };
    let moved = Gesture::Move { x: 90.0, y: 140.0 };
    pointer_at(&mut clients.agent, tab, &board, down.clone()).await;
    pointer_at(&mut clients.agent, tab, &board, moved.clone()).await;
    let page = clients.agent.snapshot(tab).await.unwrap().content.text;
    assert!(page.contains("| move"), "the page saw a held move: {page}");
    pointer_at(
        &mut clients.agent,
        tab,
        &board,
        Gesture::Up { x: 100.0, y: 150.0 },
    )
    .await;
    wait_for_rect(&mut clients.agent, tab, [30.0, 40.0, 100.0, 150.0]).await;

    pointer_at(&mut clients.agent, tab, &board, down.clone()).await;
    pointer_at(&mut clients.agent, tab, &board, moved.clone()).await;
    clients.app.browser().take_over(tab).await.unwrap();
    wait_for_rect(&mut clients.agent, tab, [30.0, 40.0, 90.0, 140.0]).await;
    let error = clients
        .agent
        .pointer(tab, &board, moved.clone(), Origin::Content, Unit::Px)
        .await
        .unwrap_err();
    assert_eq!(error.code(), Some(ErrorCode::UnderHumanControl), "{error}");
    clients.app.browser().hand_back(tab).await.unwrap();

    // Handing the tab back invalidates its old element refs.
    let board = pointer_board(&mut clients.agent, tab).await;
    let pick_move = Gesture::Move { x: 80.0, y: 130.0 };
    pointer_at(&mut clients.agent, tab, &board, down.clone()).await;
    pointer_at(&mut clients.agent, tab, &board, pick_move.clone()).await;
    clients.app.pick_start(tab).await.unwrap();
    wait_for_rect(&mut clients.agent, tab, [30.0, 40.0, 80.0, 130.0]).await;
    let error = clients
        .agent
        .pointer(tab, &board, pick_move, Origin::Content, Unit::Px)
        .await
        .unwrap_err();
    assert_eq!(error.code(), Some(ErrorCode::PickerActive), "{error}");
    clients.app.pick_cancel(tab).await.unwrap();

    let mut holder = Client::connect(socket, agent_token).await.unwrap();
    pointer_at(&mut holder, tab, &board, down).await;
    pointer_at(
        &mut holder,
        tab,
        &board,
        Gesture::Move { x: 60.0, y: 110.0 },
    )
    .await;
    drop(holder);
    wait_for_rect(&mut clients.agent, tab, [30.0, 40.0, 60.0, 110.0]).await;
}

fn pointer_hold_expires_in_the_native_view(
    mtm: MainThreadMarker,
    runtime: &tokio::runtime::Runtime,
) {
    const HOLD_TIMEOUT: Duration = Duration::from_secs(2);

    let dir = tempfile::tempdir().unwrap();
    let socket = dir.path().join("browser.sock");
    let (service, owner) = Service::new(FakeEngine, dir.path().join("files"));
    service.set_hold_timeout(HOLD_TIMEOUT);
    let listener = {
        let _entered = runtime.enter();
        tokio::net::UnixListener::bind(&socket).unwrap()
    };
    let server = runtime.spawn(service.serve(listener));
    let grant = drive(runtime, async {
        Client::connect(&socket, &owner)
            .await
            .unwrap()
            .create_workspace_on(WorkspaceOptions::new(WorkspaceEngine::Hosted))
            .await
            .unwrap()
    });
    let host = drive(
        runtime,
        AppKitHost::connect(mtm, &socket, &grant.host_token),
    )
    .unwrap();
    let (mut agent, mut app, tab) = drive(runtime, async {
        let agent = Client::connect(&socket, &grant.token).await.unwrap();
        let mut app = Client::connect(&socket, &grant.host_token).await.unwrap();
        let tab = app.open_tab(Some(&pointer_page())).await.unwrap();
        (agent, app, tab)
    });
    let window = test_window(mtm, NSWindowStyleMask::Titled);
    host.mount(&tab, &window.contentView().unwrap(), FRAME)
        .unwrap();
    drive(runtime, async {
        let board = pointer_board(&mut agent, &tab).await;
        let down = Gesture::Down { x: 30.0, y: 40.0 };
        let moved = Gesture::Move { x: 70.0, y: 120.0 };
        pointer_at(&mut agent, &tab, &board, down.clone()).await;
        pointer_at(&mut agent, &tab, &board, moved.clone()).await;
        let error = app
            .pointer(&tab, &board, moved, Origin::Content, Unit::Px)
            .await
            .unwrap_err();
        assert_eq!(error.code(), Some(ErrorCode::InputBusy), "{error}");
        wait_for_rect_with_timeout(
            &mut agent,
            &tab,
            [30.0, 40.0, 70.0, 120.0],
            HOLD_TIMEOUT + Duration::from_secs(5),
        )
        .await;

        pointer_at(&mut app, &tab, &board, down).await;
        pointer_at(&mut app, &tab, &board, Gesture::Up { x: 50.0, y: 100.0 }).await;
        wait_for_rect(&mut agent, &tab, [30.0, 40.0, 50.0, 100.0]).await;
        app.close_tab(&tab).await.unwrap();
    });
    drop(host);
    server.abort();
    println!("pointer_hold_expires_in_the_native_view passed");
}

async fn embedded_tab_history_works_through_the_sdk(clients: &mut Clients) {
    let tab = clients.app.open_tab(Some(FIRST)).await.unwrap();
    let first = clients.agent.tab_info(&tab).await.unwrap();
    let error = clients.app.back(&tab).await.unwrap_err();
    assert_eq!(error.code(), Some(ErrorCode::NavigationFailed), "{error}");
    clients.app.navigate(&tab, SECOND).await.unwrap();
    let second = clients.agent.tab_info(&tab).await.unwrap();
    assert!(second.can_go_back && !second.can_go_forward, "{second:?}");

    clients.app.back(&tab).await.unwrap();
    let back = clients.agent.tab_info(&tab).await.unwrap();
    assert_eq!(
        (back.url.as_str(), back.title.text.as_str()),
        (FIRST, "First")
    );
    assert_eq!(back.revision, second.revision + 1);
    assert!(!back.can_go_back && back.can_go_forward, "{back:?}");
    clients.app.forward(&tab).await.unwrap();
    let forward = clients.agent.tab_info(&tab).await.unwrap();
    assert_eq!(
        (forward.url.as_str(), forward.revision),
        (SECOND, back.revision + 1)
    );
    assert!(
        forward.can_go_back && !forward.can_go_forward,
        "{forward:?}"
    );
    let error = clients.app.forward(&tab).await.unwrap_err();
    assert_eq!(error.code(), Some(ErrorCode::NavigationFailed), "{error}");
    clients.app.reload(&tab).await.unwrap();
    let reloaded = clients.agent.snapshot(&tab).await.unwrap();
    assert_eq!(
        (reloaded.url.as_str(), reloaded.revision),
        (SECOND, forward.revision + 1)
    );
    assert!(second.revision > first.revision);
    clients.app.close_tab(&tab).await.unwrap();
    println!("embedded_tab_history_works_through_the_sdk passed");
}

async fn sdk_stop_interrupts_a_hosted_load(daemon: &Daemon, token: &str, clients: &mut Clients) {
    let tab = clients.app.open_tab(Some(FIRST)).await.unwrap();
    let other = clients.app.open_tab(Some(SECOND)).await.unwrap();
    let mut peer = Client::connect(daemon.socket(), token).await.unwrap();
    let before = clients.agent.tab_info(&tab).await.unwrap();
    let (held, navigation) = hold_navigation(daemon, token, &tab).await;
    assert!(!navigation.is_finished());
    let action = new_action_id();
    clients.agent.set_action(&action);
    let (stop, snapshot) = tokio::time::timeout(Duration::from_secs(4), async {
        tokio::join!(clients.agent.stop(&tab), peer.snapshot(&other))
    })
    .await
    .expect("stop or the other tab waited behind the held navigation");
    stop.unwrap();
    assert!(snapshot.unwrap().content.text.contains("Second document"));
    let since = clients
        .agent
        .inspect()
        .network(
            &tab,
            NetworkFilter {
                since: Some(&action),
                ..Default::default()
            },
        )
        .await
        .unwrap();
    assert!(since.cursor.is_some());
    assert!(!since.navigated);
    let error = tokio::time::timeout(Duration::from_secs(4), navigation)
        .await
        .expect("the stopped navigation kept waiting")
        .unwrap()
        .unwrap_err();
    assert_eq!(error.code(), Some(ErrorCode::NavigationFailed), "{error}");
    assert!(error.to_string().contains("load stopped"), "{error}");
    let after = clients.agent.tab_info(&tab).await.unwrap();
    assert_eq!((after.url, after.revision), (before.url, before.revision));
    assert!(
        clients
            .agent
            .snapshot(&tab)
            .await
            .unwrap()
            .content
            .text
            .contains("First document")
    );
    drop(held);
    clients.app.close_tab(&tab).await.unwrap();
    clients.app.close_tab(&other).await.unwrap();
    println!("sdk_stop_interrupts_a_hosted_load passed");
}

fn sdk_picker_delivers_native_input(
    runtime: &tokio::runtime::Runtime,
    daemon: &Daemon,
    token: &str,
    host: &AppKitHost,
    window: &NSWindow,
    clients: &mut Clients,
) {
    let (tab, mut events, before) = drive(runtime, async {
        // A sleeping and woken view has a different engine ID and a
        // revision offset relative to the service tab.
        let tab = clients.app.open_tab(Some(PICK_PAGE)).await.unwrap();
        let before = clients.agent.tab_info(&tab).await.unwrap().revision;
        let events = Client::connect(daemon.socket(), token)
            .await
            .unwrap()
            .subscribe()
            .await
            .unwrap();
        (tab, events, before)
    });
    let parent = window.contentView().unwrap();
    host.mount(&tab, &parent, FRAME).unwrap();
    drive(runtime, host.sleep(&tab)).unwrap();
    let snapshot = drive(runtime, async {
        eventually(async {
            while clients.agent.usage().await.unwrap().unloaded_tabs != 1 {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await;
        clients.agent.snapshot(&tab).await.unwrap()
    });
    assert!(snapshot.revision > before);
    host.mount(&tab, &parent, FRAME).unwrap();
    host.focus(&tab).unwrap();
    window.orderFrontRegardless();
    let view = parent
        .subviews()
        .firstObject()
        .unwrap()
        .downcast::<WKWebView>()
        .unwrap();
    let reference = snapshot
        .content
        .text
        .lines()
        .find_map(|line| {
            line.contains("Pick me")
                .then(|| line.split_once("[ref=").unwrap().1.trim_end_matches(']'))
        })
        .unwrap();

    drive(runtime, clients.app.pick_start(&tab)).unwrap();
    click_page(&view, window, 70.0, 45.0);
    let picked = drive(runtime, next_pick_event(&mut events));
    let Event::Picked {
        tab: picked_tab,
        r#ref,
        bounds,
        revision,
        extend: false,
        ..
    } = picked
    else {
        panic!("native click did not pick: {picked:?}");
    };
    assert_eq!(
        (picked_tab, r#ref.as_str(), revision),
        (tab.0.clone(), reference, snapshot.revision)
    );
    assert!(bounds.width > 0.0 && bounds.height > 0.0);

    drive(runtime, async {
        clients.app.pick_start(&tab).await.unwrap();
        clients.app.pick_cancel(&tab).await.unwrap();
        assert_eq!(
            next_pick_event(&mut events).await,
            Event::PickCancelled { tab: tab.0.clone() }
        );
        clients.app.close_tab(&tab).await.unwrap();
    });
    println!("sdk_picker_delivers_native_input passed");
}

fn click_page(view: &WKWebView, window: &NSWindow, x: f64, y: f64) {
    let y = if view.isFlipped() {
        y
    } else {
        view.bounds().size.height - y
    };
    let point = view.convertPoint_toView(NSPoint::new(x, y), None);
    for kind in [NSEventType::LeftMouseDown, NSEventType::LeftMouseUp] {
        let event = NSEvent::mouseEventWithType_location_modifierFlags_timestamp_windowNumber_context_eventNumber_clickCount_pressure(
            kind, point, NSEventModifierFlags::empty(), 0.0, window.windowNumber(), None, 0, 1, 1.0,
        ).unwrap();
        window.sendEvent(&event);
    }
}

fn page_initiated_navigation_reaches_the_sdk(
    runtime: &tokio::runtime::Runtime,
    daemon: &Daemon,
    token: &str,
    host: &AppKitHost,
    window: &NSWindow,
    clients: &mut Clients,
) {
    let (tab, mut events, origin, before, server) = drive(runtime, async {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let origin = format!("http://{}", listener.local_addr().unwrap());
        let server = runtime.spawn(async move {
            while let Ok((stream, _)) = listener.accept().await {
                tokio::spawn(serve_navigation_fixture(stream));
            }
        });
        let tab = clients
            .app
            .open_tab(Some(&format!("{origin}/first")))
            .await
            .unwrap();
        let before = clients.agent.tab_info(&tab).await.unwrap().revision;
        let events = Client::connect(daemon.socket(), token)
            .await
            .unwrap()
            .subscribe()
            .await
            .unwrap();
        (tab, events, origin, before, server)
    });
    let parent = window.contentView().unwrap();
    host.mount(&tab, &parent, FRAME).unwrap();
    host.focus(&tab).unwrap();
    window.orderFrontRegardless();
    let view = parent
        .subviews()
        .firstObject()
        .unwrap()
        .downcast::<WKWebView>()
        .unwrap();

    evaluate(&view, "history.pushState({}, '', '/pushed')");
    drive(runtime, async {
        let pushed = format!("{origin}/pushed");
        wait_event(&mut events, "pushState URL", |event| {
            assert!(!matches!(event, Event::NavigationCommitted { tab: id, .. } if id == &tab.0));
            matches!(event, Event::UrlChanged { tab: id, url } if id == &tab.0 && url == &pushed)
        })
        .await;
        let info = clients.agent.tab_info(&tab).await.unwrap();
        assert_eq!((info.url, info.revision), (pushed, before));
        assert!(info.can_go_back && !info.can_go_forward);
    });

    evaluate(
        &view,
        "if (document.elementFromPoint(70, 45)?.tagName !== 'A') throw Error('link missed')",
    );
    click_page(&view, window, 70.0, 45.0);
    drive(runtime, async {
        let linked = format!("{origin}/linked");
        wait_for_commit_and_title(&mut events, &tab, &linked, "Linked").await;
        let info = clients.agent.tab_info(&tab).await.unwrap();
        assert_eq!((info.url, info.revision), (linked, before + 1));
        assert!(info.can_go_back);
    });

    evaluate(&view, "location.href = '/redirected'");
    drive(runtime, async {
        let redirected = format!("{origin}/redirected");
        wait_for_commit_and_title(&mut events, &tab, &redirected, "Redirected").await;
        let info = clients.agent.tab_info(&tab).await.unwrap();
        assert_eq!((info.url, info.revision), (redirected, before + 2));
        assert!(info.can_go_back);
    });

    evaluate(&view, "document.title = 'Updated'");
    drive(runtime, async {
        wait_event(&mut events, "updated title", |event| {
            assert!(!matches!(event, Event::NavigationCommitted { tab: id, .. } if id == &tab.0));
            matches!(event, Event::TitleChanged { tab: id, title, .. }
                if id == &tab.0 && title.text == "Updated")
        })
        .await;
        assert_eq!(
            clients.agent.tab_info(&tab).await.unwrap().revision,
            before + 2
        );
    });

    // Nothing listens on a port just released, so the load fails before it commits.
    let refused = {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        format!("http://{}/refused", listener.local_addr().unwrap())
    };
    evaluate(&view, &format!("location.href = '{refused}'"));
    drive(runtime, async {
        wait_event(&mut events, "the refused load's start", |event| {
            matches!(event, Event::NavigationStarted { tab: id, url } if id == &tab.0 && url == &refused)
        })
        .await;
        wait_event(&mut events, "the refused load's failure", |event| {
            assert!(!matches!(event, Event::NavigationCommitted { tab: id, .. } if id == &tab.0));
            matches!(event, Event::NavigationFailed { tab: id, url } if id == &tab.0 && url == &refused)
        })
        .await;
        assert_eq!(
            clients.agent.tab_info(&tab).await.unwrap().revision,
            before + 2
        );
        clients.app.close_tab(&tab).await.unwrap();
    });
    server.abort();
    println!("page_initiated_navigation_reaches_the_sdk passed");
}

fn evaluate(view: &WKWebView, script: &str) {
    let (done, receive) = std::sync::mpsc::channel();
    let callback = RcBlock::new(move |_: *mut AnyObject, error: *mut NSError| {
        // SAFETY: WebKit owns the error for the duration of the callback.
        let error = unsafe { error.as_ref() }.map(|error| error.localizedDescription().to_string());
        let _ = done.send(error);
    });
    // SAFETY: the fixture owns the AppKit thread and the callback only sends Rust values.
    unsafe {
        view.evaluateJavaScript_completionHandler(&NSString::from_str(script), Some(&callback))
    };
    let deadline = std::time::Instant::now() + Duration::from_secs(4);
    while std::time::Instant::now() < deadline {
        if let Ok(error) = receive.try_recv() {
            assert_eq!(error, None);
            return;
        }
        autoreleasepool(|_| {
            NSRunLoop::mainRunLoop().runUntilDate(&NSDate::dateWithTimeIntervalSinceNow(0.01))
        });
    }
    panic!("page script did not complete");
}

async fn serve_navigation_fixture(stream: tokio::net::TcpStream) {
    let mut stream = BufReader::new(stream);
    let mut request = String::new();
    if stream.read_line(&mut request).await.unwrap_or_default() == 0 {
        return;
    }
    let page = match request.split_whitespace().nth(1) {
        Some("/first") => {
            "<title>First</title><a href='/linked' style='position:absolute;top:20px;left:20px;width:100px;height:50px'>Follow</a>"
        }
        Some("/linked") => "<title>Linked</title><p>Linked page</p>",
        Some("/redirected") => "<title>Redirected</title><p>Redirected page</p>",
        _ => "",
    };
    read_headers(&mut stream).await;
    let response = format!(
        "HTTP/1.1 200 OK\r\nContent-Type: text/html\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{page}",
        page.len()
    );
    let _ = stream.get_mut().write_all(response.as_bytes()).await;
}

async fn wait_for_commit_and_title(events: &mut Subscription, tab: &Tab, url: &str, title: &str) {
    let mut committed = false;
    wait_event(events, url, |event| {
        if let Event::NavigationCommitted {
            tab: id,
            url: actual,
        } = event
            && id == &tab.0
        {
            assert_eq!(actual, url);
            assert!(!committed, "duplicate commit for {url}");
            committed = true;
        }
        matches!(event, Event::TitleChanged { tab: id, url: actual, title: actual_title }
            if id == &tab.0 && actual == url && actual_title.text == title)
    })
    .await;
    assert!(committed, "title arrived before commit for {url}");
}

async fn next_pick_event(events: &mut Subscription) -> Event {
    wait_event(events, "picker result", |event| {
        matches!(event, Event::Picked { .. } | Event::PickCancelled { .. })
    })
    .await
}

async fn wait_event(
    events: &mut Subscription,
    expected: &str,
    mut matches: impl FnMut(&Event) -> bool,
) -> Event {
    tokio::time::timeout(Duration::from_secs(4), async {
        loop {
            let event = events.next().await.unwrap().expect("subscription closed");
            if matches(&event) {
                break event;
            }
        }
    })
    .await
    .unwrap_or_else(|_| panic!("event did not reach the SDK: {expected}"))
}

async fn slow_navigation_does_not_block_another_tab(
    daemon: &Daemon,
    token: &str,
    clients: &mut Clients,
) {
    let other = clients.app.open_tab(Some(SECOND)).await.unwrap();
    let slow = clients.app.open_tab(Some(FIRST)).await.unwrap();
    let mut events = Client::connect(daemon.socket(), token)
        .await
        .unwrap()
        .subscribe()
        .await
        .unwrap();
    let (mut stream, navigation) = hold_navigation(daemon, token, &slow).await;
    let Event::NavigationStarted { url: slow_url, .. } =
        wait_event(&mut events, "the held load's start", |event| {
            matches!(event, Event::NavigationStarted { tab, url } if tab == &slow.0 && url.ends_with("/slow"))
        })
        .await
    else {
        unreachable!()
    };
    let snapshot = tokio::time::timeout(Duration::from_secs(4), clients.agent.snapshot(&other))
        .await
        .expect("tab B's snapshot was blocked by tab A's held navigation")
        .unwrap();
    assert!(snapshot.content.text.contains("Second document"));
    assert!(
        !navigation.is_finished(),
        "tab A is still waiting for its response"
    );
    stream
        .get_mut()
        .write_all(b"HTTP/1.1 200 OK\r\nContent-Type: text/html\r\nContent-Length: 4\r\nConnection: close\r\n\r\nSlow")
        .await
        .unwrap();
    navigation.await.unwrap().unwrap();
    let mut committed = false;
    wait_event(&mut events, "the released load's completion", |event| {
        if matches!(event, Event::NavigationCommitted { tab, url } if tab == &slow.0 && url == &slow_url)
        {
            committed = true;
        }
        assert!(
            !matches!(event, Event::NavigationFailed { tab, .. } if tab == &slow.0),
            "the released load failed: {event:?}"
        );
        matches!(event, Event::LoadState { tab, state: LoadState::Complete } if tab == &slow.0)
    })
    .await;
    assert!(committed, "the load completed before it committed");
    assert!(
        clients.agent.snapshot(&other).await.is_ok(),
        "host is still attached"
    );
    clients.app.close_tab(&slow).await.unwrap();
    clients.app.close_tab(&other).await.unwrap();
}

async fn hold_navigation(
    daemon: &Daemon,
    token: &str,
    tab: &Tab,
) -> (
    BufReader<tokio::net::TcpStream>,
    tokio::task::JoinHandle<clast_browser_sdk::Result<()>>,
) {
    let navigating_tab = tab.clone();
    let (listener, url) = slow_page().await;
    let mut navigator = Client::connect(daemon.socket(), token).await.unwrap();
    let navigation = tokio::spawn(async move { navigator.navigate(&navigating_tab, &url).await });
    (held_request(&listener, "tab A").await, navigation)
}

async fn slow_page() -> (TcpListener, String) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/slow", listener.local_addr().unwrap());
    (listener, url)
}

async fn held_request(listener: &TcpListener, of: &str) -> BufReader<tokio::net::TcpStream> {
    tokio::time::timeout(Duration::from_secs(4), accept_held_request(listener))
        .await
        .unwrap_or_else(|_| panic!("{of} did not send its held HTTP request"))
}

/// Closes a tab whose load `held` never answers. The page's connection ends
/// too, so WebKit let the page go.
async fn close_during_a_load(
    clients: &mut Clients,
    tab: &Tab,
    mut held: BufReader<tokio::net::TcpStream>,
) {
    let limit = Duration::from_secs(4);
    clients.agent.set_action(&new_action_id());
    let closed = tokio::time::timeout(limit, clients.agent.close_tab(tab)).await;
    closed.expect("the close waited for the load").unwrap();
    let ended = tokio::time::timeout(limit, held.read_line(&mut String::new())).await;
    assert!(ended.is_ok(), "the page still loads");
}

fn closed_meanwhile<T: std::fmt::Debug>(result: clast_browser_sdk::Result<T>) {
    let error = result.unwrap_err();
    assert_eq!(error.code(), Some(ErrorCode::TabClosed), "{error}");
}

async fn listed(clients: &mut Clients) -> Vec<Tab> {
    let tabs = clients.app.list_tabs().await.unwrap();
    tabs.into_iter().map(|tab| tab.tab).collect()
}

/// A tab's close ends the load it has under way, whoever started it, and goes
/// before the calls that wait for the load.
async fn a_close_ends_a_load_that_hangs(
    daemon: &Daemon,
    token: &str,
    host: &AppKitHost,
    clients: &mut Clients,
) {
    let tab = clients.app.open_tab(Some(FIRST)).await.unwrap();
    let (held, navigation) = hold_navigation(daemon, token, &tab).await;
    let mut peer = Client::connect(daemon.socket(), token).await.unwrap();
    let (_, waiting) = tokio::join!(close_during_a_load(clients, &tab, held), async {
        peer.snapshot(&tab).await
    });
    closed_meanwhile(navigation.await.unwrap());
    closed_meanwhile(waiting);

    // The step of a workflow.
    let tab = clients.app.open_tab(Some(FIRST)).await.unwrap();
    let (listener, url) = slow_page().await;
    let steps = serde_json::json!([{ "step": "navigate", "url": url }]);
    let steps: Vec<Step> = serde_json::from_value(steps).unwrap();
    let (report, ()) = tokio::join!(peer.automation().workflow(&tab, steps), async {
        let held = held_request(&listener, "the workflow").await;
        close_during_a_load(clients, &tab, held).await;
    });
    let failed = report.unwrap().failed.unwrap();
    assert_eq!(failed.error.message, "the tab closed during the call");

    // The person's own load.
    let (listener, url) = slow_page().await;
    let tab = clients.app.open_tab(Some(FIRST)).await.unwrap();
    let (loaded, ()) = tokio::join!(
        host.navigate_view(&tab, ViewNavigation::Address(url.clone())),
        async {
            let held = held_request(&listener, "the person's load").await;
            close_during_a_load(clients, &tab, held).await;
        }
    );
    loaded.unwrap_err();

    // A new tab, which another client finds in the list.
    let before = listed(clients).await;
    let (listener, url) = slow_page().await;
    let (opened, ()) = tokio::join!(peer.open_tab(Some(&url)), async {
        let held = held_request(&listener, "the new tab").await;
        let mut tabs = listed(clients).await;
        tabs.retain(|tab| !before.contains(tab));
        close_during_a_load(clients, &tabs[0], held).await;
    });
    // An open names no tab in its request.
    let error = opened.unwrap_err();
    assert_eq!(error.code(), Some(ErrorCode::UnknownTab), "{error}");

    // The load that wakes a sleeping tab.
    let (listener, url) = slow_page().await;
    let (tab, ()) = tokio::join!(clients.app.open_tab(Some(&url)), async {
        let mut page = held_request(&listener, "the tab that will sleep").await;
        let answer = b"HTTP/1.1 200 OK\r\nContent-Length: 4\r\nConnection: close\r\n\r\nSlow";
        page.get_mut().write_all(answer).await.unwrap();
    });
    let tab = tab.unwrap();
    host.sleep(&tab).await.unwrap();
    // A call from before the service knows is refused instead of waking it.
    eventually(async {
        while clients.agent.usage().await.unwrap().unloaded_tabs != 1 {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await;
    let (woken, ()) = tokio::join!(peer.snapshot(&tab), async {
        let held = held_request(&listener, "the tab that wakes").await;
        close_during_a_load(clients, &tab, held).await;
    });
    closed_meanwhile(woken);
    assert_eq!(listed(clients).await, before);
}

/// An open cut off while its page loads leaves no tab: nobody got its id.
async fn an_open_cut_off_by_its_client_leaves_no_hosted_tab(
    daemon: &Daemon,
    token: &str,
    clients: &mut Clients,
) {
    let before = listed(clients).await;
    for cancels in [true, false] {
        let (listener, url) = slow_page().await;
        // Only protocol 4 can cancel a call. Protocol 3 hangs up.
        let agent = match cancels {
            true => Client::connect_negotiated(daemon.socket(), token).await,
            false => Client::connect(daemon.socket(), token).await,
        };
        let mut agent = agent.unwrap();
        let mut held = tokio::select! {
            held = held_request(&listener, "the open") => held,
            opened = agent.open_tab(Some(&url)) => panic!("loaded: {opened:?}"),
        };
        let _agent = cancels.then_some(agent);
        let ended = async { held.read_line(&mut String::new()).await };
        let ended = tokio::time::timeout(Duration::from_secs(4), ended).await;
        assert!(ended.is_ok(), "still loads (cancels: {cancels})");
        assert_eq!(listed(clients).await, before, "cancels: {cancels}");
    }
}

async fn accept_held_request(listener: &TcpListener) -> BufReader<tokio::net::TcpStream> {
    // WebKit can open an idle TCP connection before sending the actual
    // request on another one. Hold the connection that sends the request.
    let mut connections = tokio::task::JoinSet::new();
    loop {
        tokio::select! {
            incoming = listener.accept() => {
                let (stream, _) = incoming.unwrap();
                connections.spawn(async move {
                    let mut stream = BufReader::new(stream);
                    let mut request = String::new();
                    stream.read_line(&mut request).await.unwrap();
                    if request.starts_with("GET /slow ") {
                        read_headers(&mut stream).await;
                        Some(stream)
                    } else {
                        None
                    }
                });
            }
            Some(result) = connections.join_next(), if !connections.is_empty() => {
                if let Some(stream) = result.unwrap() {
                    return stream;
                }
            }
        }
    }
}

async fn read_headers(stream: &mut BufReader<tokio::net::TcpStream>) {
    let mut line = String::new();
    loop {
        assert_ne!(stream.read_line(&mut line).await.unwrap(), 0);
        if line == "\r\n" {
            break;
        }
        line.clear();
    }
}

async fn embedded_tab_navigates_through_the_sdk(clients: &mut Clients) -> u64 {
    let before = clients.agent.snapshot(&clients.tab).await.unwrap();
    assert!(before.content.text.contains("First document"));
    clients.agent.navigate(&clients.tab, SECOND).await.unwrap();
    let after = clients.agent.snapshot(&clients.tab).await.unwrap();
    assert!(after.content.text.contains("Second document"));
    assert!(after.revision > before.revision);
    clients.assert_shared_tab(after.revision).await;
    after.revision
}

fn two_clients_keep_the_same_tab_across_view_sleep(
    runtime: &tokio::runtime::Runtime,
    clients: &mut Clients,
    host: &AppKitHost,
    parent: &NSView,
    revision: u64,
) -> u64 {
    let still = drive(runtime, host.sleep(&clients.tab)).unwrap();
    assert!(still.starts_with(b"\x89PNG\r\n\x1a\n"));
    assert_eq!(
        parent.subviews().count(),
        0,
        "sleep destroys the mounted view"
    );
    assert!(matches!(
        host.mount(&clients.tab, parent, FRAME),
        Err(clast_browser_view::Error::NoView(_))
    ));
    drive(runtime, async {
        eventually(async {
            while clients.agent.usage().await.unwrap().unloaded_tabs != 1 {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await;
        clients.assert_shared_tab(revision).await;
        let awake = clients.assert_reloaded(revision).await;
        assert_eq!(clients.agent.usage().await.unwrap().unloaded_tabs, 0);
        awake
    })
}

async fn two_clients_keep_the_same_tab_across_host_loss(
    clients: &mut Clients,
    revision: u64,
    replacement: impl Future<Output = clast_browser_view::Result<AppKitHost>>,
) -> AppKitHost {
    let host = replacement.await.unwrap();
    clients.assert_reloaded(revision).await;
    host
}

struct Clients {
    app: Client,
    agent: Client,
    tab: Tab,
}

impl Clients {
    /// The app acts for the person with the host token; the agent has the
    /// agents' token.
    async fn connect(socket: &std::path::Path, grant: &WorkspaceGrant) -> Self {
        let mut app = Client::connect(socket, &grant.host_token).await.unwrap();
        let agent = Client::connect(socket, &grant.token).await.unwrap();
        let tab = app.open_tab(Some(FIRST)).await.unwrap();
        Self { app, agent, tab }
    }

    async fn assert_shared_tab(&mut self, revision: u64) {
        self.assert_listed([(SECOND, "Second"); 2], revision).await;
    }

    /// The address and title the app and the agent have of the tab.
    async fn assert_listed(&mut self, shown: [(&str, &str); 2], revision: u64) {
        for (client, (url, title)) in [&mut self.app, &mut self.agent].into_iter().zip(shown) {
            let visible = client.list_tabs().await.unwrap();
            assert_eq!(visible.len(), 1);
            assert_eq!(visible[0].tab, self.tab);
            assert_eq!(visible[0].url, url);
            assert_eq!(visible[0].title.text, title);
            assert_eq!(visible[0].revision, revision);
        }
    }

    async fn assert_reloaded(&mut self, revision: u64) -> u64 {
        let reloaded = assert_reloaded(&mut self.agent, &self.tab, revision, SECOND).await;
        assert!(reloaded.content.text.contains("Second document"));
        self.assert_shared_tab(reloaded.revision).await;
        reloaded.revision
    }

    async fn wait_for_host_loss(&mut self, revision: u64) {
        wait_for_host_loss(&mut self.agent, &self.tab).await;
        // Nobody can say what of them is a password now, so the agent gets
        // only the site (#1022), and a `data:` address has none.
        let shown = [(SECOND, "Second"), ("[secret]", "[secret]")];
        self.assert_listed(shown, revision).await;
    }
}

async fn assert_reloaded(client: &mut Client, tab: &Tab, revision: u64, url: &str) -> Snapshot {
    let reloaded = client.snapshot(tab).await.unwrap();
    assert!(reloaded.revision > revision);
    assert_eq!(
        client.take_notice(),
        Some(Notice::Reloaded {
            tab: tab.0.clone(),
            url: url.into(),
        })
    );
    reloaded
}

async fn wait_for_host_loss(client: &mut Client, tab: &Tab) {
    eventually(async {
        loop {
            if let Err(error) = client.snapshot(tab).await {
                assert_eq!(error.code(), Some(ErrorCode::HostUnavailable));
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await;
}

async fn eventually(work: impl Future<Output = ()>) {
    tokio::time::timeout(Duration::from_secs(4), work)
        .await
        .unwrap();
}

fn viewport_follows_the_tab(
    runtime: &tokio::runtime::Runtime,
    clients: &mut Clients,
    host: &AppKitHost,
    parent: &NSView,
) {
    use clast_browser_sdk::{Capability, Viewport};
    use objc2_app_kit::NSAutoresizingMaskOptions as Mask;

    let view = parent
        .subviews()
        .firstObject()
        .unwrap()
        .downcast::<WKWebView>()
        .unwrap();
    let tab = &clients.tab;
    let agent = &mut clients.agent;
    let caps = drive(runtime, agent.workspace_capabilities()).unwrap();
    assert!(caps.capabilities.contains(&Capability::SetViewport));
    let phone = Some(Viewport::new(393, 852, 3.0));
    host.park(tab).unwrap();
    evaluate(
        &view,
        "const report = document.body.appendChild(document.createElement('p'));
         addEventListener('resize', () => {
             report.textContent = [innerWidth, innerHeight, devicePixelRatio].join('x')
         })",
    );
    drive(runtime, agent.set_viewport(tab, phone)).unwrap();
    let snapshot = drive(runtime, agent.snapshot(tab)).unwrap();
    assert!(
        snapshot.content.text.contains("393x852x3"),
        "{}",
        snapshot.content.text
    );
    host.mount(tab, parent, FRAME).unwrap();
    // The shell sizes the parent first. AppKit resizes its subviews before
    // the shell mounts the page again with fresh bounds.
    let mask = view.autoresizingMask();
    let original = parent.frame().size;
    view.setAutoresizingMask(Mask::ViewWidthSizable | Mask::ViewHeightSizable);
    parent.setFrameSize(NSSize::new(original.width + 70.0, original.height + 40.0));
    assert_eq!(view.frame().size, NSSize::new(393.0, 852.0));
    parent.setFrameSize(original);
    view.setAutoresizingMask(mask);
    let resized = Bounds {
        width: 543.0,
        height: 321.0,
        ..FRAME
    };
    host.set_bounds(tab, resized).unwrap();
    assert_eq!(view.frame().size, NSSize::new(393.0, 852.0));
    assert_eq!(view.frame().origin.y + 852.0, resized.y + resized.height);
    let screenshot = drive(runtime, agent.screenshot(tab)).unwrap();
    let decoder = png::Decoder::new(std::io::Cursor::new(screenshot.png));
    assert_eq!(decoder.read_info().unwrap().info().size(), (1179, 2556));
    drive(runtime, agent.set_viewport(tab, None)).unwrap();
    assert_eq!(
        view.frame(),
        NSRect::new(
            NSPoint::new(resized.x, resized.y),
            NSSize::new(resized.width, resized.height)
        )
    );
    host.set_bounds(tab, FRAME).unwrap();
    assert_eq!(view.frame().size, NSSize::new(FRAME.width, FRAME.height));
    drive(runtime, agent.set_viewport(tab, phone)).unwrap();
    println!("viewport_follows_the_tab passed");
}

fn resize_focus_inspect_and_detach(
    host: &AppKitHost,
    tab: &Tab,
    window: &NSWindow,
    parent: &NSView,
    daemon: &Daemon,
) {
    let view = parent
        .subviews()
        .firstObject()
        .unwrap()
        .downcast::<WKWebView>()
        .unwrap();
    let resized = Bounds {
        width: 512.0,
        height: 320.0,
        ..FRAME
    };
    host.set_bounds(tab, resized).unwrap();
    assert_eq!(
        view.frame(),
        NSRect::new(NSPoint::new(12.0, 16.0), NSSize::new(512.0, 320.0))
    );
    host.focus(tab).unwrap();
    let focused = window
        .firstResponder()
        .unwrap()
        .downcast::<NSView>()
        .unwrap();
    assert!(
        focused.isDescendantOf(&view),
        "the tab owns the first responder"
    );

    // SAFETY: this fixture uses macOS 13.3+ on the AppKit thread.
    assert!(!unsafe { view.isInspectable() });
    host.devtools(tab, true).unwrap();
    assert!(unsafe { view.isInspectable() });
    // Too small to dock, so WebKit opens its inspector in a window.
    assert!(!host.inspector_open(tab));
    host.inspector(tab, true).unwrap();
    let deadline = std::time::Instant::now() + Duration::from_secs(10);
    while !host.inspector_open(tab) {
        assert!(
            std::time::Instant::now() < deadline,
            "inspector did not open"
        );
        autoreleasepool(|_| {
            NSRunLoop::mainRunLoop().runUntilDate(&NSDate::dateWithTimeIntervalSinceNow(0.01))
        });
    }
    daemon.assert_no_process_tree_tcp_listeners();
    host.unmount(tab).unwrap();
    assert!(!host.inspector_open(tab), "unmounting closes the inspector");
    host.unmount(tab).unwrap();
    assert!(!unsafe { view.isInspectable() });
    assert_eq!(parent.subviews().count(), 0);
    host.mount(tab, parent, FRAME).unwrap();
    println!("resize_focus_inspect_and_detach passed");
}

fn test_window(mtm: MainThreadMarker, style: NSWindowStyleMask) -> Retained<NSWindow> {
    // SAFETY: this is the AppKit thread and Retained owns the window.
    unsafe {
        let window = NSWindow::initWithContentRect_styleMask_backing_defer(
            NSWindow::alloc(mtm),
            NSRect::new(NSPoint::ZERO, NSSize::new(640.0, 480.0)),
            style,
            NSBackingStoreType::Buffered,
            false,
        );
        window.setReleasedWhenClosed(false);
        window
    }
}

fn drive<T: Send>(runtime: &tokio::runtime::Runtime, work: impl Future<Output = T> + Send) -> T {
    std::thread::scope(|scope| {
        let task = scope.spawn(|| {
            runtime.block_on(async { tokio::time::timeout(Duration::from_secs(45), work).await })
        });
        let appkit = NSRunLoop::mainRunLoop();
        while !task.is_finished() {
            autoreleasepool(|_| appkit.runUntilDate(&NSDate::dateWithTimeIntervalSinceNow(0.01)));
        }
        task.join().unwrap().expect("native fixture timed out")
    })
}

struct Daemon {
    state: tempfile::TempDir,
    socket: std::path::PathBuf,
    child: Child,
}

impl Daemon {
    fn assert_no_process_tree_tcp_listeners(&self) {
        let daemon = self.child.id();
        let ps = Command::new("ps")
            .args(["-axo", "pid=,ppid="])
            .output()
            .unwrap();
        assert!(ps.status.success());
        let processes = String::from_utf8(ps.stdout).unwrap();
        let mut pids = vec![daemon, std::process::id()];
        let mut index = 0;
        while index < pids.len() {
            let parent = pids[index];
            pids.extend(processes.lines().filter_map(|line| {
                let mut fields = line.split_whitespace();
                let child: u32 = fields.next()?.parse().ok()?;
                (fields.next()?.parse::<u32>().ok()? == parent).then_some(child)
            }));
            index += 1;
        }
        let list = pids
            .iter()
            .map(u32::to_string)
            .collect::<Vec<_>>()
            .join(",");
        let listeners = Command::new("lsof")
            .args(["-nP", "-a", "-iTCP", "-sTCP:LISTEN", "-p", &list])
            .output()
            .unwrap();
        assert_eq!(
            listeners.status.code(),
            Some(1),
            "{}",
            String::from_utf8_lossy(&listeners.stdout)
        );
        assert!(
            listeners.stderr.is_empty(),
            "{}",
            String::from_utf8_lossy(&listeners.stderr)
        );
    }

    async fn start() -> Self {
        let state = tempfile::tempdir().unwrap();
        let socket = state.path().join("browser.sock");
        let child = Command::new(env!("CARGO_BIN_EXE_clast-browserd"))
            .arg("--socket")
            .arg(&socket)
            .arg("--state-dir")
            .arg(state.path())
            .stdout(Stdio::null())
            .spawn()
            .unwrap();
        let mut daemon = Self {
            state,
            socket,
            child,
        };
        tokio::time::timeout(Duration::from_secs(60), async {
            while tokio::net::UnixStream::connect(daemon.socket())
                .await
                .is_err()
            {
                assert!(
                    daemon.child.try_wait().unwrap().is_none(),
                    "clast-browserd exited before listening"
                );
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .expect("clast-browserd did not start");
        daemon
    }

    fn socket(&self) -> &std::path::Path {
        &self.socket
    }

    async fn owner(&self) -> Client {
        let owner = std::fs::read_to_string(self.state.path().join("owner-token")).unwrap();
        Client::connect(self.socket(), &owner).await.unwrap()
    }

    async fn workspace(&self) -> WorkspaceGrant {
        let owner = std::fs::read_to_string(self.state.path().join("owner-token")).unwrap();
        Client::connect(self.socket(), &owner)
            .await
            .unwrap()
            .create_workspace_on(WorkspaceOptions::new(WorkspaceEngine::Hosted))
            .await
            .unwrap()
    }
}

impl Drop for Daemon {
    fn drop(&mut self) {
        // Give the daemon time to reap its Chromium child and profile.
        if self.child.try_wait().is_ok_and(|status| status.is_none()) {
            let _ = Command::new("kill")
                .arg(self.child.id().to_string())
                .status();
            let deadline = std::time::Instant::now() + Duration::from_secs(10);
            while std::time::Instant::now() < deadline {
                if self.child.try_wait().is_ok_and(|status| status.is_some()) {
                    return;
                }
                std::thread::sleep(Duration::from_millis(20));
            }
            let _ = self.child.kill();
        }
        let _ = self.child.wait();
    }
}
