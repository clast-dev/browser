//! The sidebar's Browser sessions section against a real service: the
//! Active and Settled groups, End with Undo, End without it, Revive and the
//! open state kept on disk, and showing a tab the app hosts out of sight
//! (#23). Set `CLAST_SHELL_CAPTURE_DIR` to save
//! `sessions-section.png`.

use std::panic::{AssertUnwindSafe, catch_unwind};
use std::path::{Path, PathBuf};
use std::time::Duration;

use clast_browser_sdk::{Client, Endpoint, HumanReason, SessionInfo, SessionState, Tab};
use clast_browser_shell::alerts::{Alerts, Permission, Step, Target};
use clast_browser_shell::instance::{Claim, Request, claim};
use clast_browser_shell::{Shell, host_workspace, open_shell};
use gpui::{AppContext as _, AsyncApp, Entity, WindowHandle};
use gpui_component::Root;
use objc2::{ClassType as _, MainThreadMarker, rc::Retained, runtime::NSObjectProtocol as _};
use objc2_app_kit::{
    NSApplication, NSEvent, NSEventModifierFlags, NSEventType, NSImageView, NSView, NSWindow,
};
use objc2_foundation::{NSPoint, NSString};
use objc2_web_kit::WKWebView;
use raw_window_handle::{HasWindowHandle, RawWindowHandle};

struct Env<'a> {
    window: WindowHandle<Root>,
    shell: Entity<Shell>,
    endpoint: Endpoint,
    runtime: &'a tokio::runtime::Runtime,
}

async fn wait_for<T>(
    cx: &mut AsyncApp,
    label: &str,
    mut check: impl FnMut(&mut AsyncApp) -> Option<T>,
) -> T {
    // The window reads the list every few seconds.
    for _ in 0..1200 {
        if let Some(result) = check(cx) {
            return result;
        }
        cx.background_executor()
            .timer(Duration::from_millis(25))
            .await;
    }
    panic!("timed out waiting for {label}");
}

impl Env<'_> {
    fn counts(&self, cx: &mut AsyncApp) -> (usize, usize) {
        cx.read_entity(&self.shell, |shell, _| shell.session_counts())
    }

    async fn counts_become(&self, cx: &mut AsyncApp, label: &str, want: (usize, usize)) {
        wait_for(cx, label, |cx| (self.counts(cx) == want).then_some(())).await;
    }

    fn act(&self, cx: &mut AsyncApp, act: impl FnOnce(&mut Shell, &mut gpui::Context<Shell>)) {
        cx.update_entity(&self.shell, act);
    }

    async fn sessions(&self) -> Vec<SessionInfo> {
        let endpoint = self.endpoint.clone();
        self.runtime
            .spawn(async move { endpoint.list_sessions().await.unwrap() })
            .await
            .unwrap()
    }

    async fn state(&self, id: &str) -> Option<SessionState> {
        let all = self.sessions().await;
        all.iter().find(|s| s.id == id).map(|s| s.state)
    }

    /// An explicit workspace and its id; the client keeps it active.
    async fn workspace(&self) -> (String, Client) {
        let before: Vec<_> = self.sessions().await.into_iter().map(|s| s.id).collect();
        let endpoint = self.endpoint.clone();
        let (token, socket) = self
            .runtime
            .spawn(async move { (endpoint.workspace_token().await.unwrap(), endpoint.socket) })
            .await
            .unwrap();
        let id = self
            .sessions()
            .await
            .into_iter()
            .map(|s| s.id)
            .find(|id| !before.contains(id))
            .expect("the new workspace is listed");
        let client = self
            .runtime
            .spawn(async move { Client::connect(socket, &token).await.unwrap() })
            .await
            .unwrap();
        (id, client)
    }
}

fn native_window(cx: &mut AsyncApp, window: WindowHandle<Root>) -> Retained<NSWindow> {
    window
        .update(cx, |_, window, _| {
            let RawWindowHandle::AppKit(handle) = window.window_handle().unwrap().as_raw() else {
                panic!("the native test needs an AppKit window");
            };
            // SAFETY: GPUI owns this main-thread AppKit view.
            unsafe { handle.ns_view.cast::<NSView>().as_ref() }
                .window()
                .unwrap()
        })
        .unwrap()
}

/// The agent's navigation of `tab` to `url`, and the agent back.
async fn navigate(
    env: &Env<'_>,
    mut agent: Client,
    tab: &Tab,
    url: &str,
) -> (Client, clast_browser_sdk::Result<()>) {
    let (tab, url) = (tab.clone(), url.to_owned());
    env.runtime
        .spawn(async move {
            let navigated = agent.navigate(&tab, &url).await;
            (agent, navigated)
        })
        .await
        .unwrap()
}

/// The view that draws a watched tab's frames over the page area.
fn watch_view(window: &NSWindow) -> Option<Retained<NSImageView>> {
    fn find(view: Retained<NSView>) -> Option<Retained<NSImageView>> {
        let subviews = view.subviews();
        view.downcast::<NSImageView>()
            .ok()
            .or_else(|| subviews.iter().find_map(find))
    }
    find(window.contentView()?)
}

/// A left mouse down at the middle of `view`, through the app's event
/// dispatch: never the window server, so nothing else sees it.
fn send_mouse_down(view: &NSView) {
    let window = view.window().unwrap();
    let bounds = view.bounds();
    let middle = NSPoint::new(
        bounds.origin.x + bounds.size.width / 2.0,
        bounds.origin.y + bounds.size.height / 2.0,
    );
    let point = view.convertPoint_toView(middle, None);
    let event = NSEvent::mouseEventWithType_location_modifierFlags_timestamp_windowNumber_context_eventNumber_clickCount_pressure(
        NSEventType::LeftMouseDown, point, NSEventModifierFlags::empty(), 0., window.windowNumber(), None, 1, 1, 1.,
    )
    .unwrap();
    NSApplication::sharedApplication(MainThreadMarker::new().unwrap()).sendEvent(&event);
}

/// A key press through the app's event dispatch, as [`send_mouse_down`].
fn send_key(window: &NSWindow, text: &str, code: u16) {
    send_chord(window, text, code, NSEventModifierFlags::empty());
}

/// [`send_key`] with modifier keys held.
fn send_chord(window: &NSWindow, text: &str, code: u16, held: NSEventModifierFlags) {
    let chars = NSString::from_str(text);
    let event = NSEvent::keyEventWithType_location_modifierFlags_timestamp_windowNumber_context_characters_charactersIgnoringModifiers_isARepeat_keyCode(
        NSEventType::KeyDown,
        NSPoint::ZERO,
        held,
        0.,
        window.windowNumber(),
        None,
        &chars,
        &chars,
        false,
        code,
    )
    .unwrap();
    NSApplication::sharedApplication(MainThreadMarker::new().unwrap()).sendEvent(&event);
}

/// Waits until the page's one field holds `want`, as the agent reads it;
/// `Err` with the last snapshot when it does not within 5 s.
async fn field_value(
    env: &Env<'_>,
    mut agent: Client,
    tab: &Tab,
    want: &str,
) -> (Client, Result<(), String>) {
    let (tab, line) = (
        tab.clone(),
        format!(r#"textbox "Field" [ref=e1]: "{want}""#),
    );
    env.runtime
        .spawn(async move {
            for _ in 0..200 {
                let text = agent.snapshot(&tab).await.unwrap().content.text;
                if text.contains(&line) {
                    return (agent, Ok(()));
                }
                tokio::time::sleep(Duration::from_millis(25)).await;
            }
            let text = agent.snapshot(&tab).await.unwrap().content.text;
            (agent, Err(text))
        })
        .await
        .unwrap()
}

/// The WebKit page views in `window`.
fn web_views(window: &NSWindow) -> usize {
    fn count(view: &NSView) -> usize {
        let own = usize::from(view.isKindOfClass(WKWebView::class()));
        own + view.subviews().iter().map(|v| count(&v)).sum::<usize>()
    }
    window.contentView().map_or(0, |view| count(&view))
}

type Agent = std::sync::Arc<tokio::sync::Mutex<Client>>;

/// The hidden page's text: the id it drew at load, and its tick count.
async fn backstage_page(env: &Env<'_>, agent: &Agent, tab: &Tab) -> (String, u64) {
    let (agent, tab) = (agent.clone(), tab.clone());
    let text = env
        .runtime
        .spawn(async move {
            agent
                .lock()
                .await
                .snapshot(&tab)
                .await
                .unwrap()
                .content
                .text
        })
        .await
        .unwrap();
    let line = text
        .lines()
        .find_map(|line| line.split_once("load ").map(|(_, rest)| rest.to_owned()))
        .unwrap_or_else(|| panic!("the page shows its load id:\n{text}"));
    let (id, ticks) = line.split_once(" tick ").unwrap();
    let ticks = ticks.trim_matches(|c: char| !c.is_ascii_digit());
    (id.to_owned(), ticks.parse().unwrap())
}

/// #23: a WebKit workspace this app hosts out of sight. The sessions
/// section offers its tab; watching it moves the live view into the page
/// area, without a reload, and stopping parks it again, still running.
async fn show_a_backstage_tab(
    cx: &mut AsyncApp,
    env: &Env<'_>,
    state_dir: &Path,
    native: &NSWindow,
) {
    // This test is the app the service hands WebKit workspaces to.
    let Claim::First(instance) =
        claim(&env.endpoint.socket, Request::Open { activate: false }).unwrap()
    else {
        panic!("another app serves this test's service");
    };
    let mut requests = {
        let _runtime = env.runtime.enter();
        instance.serve().unwrap()
    };
    let owner = std::fs::read_to_string(state_dir.join("owner-token")).unwrap();
    let socket = env.endpoint.socket.clone();
    let grant = env.runtime.spawn(async move {
        let mut owner = Client::connect(&socket, &owner).await.unwrap();
        let grant = owner.create_webkit_workspace().await.unwrap();
        (owner, grant)
    });
    let Some(Request::Host { token, store }) = env
        .runtime
        .spawn(async move { requests.recv().await })
        .await
        .unwrap()
    else {
        panic!("the service hands the workspace to the app");
    };
    let (endpoint, handle) = (env.endpoint.clone(), env.runtime.handle().clone());
    cx.update(|cx| host_workspace(cx, &handle, Ok(endpoint), &token, store.as_deref()));
    let (mut owner, grant) = grant.await.unwrap();
    let socket = env.endpoint.socket.clone();
    let token = grant.token.clone();
    let page = "data:text/html,<title>backstage</title><p id=p></p><script>\
                const id=Math.random().toString(36).slice(2);let n=0;\
                setInterval(()=>{p.textContent='load '+id+' tick '+(++n)},50)</script>";
    let (agent, tab) = env
        .runtime
        .spawn(async move {
            let mut agent = Client::connect(socket, &token).await.unwrap();
            let tab = agent.open_tab(Some(page)).await.unwrap();
            (Agent::new(agent.into()), tab)
        })
        .await
        .unwrap();
    let banner = wait_for(cx, "the backstage tab offered to watch", |cx| {
        cx.read_entity(&env.shell, |shell, cx| {
            shell.watch_offer(&grant.workspace, &tab, cx)
        })
    })
    .await;
    assert!(banner.ends_with(" · WebKit"), "banner: {banner}");
    let own_views = web_views(native);
    let (loaded, before) = backstage_page(env, &agent, &tab).await;

    let (workspace, shown) = (grant.workspace.clone(), tab.clone());
    env.act(cx, |shell, cx| {
        shell.watch_tab(workspace, shown, banner, cx)
    });
    // The page area lays out when the window draws, which an occluded one
    // does not.
    native.orderFrontRegardless();
    wait_for(cx, "the backstage view in the window", |_| {
        (web_views(native) == own_views + 1).then_some(())
    })
    .await;
    cx.background_executor()
        .timer(Duration::from_millis(500))
        .await;
    capture(native, "show-backstage-tab");
    let (id, shown_ticks) = backstage_page(env, &agent, &tab).await;
    assert_eq!(id, loaded, "showing the tab reloaded it");
    assert!(shown_ticks > before, "the shown page runs");

    env.act(cx, |shell, cx| shell.stop_watching(cx));
    wait_for(cx, "the view back in the backstage", |_| {
        (web_views(native) == own_views).then_some(())
    })
    .await;
    cx.background_executor()
        .timer(Duration::from_millis(500))
        .await;
    let (id, parked) = backstage_page(env, &agent, &tab).await;
    assert_eq!(id, loaded, "parking the tab reloaded it");
    assert!(parked > shown_ticks, "the parked page runs");
    let workspace = grant.workspace.clone();
    env.runtime
        .spawn(async move { owner.end_session(&workspace).await.unwrap() })
        .await
        .unwrap();
    println!("ok show_a_backstage_tab_and_park_it_again");
}

fn capture(window: &NSWindow, name: &str) {
    let Some(dir) = std::env::var_os("CLAST_SHELL_CAPTURE_DIR") else {
        return;
    };
    let path = PathBuf::from(dir).join(format!("{name}.png"));
    let status = std::process::Command::new("screencapture")
        .args(["-x", "-o", "-l", &window.windowNumber().to_string()])
        .arg(&path)
        .status()
        .unwrap();
    assert!(status.success(), "screencapture {name}: {status}");
}

async fn check(cx: &mut AsyncApp, env: Env<'_>, state_dir: PathBuf) {
    let native = native_window(cx, env.window);
    // An occluded GPUI window does not draw its frames.
    native.orderFrontRegardless();
    let token = wait_for(cx, "the shell's workspace", |cx| {
        cx.read_entity(&env.shell, |shell, _| {
            shell.workspace_token().map(str::to_owned)
        })
    })
    .await;
    let socket = env.endpoint.socket.clone();
    // An agent connection keeps the shell's own workspace from settling.
    let _own = env
        .runtime
        .spawn(async move { Client::connect(socket, &token).await.unwrap() })
        .await
        .unwrap();
    let (first, first_client) = env.workspace().await;
    let (second, _second) = env.workspace().await;
    // No agent connects to this one, so it settles.
    let endpoint = env.endpoint.clone();
    env.runtime
        .spawn(async move { endpoint.workspace_token().await.unwrap() })
        .await
        .unwrap();
    let mut settled = None;
    for _ in 0..80 {
        let all = env.sessions().await;
        if let Some(s) = all.iter().find(|s| s.state == SessionState::Settled) {
            settled = Some(s.id.clone());
            break;
        }
        cx.background_executor()
            .timer(Duration::from_millis(250))
            .await;
    }
    let settled = settled.expect("an unconnected session settles");

    // The shell's own workspace, two agents' and one settled.
    env.counts_become(cx, "the groups", (3, 1)).await;
    assert!(!cx.read_entity(&env.shell, |shell, _| shell.sessions_open()));
    env.act(cx, |shell, cx| shell.toggle_sessions(cx));
    assert!(clast_browser_shell::sessions::section_open(&state_dir));
    cx.background_executor()
        .timer(Duration::from_millis(500))
        .await;
    capture(&native, "sessions-section");
    if std::env::var_os("CLAST_SHELL_CAPTURE_DIR").is_some() {
        // #20: the hover card with the avatar, over the first Active row of
        // the default 960 × 640 window. A synthetic move leaves the person's
        // cursor alone.
        let hover = |cx: &mut AsyncApp, at: (f32, f32)| {
            env.window
                .update(cx, |_, window, cx| {
                    window.simulate_mouse_move(gpui::point(gpui::px(at.0), gpui::px(at.1)), cx);
                })
                .unwrap();
        };
        hover(cx, (100., 397.));
        cx.background_executor()
            .timer(Duration::from_millis(1500))
            .await;
        capture(&native, "session-hover-card");
        hover(cx, (600., 300.));
    }
    println!("ok sessions_groups_count_active_and_settled");

    // End then Undo keeps the session.
    env.act(cx, |shell, cx| shell.end_session(first.clone(), cx));
    assert_eq!(env.counts(cx), (2, 1), "End removes the row at once");
    for _ in 0..80 {
        if env.state(&first).await == Some(SessionState::Ending) {
            break;
        }
        cx.background_executor()
            .timer(Duration::from_millis(25))
            .await;
    }
    assert_eq!(env.state(&first).await, Some(SessionState::Ending));
    env.act(cx, |shell, cx| shell.undo_end(cx));
    assert_eq!(env.counts(cx), (3, 1), "Undo brings the row back");
    cx.background_executor().timer(Duration::from_secs(1)).await;
    assert_eq!(env.state(&first).await, Some(SessionState::Active));
    println!("ok end_then_undo_keeps_the_session");

    // #9: watch a headless Chromium tab live, follow its navigation, stop.
    let page = |text: &str| format!("data:text/html,<h1 style='font-size:120px'>{text}</h1>");
    let (tab, agent) = {
        let (url, mut agent) = (page("first"), first_client);
        env.runtime
            .spawn(async move { (agent.open_tab(Some(&url)).await.unwrap(), agent) })
            .await
            .unwrap()
    };
    let banner = wait_for(cx, "the tab offered to watch", |cx| {
        cx.read_entity(&env.shell, |shell, cx| shell.watch_offer(&first, &tab, cx))
    })
    .await;
    assert!(banner.ends_with(" · Chromium"), "banner: {banner}");
    let watched = tab.clone();
    env.act(cx, |shell, cx| {
        shell.watch_tab(first.clone(), watched, banner, cx)
    });
    let frame =
        |cx: &mut AsyncApp| cx.read_entity(&env.shell, |shell, _| shell.watched_frame().cloned());
    let shown = wait_for(cx, "the first frame", |cx| frame(cx)).await;
    cx.background_executor()
        .timer(Duration::from_millis(300))
        .await;
    capture(&native, "watch-headless-tab");
    let agent = {
        let (url, tab, mut agent) = (page("second"), tab.clone(), agent);
        env.runtime
            .spawn(async move {
                agent.navigate(&tab, &url).await.unwrap();
                agent
            })
            .await
            .unwrap()
    };
    let shown = wait_for(cx, "a frame after navigation", |cx| {
        frame(cx).filter(|png| !std::sync::Arc::ptr_eq(png, &shown))
    })
    .await;
    capture(&native, "watch-after-navigation");

    // #10: a click in the frame takes the tab, keys type into the page,
    // and Hand back returns it to the agent.
    let field = "data:text/html,<input aria-label=Field style='position:fixed;left:0;top:0;\
                 width:100vw;height:100vh;font-size:60px'>";
    let (agent, navigated) = navigate(&env, agent, &tab, field).await;
    navigated.unwrap();
    let shown = wait_for(cx, "a frame of the field", |cx| {
        frame(cx).filter(|png| !std::sync::Arc::ptr_eq(png, &shown))
    })
    .await;
    // The view appears when the window draws, which an occluded one does not.
    native.orderFrontRegardless();
    let view = wait_for(cx, "the watch view", |_| watch_view(&native)).await;
    send_mouse_down(&view);
    // #14: typed before the service has answered the click, the keys
    // wait for the page's text input and then reach the page in order.
    assert!(!cx.read_entity(&env.shell, |shell, _| shell.driving()));
    for (text, code) in [("h", 4), ("i", 34)] {
        send_key(&native, text, code);
    }
    wait_for(cx, "the person to drive the tab", |cx| {
        cx.read_entity(&env.shell, |shell, _| shell.driving().then_some(()))
    })
    .await;
    let (agent, value) = field_value(&env, agent, &tab, "hi").await;
    value.unwrap_or_else(|text| panic!("the keys did not reach the page:\n{text}"));
    // #14: ⌘A selects the field's text in the page, and the next key,
    // through the window's input method, replaces it.
    send_chord(&native, "a", 0, NSEventModifierFlags::Command);
    send_key(&native, "x", 7);
    let (agent, value) = field_value(&env, agent, &tab, "x").await;
    value.unwrap_or_else(|text| panic!("⌘A did not select the field's text:\n{text}"));
    let (agent, refused) = navigate(&env, agent, &tab, &page("agent")).await;
    let refused = refused.expect_err("the agent navigated a driven tab");
    assert_eq!(
        refused.code(),
        Some(clast_browser_sdk::ErrorCode::UnderHumanControl)
    );
    // The frame stream shows the typed text.
    wait_for(cx, "a streamed frame", |cx| {
        frame(cx).filter(|frame| {
            !std::sync::Arc::ptr_eq(frame, &shown) && frame.starts_with(b"\xff\xd8")
        })
    })
    .await;
    cx.background_executor()
        .timer(Duration::from_millis(500))
        .await;
    capture(&native, "watch-driving");
    env.act(cx, |shell, cx| shell.hand_back_watched(cx));
    assert!(!cx.read_entity(&env.shell, |shell, _| shell.driving()));
    let mut agent = Some(agent);
    for attempt in 0.. {
        let (back, navigated) = navigate(&env, agent.take().unwrap(), &tab, &page("agent")).await;
        agent = Some(back);
        match navigated {
            Ok(()) => break,
            Err(_) if attempt < 80 => {
                cx.background_executor()
                    .timer(Duration::from_millis(25))
                    .await;
            }
            Err(error) => panic!("the tab was not handed back: {error}"),
        }
    }
    println!("ok drive_a_watched_tab_and_hand_it_back");
    env.act(cx, |shell, cx| shell.stop_watching(cx));
    assert!(cx.read_entity(&env.shell, |shell, _| shell.watched().is_none()));
    println!("ok watch_a_headless_tab_follows_navigation_and_stops");

    // The open section reads stats: the browser's totals with memory on
    // this Mac, and the watched tab's heap in its session's hover card.
    let totals = wait_for(cx, "the browser's totals", |cx| {
        cx.read_entity(&env.shell, |shell, _| shell.stats_totals())
            .filter(|t| t.contains("Memory"))
    })
    .await;
    assert!(totals.starts_with("CPU ≈"), "totals: {totals}");
    let heap = format!("{}: ≈", tab.0);
    wait_for(cx, "the tab's heap in the hover card", |cx| {
        let card = cx.read_entity(&env.shell, |shell, _| shell.session_card(&first));
        card.filter(|lines| {
            lines
                .iter()
                .any(|l| l.starts_with(&heap) && l.ends_with(" JS heap"))
        })
    })
    .await;
    capture(&native, "sessions-stats");
    println!("ok the_section_shows_tab_and_browser_stats");

    // #11: an agent asks for the person once; opening the alert watches
    // its headless tab, and a gone tab opens the session's row instead.
    let asking = {
        let (tab, mut agent) = (tab.clone(), agent.expect("the agent is back"));
        env.runtime
            .spawn(async move {
                let first = agent.request_human(&tab, HumanReason::Login, None).await;
                let again = agent.request_human(&tab, HumanReason::Login, None).await;
                assert_eq!(first.unwrap(), again.unwrap(), "one request per tab");
                agent
            })
            .await
            .unwrap()
    };
    let mut alerts = Alerts::new(Permission::Granted);
    let steps = alerts.update(&env.sessions().await);
    let [Step::Notify(alert)] = &steps[..] else {
        panic!("one notification for the request: {steps:?}");
    };
    assert_eq!(
        (alert.session.as_str(), &alert.tab),
        (first.as_str(), &tab.0)
    );
    assert!(alert.text.ends_with("needs you: sign in"), "{}", alert.text);
    assert_eq!(alerts.update(&env.sessions().await), []);
    let watched = |cx: &mut AsyncApp| {
        cx.read_entity(&env.shell, |shell, _| {
            shell.watched().map(|(s, t)| (s.to_owned(), t.clone()))
        })
    };
    // A click names only "<session>/<request>", as after an app restart:
    // the request's tab comes from a fresh session list.
    let (session, request) = (alert.session.clone(), alert.request.clone());
    env.act(cx, |shell, cx| {
        shell.reveal_request(session, Target::Request(request), cx)
    });
    let want = (first.clone(), tab.clone());
    wait_for(
        cx,
        "opening the alert by request id watches its tab",
        |cx| (watched(cx).as_ref() == Some(&want)).then_some(()),
    )
    .await;
    // A tab opened just before the click is found, though the window's
    // last session list does not have it yet.
    let (newer, agent) = {
        let mut agent = asking;
        env.runtime
            .spawn(async move { (agent.open_tab(None).await.unwrap(), agent) })
            .await
            .unwrap()
    };
    let (session, newer_id) = (first.clone(), newer.0.clone());
    env.act(cx, |shell, cx| {
        shell.reveal_request(session, Target::Tab(newer_id), cx)
    });
    let want = (first.clone(), newer.clone());
    wait_for(cx, "opening an alert on a brand-new tab watches it", |cx| {
        (watched(cx).as_ref() == Some(&want)).then_some(())
    })
    .await;
    env.act(cx, |shell, cx| {
        shell.stop_watching(cx);
        shell.toggle_sessions(cx);
    });
    assert!(!cx.read_entity(&env.shell, |shell, _| shell.sessions_open()));
    env.act(cx, |shell, cx| {
        shell.reveal_request(first.clone(), Target::Tab("t999".into()), cx)
    });
    wait_for(cx, "a gone tab opens the sessions section", |cx| {
        cx.read_entity(&env.shell, |shell, _| shell.sessions_open())
            .then_some(())
    })
    .await;
    assert!(watched(cx).is_none());
    drop(agent);
    println!("ok an_alert_opens_its_tab_or_the_sessions_row");

    // End without Undo: the service closes it after its grace.
    env.act(cx, |shell, cx| shell.end_session(second.clone(), cx));
    assert_eq!(env.counts(cx), (2, 1));
    let mut closed = false;
    for _ in 0..80 {
        if env.state(&second).await.is_none() {
            closed = true;
            break;
        }
        cx.background_executor()
            .timer(Duration::from_millis(250))
            .await;
    }
    assert!(
        closed,
        "the service closes an ended session after its grace"
    );
    env.counts_become(cx, "the closed session to stay gone", (2, 1))
        .await;
    println!("ok end_without_undo_removes_the_session");

    // Revive moves the settled session to Active.
    env.act(cx, |shell, cx| shell.revive_session(settled.clone(), cx));
    env.counts_become(cx, "the revived session", (3, 0)).await;
    println!("ok revive_moves_a_settled_session_to_active");

    // Last: its session would change the counts above.
    show_a_backstage_tab(cx, &env, &state_dir, &native).await;
}

pub(crate) fn run() {
    let activation_watch = (!crate::native_focus::focus_tests_enabled())
        .then(crate::native_focus::ActivationWatch::start);
    let runtime = tokio::runtime::Runtime::new().unwrap();
    // Sessions settle quickly, and an agent's connection keeps one active.
    let settings = "[sessions]\nsettle_after = \"3s\"\n";
    let (daemon, endpoint) = runtime.block_on(crate::daemon::start_with_settings(Some(settings)));
    let state_dir = endpoint.state_dir.clone().unwrap();
    gpui_platform::application()
        .with_assets(clast_browser_shell::ShellAssets)
        .run(move |cx| {
            let window = open_shell(cx, runtime.handle(), Ok(endpoint.clone()), false);
            let shell = window
                .update(cx, |root, _, _| {
                    root.view().clone().downcast().ok().unwrap()
                })
                .unwrap();
            cx.spawn(async move |cx| {
                let result = {
                    let mut test = std::pin::pin!(async {
                        let env = Env {
                            window,
                            shell,
                            endpoint,
                            runtime: &runtime,
                        };
                        check(cx, env, state_dir).await;
                        if let Some(watch) = &activation_watch {
                            watch.assert_inactive();
                        }
                    });
                    std::future::poll_fn(|cx| {
                        catch_unwind(AssertUnwindSafe(|| test.as_mut().poll(cx))).map_or_else(
                            |panic| std::task::Poll::Ready(Err(panic)),
                            |poll| poll.map(Ok),
                        )
                    })
                    .await
                };
                drop(daemon);
                if result.is_err() {
                    std::process::exit(1);
                }
                cx.update(|cx| cx.quit());
            })
            .detach();
        });
}
