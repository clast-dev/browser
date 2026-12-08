//! The sidebar's Browser sessions section against a real service: the
//! Active and Settled groups, End with Undo, End without it, Revive and the
//! open state kept on disk, and showing a tab the app hosts out of sight
//! (#23). Set `CLAST_SHELL_CAPTURE_DIR` to save
//! `sessions-section.png`.

use std::cell::{Cell, RefCell};
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::path::{Path, PathBuf};
use std::ptr::NonNull;
use std::rc::Rc;
use std::time::Duration;

use block2::RcBlock;
use clast_browser_sdk::{
    Client, Endpoint, HumanReason, JoinGrant, SessionInfo, SessionState, Tab, WorkspaceEngine,
};
use clast_browser_shell::alerts::{About, Alerts, Permission, Step, Target, notification_target};
use clast_browser_shell::instance::{Claim, Request, claim};
use clast_browser_shell::{Shell, host_workspace, open_shell};
use gpui::{AppContext as _, AsyncApp, Entity, WindowHandle};
use gpui_component::Root;
use objc2::{ClassType as _, MainThreadMarker, rc::Retained, runtime::NSObjectProtocol as _};
use objc2_app_kit::{
    NSApplication, NSControlStateValueOn, NSEvent, NSEventModifierFlags, NSEventType, NSImageView,
    NSMenu, NSMenuDidBeginTrackingNotification, NSScreen, NSView, NSWindow,
};
use objc2_foundation::{NSNotification, NSNotificationCenter, NSPoint, NSString};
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

    /// A Chromium workspace and its id; the client keeps it active.
    async fn workspace(&self) -> (String, Client) {
        let before: Vec<_> = self.sessions().await.into_iter().map(|s| s.id).collect();
        let endpoint = self.endpoint.clone();
        let (token, socket) = self
            .runtime
            .spawn(async move {
                let token = endpoint
                    .workspace_token_on(Some(WorkspaceEngine::Chromium))
                    .await
                    .unwrap();
                (token, endpoint.socket)
            })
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
    send_mouse(view, NSEventType::LeftMouseDown, 0.0);
}

/// A mouse event of `kind` `dx` points right of the middle of `view`, as
/// [`send_mouse_down`]; a button event holds the button as AppKit does.
fn send_mouse(view: &NSView, kind: NSEventType, dx: f64) {
    let window = view.window().unwrap();
    let bounds = view.bounds();
    let middle = NSPoint::new(
        bounds.origin.x + bounds.size.width / 2.0 + dx,
        bounds.origin.y + bounds.size.height / 2.0,
    );
    let point = view.convertPoint_toView(middle, None);
    let pressure = if kind == NSEventType::MouseMoved {
        0.
    } else {
        1.
    };
    let event = NSEvent::mouseEventWithType_location_modifierFlags_timestamp_windowNumber_context_eventNumber_clickCount_pressure(
        kind, point, NSEventModifierFlags::empty(), 0., window.windowNumber(), None, 1, 1, pressure,
    )
    .unwrap();
    NSApplication::sharedApplication(MainThreadMarker::new().unwrap()).sendEvent(&event);
}

/// The pixel size of a JPEG, read from its start-of-frame marker.
fn jpeg_size(jpeg: &[u8]) -> Option<[f64; 2]> {
    let mut at = 2;
    while at + 9 < jpeg.len() {
        let marker = jpeg[at + 1];
        if (0xc0..=0xcf).contains(&marker) && ![0xc4, 0xc8, 0xcc].contains(&marker) {
            let word = |i: usize| f64::from(u16::from_be_bytes([jpeg[at + i], jpeg[at + i + 1]]));
            return Some([word(7), word(5)]);
        }
        at += 2 + usize::from(u16::from_be_bytes([jpeg[at + 2], jpeg[at + 3]]));
    }
    None
}

/// The pointer pad page's log line, once it satisfies `ready`; `Err` with
/// the last one when it does not within 5 s.
async fn pad_log(
    env: &Env<'_>,
    mut agent: Client,
    tab: &Tab,
    ready: impl Fn(&str) -> bool + Send + 'static,
) -> (Client, Result<String, String>) {
    let tab = tab.clone();
    env.runtime
        .spawn(async move {
            let mut line = String::new();
            for _ in 0..200 {
                let text = agent.snapshot(&tab).await.unwrap().content.text;
                if let Some(found) = text.lines().find(|l| l.contains("dpr ")) {
                    line = found.trim().to_owned();
                    if ready(&line) {
                        return (agent, Ok(line));
                    }
                }
                tokio::time::sleep(Duration::from_millis(25)).await;
            }
            (agent, Err(line))
        })
        .await
        .unwrap()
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
    let (tab, value) = (tab.clone(), format!(r#"]: "{want}""#));
    env.runtime
        .spawn(async move {
            for _ in 0..200 {
                let text = agent.snapshot(&tab).await.unwrap().content.text;
                if text
                    .lines()
                    .any(|line| line.contains(r#"textbox "Field" [ref="#) && line.ends_with(&value))
                {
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
                const tick=()=>{p.textContent='load '+id+' tick '+(++n)};\
                tick();setInterval(tick,50)</script>";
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
    println!("ok show_a_backstage_tab_and_park_it_again");

    if crate::native_focus::focus_tests_enabled() {
        let agent =
            Agent::try_unwrap(agent).unwrap_or_else(|_| panic!("the fixture owns the agent"));
        take_a_shown_backstage_tab(cx, env, native, &grant.workspace, &tab, agent.into_inner())
            .await;
    } else {
        println!(
            "skip take_a_shown_backstage_tab_and_hand_it_back (set CLAST_NATIVE_FOCUS_TESTS=1)"
        );
    }
    let workspace = grant.workspace.clone();
    env.runtime
        .spawn(async move { owner.end_session(&workspace).await.unwrap() })
        .await
        .unwrap();
}

async fn take_a_shown_backstage_tab(
    cx: &mut AsyncApp,
    env: &Env<'_>,
    native: &NSWindow,
    workspace: &str,
    tab: &Tab,
    agent: Client,
) {
    fn guest_view(view: Retained<NSView>, own: usize) -> Option<Retained<WKWebView>> {
        if view.isKindOfClass(WKWebView::class()) {
            return (Retained::as_ptr(&view) as usize != own)
                .then(|| view.downcast::<WKWebView>().unwrap());
        }
        view.subviews()
            .iter()
            .find_map(|view| guest_view(view, own))
    }

    const FIELD: &str = "data:text/html,<input aria-label=Field value=B style='position:fixed;left:0;top:0;\
        width:100vw;height:100vh;font-size:60px' onmousedown=\"this.value+='D'\" \
        onmouseup=\"this.value+='U';this.setSelectionRange(3,3)\">";
    let own = guest_view(native.contentView().unwrap(), 0)
        .map_or(0, |view| Retained::as_ptr(&view) as usize);
    let banner = cx
        .read_entity(&env.shell, |shell, cx| {
            shell.watch_offer(workspace, tab, cx)
        })
        .expect("the backstage tab is offered");
    env.act(cx, |shell, cx| {
        shell.watch_tab(workspace.into(), tab.clone(), banner, cx)
    });
    let view = wait_for(cx, "the shown guest", |_| {
        guest_view(native.contentView()?, own)
    })
    .await;
    let (agent, result) = navigate(env, agent, tab, FIELD).await;
    result.expect("the agent navigates the watched tab");
    let (agent, value) = field_value(env, agent, tab, "B").await;
    value.unwrap_or_else(|text| panic!("the watched field did not load:\n{text}"));

    // Exercise real window event dispatch. WebKit can consume the first
    // click in a non-key window for activation instead of page input.
    cx.update(|cx| cx.activate(true));
    native.makeKeyAndOrderFront(None);
    wait_for(cx, "a key window for WebKit input", |_| {
        native.isKeyWindow().then_some(())
    })
    .await;
    send_mouse_down(&view);
    send_mouse(&view, NSEventType::LeftMouseUp, 0.0);
    assert!(!cx.read_entity(&env.shell, |shell, _| shell.driving()));
    wait_for(cx, "the person to take the WebKit tab", |cx| {
        cx.read_entity(&env.shell, |shell, _| shell.driving().then_some(()))
    })
    .await;
    let (agent, refused) = navigate(env, agent, tab, "about:blank").await;
    assert_eq!(
        refused.expect_err("the agent navigated a held tab").code(),
        Some(clast_browser_sdk::ErrorCode::UnderHumanControl)
    );
    let (agent, value) = field_value(env, agent, tab, "BDU").await;
    value.unwrap_or_else(|text| panic!("the replayed click did not reach the field:\n{text}"));
    send_key(native, "x", 7);
    let (agent, value) = field_value(env, agent, tab, "BDUx").await;
    value.unwrap_or_else(|text| panic!("the key did not reach the focused field:\n{text}"));
    capture(native, "show-backstage-tab-held");

    // Keep the shown page focused. The next key itself should take the
    // tab, and stopping this watch should release that second lease.
    env.act(cx, |shell, cx| shell.hand_back_watched(cx));
    assert!(!cx.read_entity(&env.shell, |shell, _| shell.driving()));
    let check_agent = |mut agent: Client, shown| {
        let tab = tab.clone();
        env.runtime.spawn(async move {
            for _ in 0..80 {
                let mutation = if shown {
                    agent.press(&tab, None, "ArrowRight").await
                } else {
                    agent.navigate(&tab, "about:blank").await
                };
                match mutation {
                    Ok(_) => return agent,
                    Err(error)
                        if error.code()
                            == Some(clast_browser_sdk::ErrorCode::UnderHumanControl) =>
                    {
                        tokio::time::sleep(Duration::from_millis(25)).await;
                    }
                    Err(error) => panic!("the agent could not act after hand-back: {error}"),
                }
            }
            panic!("the tab was still held");
        })
    };
    let agent = check_agent(agent, true).await.unwrap();
    send_key(native, "y", 16);
    send_key(native, "z", 6);
    wait_for(cx, "the key to retake the WebKit tab", |cx| {
        cx.read_entity(&env.shell, |shell, _| shell.driving().then_some(()))
    })
    .await;
    let (agent, value) = field_value(env, agent, tab, "BDUxyz").await;
    value.unwrap_or_else(|text| panic!("the buffered keys did not reach the field:\n{text}"));
    env.act(cx, |shell, cx| shell.stop_watching(cx));
    check_agent(agent, false).await.unwrap();
    println!("ok take_a_shown_backstage_tab_and_hand_it_back");
}

/// Waits until the page's text, as the agent reads it, contains `want`;
/// `Err` with the last snapshot when it does not within 5 s.
async fn page_text(
    env: &Env<'_>,
    mut agent: Client,
    tab: &Tab,
    want: &str,
) -> (Client, Result<(), String>) {
    let (tab, want) = (tab.clone(), want.to_owned());
    env.runtime
        .spawn(async move {
            let mut text = String::new();
            for _ in 0..200 {
                text = agent.snapshot(&tab).await.unwrap().content.text;
                if text.contains(&want) {
                    return (agent, Ok(()));
                }
                tokio::time::sleep(Duration::from_millis(25)).await;
            }
            (agent, Err(text))
        })
        .await
        .unwrap()
}

/// Once, when the next menu starts tracking: records its items (checked,
/// disabled and indented ones marked) and queues `keys` on the app's event
/// queue, where the menu reads them as typed.
fn type_into_next_menu(
    window: &NSWindow,
    keys: &'static [(&'static str, u16)],
) -> Rc<RefCell<Vec<String>>> {
    let (items, seen) = (Rc::new(RefCell::new(Vec::new())), Rc::new(Cell::new(false)));
    let (shown, number) = (items.clone(), window.windowNumber());
    let block = RcBlock::new(move |note: NonNull<NSNotification>| {
        // SAFETY: AppKit lends the notification for the call.
        let menu = unsafe { note.as_ref() }.object();
        let Some(menu) = menu.and_then(|m| m.downcast::<NSMenu>().ok()) else {
            return;
        };
        if seen.replace(true) {
            return;
        }
        for item in menu.itemArray() {
            let checked = if item.state() == NSControlStateValueOn {
                "✓ "
            } else {
                ""
            };
            let indent = "  ".repeat(usize::try_from(item.indentationLevel()).unwrap_or(0));
            let disabled = if item.isEnabled() { "" } else { " (disabled)" };
            let title = item.title();
            shown
                .borrow_mut()
                .push(format!("{checked}{indent}{title}{disabled}"));
        }
        let app = NSApplication::sharedApplication(MainThreadMarker::new().unwrap());
        for (text, code) in keys {
            let chars = NSString::from_str(text);
            let event = NSEvent::keyEventWithType_location_modifierFlags_timestamp_windowNumber_context_characters_charactersIgnoringModifiers_isARepeat_keyCode(
                NSEventType::KeyDown,
                NSPoint::ZERO,
                NSEventModifierFlags::empty(),
                0.,
                number,
                None,
                &chars,
                &chars,
                false,
                *code,
            )
            .unwrap();
            app.postEvent_atStart(&event, false);
        }
    });
    // SAFETY: AppKit posts the notification on the main thread, where the
    // block's state lives; the observer stays for the test process.
    let observer = unsafe {
        NSNotificationCenter::defaultCenter().addObserverForName_object_queue_usingBlock(
            Some(NSMenuDidBeginTrackingNotification),
            None,
            None,
            &block,
        )
    };
    std::mem::forget(observer);
    items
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
        .spawn(async move {
            endpoint
                .workspace_token_on(Some(WorkspaceEngine::Chromium))
                .await
                .unwrap()
        })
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
    // #234: the toolbar names the watched page.
    wait_for(cx, "the watched page's address", |cx| {
        cx.read_entity(&env.shell, |shell, cx| {
            shell.address_text(cx).contains("second").then_some(())
        })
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

    // #15: a press, a drag and a release in the frame reach the page as one
    // gesture, the page sees the display's density and the frames have it,
    // and the cursor follows the page. A hover does not take the tab.
    let pad = "data:text/html,<body style='margin:0'><div id=pad style='position:fixed;left:0;\
               top:0;width:100vw;height:100vh;cursor:pointer;touch-action:none'></div>\
               <p id=log style='position:fixed;left:0;bottom:0;margin:0'></p><script>\
               let moves=0,downs=0,down='',up='';\
               const out=()=>log.textContent='dpr '+devicePixelRatio+' inner '+innerWidth+'x'+\
               innerHeight+' moves '+moves+' downs '+downs+' down '+down+' up '+up+' end';\
               pad.onpointerdown=e=>{pad.setPointerCapture(e.pointerId);downs++;\
               down=e.clientX+','+e.clientY;out()};\
               pad.onpointermove=e=>{if(e.buttons===1){moves++;out()}};\
               pad.onpointerup=e=>{up=e.clientX+','+e.clientY;out()};\
               setInterval(out,50)</script>";
    // On a Retina display when the Mac has one, so the density is exercised.
    let screens = NSScreen::screens(MainThreadMarker::new().unwrap());
    if let Some(retina) = screens.iter().find(|s| s.backingScaleFactor() >= 2.0) {
        let origin = retina.frame().origin;
        native.setFrameOrigin(NSPoint::new(origin.x + 40.0, origin.y + 40.0));
    }
    // The first gesture lands on the layout of the frame it was aimed at:
    // this page moves its target away at 2x, so a density applied before the
    // press would miss it. At 2x another target, `two`, takes its place.
    let aim = "data:text/html,<body style='margin:0'><div id=hit style='position:fixed;left:0;\
               top:0;width:60vw;height:100vh'></div><div id=two style='position:fixed;left:0;\
               top:0;width:60vw;height:100vh;display:none'></div><style>@media \
               (min-resolution:2dppx){[id=hit]{left:100vw !important}[id=two]{display:block \
               !important}}</style><p id=log style='position:fixed;bottom:0;margin:0'>dpr 0\
               </p><script>let n=0;onpointerdown=e=>log.textContent='dpr '+devicePixelRatio+\
               ' '+e.target.id+' '+(++n)</script>";
    let (agent, navigated) = navigate(&env, agent.unwrap(), &tab, aim).await;
    navigated.unwrap();
    let view = wait_for(cx, "the watch view", |_| watch_view(&native)).await;
    let (agent, line) = pad_log(&env, agent, &tab, |_| true).await;
    line.unwrap();
    send_mouse_down(&view);
    send_mouse(&view, NSEventType::LeftMouseUp, 0.0);
    let (agent, line) = pad_log(&env, agent, &tab, |line| line.ends_with(" 1\"")).await;
    let line = line.unwrap_or_else(|last| panic!("the first press never landed: {last}"));
    assert!(
        line.contains("dpr 1 hit 1"),
        "the press landed at 1x: {line}"
    );
    println!("ok the_first_press_lands_on_the_layout_it_was_aimed_at");
    // #91: so does the press after the window moved to a display of another
    // density mid-drive: the new density follows that gesture.
    let here = native.backingScaleFactor();
    let home = native.frame().origin;
    let agent = match screens.iter().find(|s| s.backingScaleFactor() != here) {
        Some(other) => {
            let origin = other.frame().origin;
            native.setFrameOrigin(NSPoint::new(origin.x + 40.0, origin.y + 40.0));
            wait_for(cx, "the window on the other display", |_| {
                (native.backingScaleFactor() != here).then_some(())
            })
            .await;
            // The tab took the first display's density after the first
            // press, ahead of this one in the drive's order.
            send_mouse_down(&view);
            send_mouse(&view, NSEventType::LeftMouseUp, 0.0);
            let (agent, line) = pad_log(&env, agent, &tab, |line| line.ends_with(" 2\"")).await;
            let line = line.unwrap_or_else(|last| panic!("the second press never landed: {last}"));
            let target = if here >= 2.0 { "two" } else { "hit" };
            let want = format!("dpr {here} {target} 2");
            assert!(line.contains(&want), "at the old density, {want}: {line}");
            native.setFrameOrigin(home);
            wait_for(cx, "the window back on its display", |_| {
                (native.backingScaleFactor() == here).then_some(())
            })
            .await;
            println!("ok a_density_change_mid_drive_follows_the_next_press");
            agent
        }
        None => {
            println!("skip a_density_change_mid_drive_follows_the_next_press: one density");
            agent
        }
    };
    env.act(cx, |shell, cx| shell.hand_back_watched(cx));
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
    let (agent, navigated) = navigate(&env, agent.unwrap(), &tab, pad).await;
    navigated.unwrap();
    let view = wait_for(cx, "the watch view", |_| watch_view(&native)).await;
    // Let the agent's page show before the person moves over it.
    let (agent, line) = pad_log(&env, agent, &tab, |_| true).await;
    line.unwrap();
    send_mouse(&view, NSEventType::MouseMoved, 0.0);
    cx.background_executor()
        .timer(Duration::from_millis(300))
        .await;
    assert!(
        !cx.read_entity(&env.shell, |shell, _| shell.driving()),
        "a hover never takes the tab"
    );
    send_mouse_down(&view);
    wait_for(cx, "the press to take the tab", |cx| {
        cx.read_entity(&env.shell, |shell, _| shell.driving().then_some(()))
    })
    .await;
    for dx in [10.0, 25.0, 40.0] {
        send_mouse(&view, NSEventType::LeftMouseDragged, dx);
    }
    send_mouse(&view, NSEventType::LeftMouseUp, 40.0);
    // The density follows the release's answer: the page may log the
    // release before it.
    let density = format!("dpr {} ", native.backingScaleFactor());
    let (agent, line) = pad_log(&env, agent, &tab, move |line| {
        let released = line.split(" up ").nth(1);
        released.is_some_and(|rest| rest.starts_with(|c: char| c.is_ascii_digit()))
            && !line.contains("moves 0 ")
            && line.contains(&density)
    })
    .await;
    let line = line.unwrap_or_else(|last| panic!("the drag did not reach the page: {last}"));
    let point = |after: &str| -> f64 {
        let at = line.split(after).nth(1).expect(after);
        let number = at.split([',', ' ']).next().unwrap();
        number
            .parse()
            .unwrap_or_else(|_| panic!("{after:?} in {line}"))
    };
    assert!(
        point(" up ") > point(" down "),
        "released right of the press: {line}"
    );
    // The page sees the density of the display the shell is on, and the
    // streamed frames are at it.
    // The density follows the first gesture, so it may still be on its way.
    let backing = native.backingScaleFactor();
    let want = format!("dpr {backing} ");
    let (agent, line) = pad_log(&env, agent, &tab, move |line| line.contains(&want)).await;
    let line = line.unwrap_or_else(|last| panic!("the page never saw {backing}x: {last}"));
    let inner: Vec<f64> = line
        .split(" inner ")
        .nth(1)
        .and_then(|rest| rest.split(' ').next())
        .unwrap()
        .split('x')
        .map(|n| n.parse().unwrap())
        .collect();
    wait_for(cx, "a streamed frame at the display's density", |cx| {
        let shown = frame(cx)?;
        let size = jpeg_size(&shown)?;
        (size == [inner[0] * backing, inner[1] * backing]).then_some(())
    })
    .await;
    println!("ok frames at {backing}x, {inner:?} css");
    wait_for(cx, "the page's hand cursor", |cx| {
        send_mouse(&view, NSEventType::MouseMoved, 0.0);
        cx.read_entity(&env.shell, |shell, _| {
            (shell.page_cursor() == Some(gpui::CursorStyle::PointingHand)).then_some(())
        })
    })
    .await;
    env.act(cx, |shell, cx| shell.hand_back_watched(cx));
    assert_eq!(
        cx.read_entity(&env.shell, |shell, _| shell.page_cursor()),
        None,
        "the arrow is the window's once the tab is handed back"
    );
    println!("ok drag_cursor_and_retina_frames_in_a_driven_tab");
    // #91: a press right after the hand back, with no wait for a frame,
    // takes the tab again and lands where the first one did: no frame with
    // a stale 2x size maps it elsewhere.
    send_mouse_down(&view);
    send_mouse(&view, NSEventType::LeftMouseUp, 0.0);
    let (agent, again) = pad_log(&env, agent, &tab, |line| line.contains(" downs 2 ")).await;
    let again = again.unwrap_or_else(|last| panic!("the retake never pressed: {last}"));
    let down = |line: &str| {
        line.split(" down ")
            .nth(1)?
            .split(' ')
            .next()
            .map(str::to_owned)
    };
    assert_eq!(down(&again), down(&line), "the retake press: {again}");
    env.act(cx, |shell, cx| shell.hand_back_watched(cx));
    println!("ok a_press_right_after_the_hand_back_lands_on_its_point");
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

    // #15: a press on a select shows its menu natively over the frame, as
    // no frame shows Chromium's; the item picked from it reaches the page.
    // A hidden option is left out.
    let menu = "data:text/html,<body style='margin:0'><select id=s style='position:fixed;\
                left:0;top:0;width:100vw;height:100vh;font-size:40px'><option>Apple</option>\
                <option hidden>Lychee</option><optgroup label=Citrus><option>Lemon</option><option disabled>Lime</option>\
                </optgroup></select><p id=log style='position:fixed;bottom:0;margin:0'>\
                picked none</p><script>s.onchange=()=>log.textContent='picked '+s.value\
                </script>";
    let (back, navigated) = navigate(&env, agent.take().unwrap(), &tab, menu).await;
    navigated.unwrap();
    let (back, shown) = page_text(&env, back, &tab, "picked none").await;
    shown.unwrap();
    let view = wait_for(cx, "the watch view", |_| watch_view(&native)).await;
    // A watch frame of the undriven tab, which carries the page's own
    // viewport size, so the press is placed by it.
    wait_for(cx, "a watch frame", |cx| {
        let frame = cx.read_entity(&env.shell, |shell, _| shell.watched_frame().cloned());
        frame.filter(|f| f.starts_with(b"\x89PNG")).map(drop)
    })
    .await;
    // The menu tracks the mouse in a loop of its own, so this test's tasks
    // wait until it closes: the person's keys come from AppKit's
    // notification that it opened, through the app's queue as from a
    // keyboard. Typing selects the item by its title, Return picks it.
    let items = type_into_next_menu(&native, &[("l", 37), ("\r", 36)]);
    send_mouse_down(&view);
    send_mouse(&view, NSEventType::LeftMouseUp, 0.0);
    let (back, picked) = page_text(&env, back, &tab, "picked Lemon").await;
    let shown = items.take();
    assert_eq!(
        shown,
        [
            "✓ Apple",
            "Citrus (disabled)",
            "  Lemon",
            "  Lime (disabled)"
        ],
        "the menu shows the select's options"
    );
    picked.unwrap_or_else(|last| panic!("the pick did not reach the page: {last}"));
    println!("ok a_select_in_a_driven_tab_opens_a_native_menu_and_the_pick_lands");
    env.act(cx, |shell, cx| shell.hand_back_watched(cx));
    agent = Some(back);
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
    assert_eq!(alert.session, first,);
    assert!(
        matches!(&alert.about, About::Request { tab: asked, .. } if *asked == tab.0),
        "{alert:?}"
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
    let id = alert.id();
    let (session, target) = notification_target(&id).unwrap();
    env.act(cx, |shell, cx| {
        shell.reveal_request(session.to_owned(), target, cx)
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

    joined_agents_mark_their_tabs(cx, &env, &native).await;

    // Last: its session would change the counts above.
    show_a_backstage_tab(cx, &env, &state_dir, &native).await;
}

/// #193: two agents that joined this window under one name. The sidebar
/// marks each one's tab, and the person's tab stays unmarked.
async fn joined_agents_mark_their_tabs(cx: &mut AsyncApp, env: &Env<'_>, native: &NSWindow) {
    let marks = |cx: &mut AsyncApp| {
        cx.read_entity(&env.shell, |shell, _| {
            let tabs = shell.frame().tabs();
            tabs.iter()
                .map(|t| (t.tab.clone(), t.agent.clone()))
                .collect::<Vec<_>>()
        })
    };
    let yours = marks(cx);
    assert!(!yours.is_empty() && yours.iter().all(|(_, agent)| agent.is_none()));
    let mut agents = Vec::new();
    for _ in 0..2 {
        let socket = env.endpoint.socket.clone();
        let joining = env.runtime.spawn(async move {
            let mut pairing = Client::pair(&socket).await.unwrap();
            let window = pairing.list_joinable().await.unwrap().workspaces.remove(0);
            let join = pairing.request_join(&window.workspace, "Claude Code").await;
            let join = join.unwrap();
            let mut agent = Client::connect(&socket, &join.token).await.unwrap();
            let page = "data:text/html,%3Ctitle%3EMerchant%20page%3C/title%3E";
            let tab = agent.open_tab(Some(page)).await.unwrap();
            (agent, join, tab)
        });
        // The window is on the person's profile, which always asks.
        wait_for(cx, "the join request", |cx| {
            cx.read_entity(&env.shell, |shell, _| shell.join_request())
        })
        .await;
        env.act(cx, |shell, cx| shell.answer_join(true, cx));
        agents.push(joining.await.unwrap());
        wait_for(cx, "the join request to go", |cx| {
            cx.read_entity(&env.shell, |shell, _| {
                shell.join_request().is_none().then_some(())
            })
        })
        .await;
    }
    let shown = wait_for(cx, "each agent's mark on its tab", |cx| {
        let marks = marks(cx);
        let of = |(_, join, tab): &(Client, JoinGrant, Tab)| {
            let (_, agent) = marks.iter().find(|(t, _)| t == tab)?;
            agent.clone().filter(|agent| agent.grant == join.grant)
        };
        Some([of(&agents[0])?, of(&agents[1])?])
    })
    .await;
    assert_eq!(shown[0].name, shown[1].name);
    assert_ne!(shown[0].mark.glyph, shown[1].mark.glyph);
    assert_ne!(shown[0].mark.color, shown[1].mark.color);
    let now = marks(cx);
    assert!(yours.iter().all(|tab| now.contains(tab)));
    if std::env::var_os("CLAST_SHELL_CAPTURE_DIR").is_some() {
        // Clicks a toolbar button, `x` points from the left: a shortcut does
        // not reach a window that is not key.
        let click_toolbar = |x: f64| {
            let height = native.contentView().unwrap().bounds().size.height;
            let app = NSApplication::sharedApplication(MainThreadMarker::new().unwrap());
            for kind in [NSEventType::LeftMouseDown, NSEventType::LeftMouseUp] {
                let event = NSEvent::mouseEventWithType_location_modifierFlags_timestamp_windowNumber_context_eventNumber_clickCount_pressure(
                    kind, NSPoint::new(x, height - 22.), NSEventModifierFlags::empty(), 0., native.windowNumber(), None, 1, 1, 1.,
                )
                .unwrap();
                app.sendEvent(&event);
            }
        };
        let pause = |cx: &mut AsyncApp| cx.background_executor().timer(Duration::from_secs(6));
        // The notice that an agent joined goes first.
        pause(cx).await;
        capture(native, "tab-agents-expanded");
        env.act(cx, |shell, cx| shell.open_approved_agents(cx));
        pause(cx).await;
        capture(native, "tab-agents-approved");
        click_toolbar(224.);
        wait_for(cx, "the sidebar to collapse", |cx| {
            cx.read_entity(&env.shell, |shell, _| {
                shell.sidebar_is_collapsed().then_some(())
            })
        })
        .await;
        pause(cx).await;
        capture(native, "tab-agents-rail");

        // The second agent's tab with every badge: it takes the tab's notes,
        // and the person takes the tab with the toolbar's hand.
        let (_, join, tab) = &agents[1];
        let (socket, token) = (env.endpoint.socket.clone(), join.token.clone());
        let claimed = tab.clone();
        let claims = env.runtime.spawn(async move {
            let agent = Client::connect(&socket, &token).await.unwrap();
            let mut claims = agent.note_claims("Claude Code").await.unwrap();
            claims.claim(&claimed).await.unwrap();
            claims
        });
        let _claims = claims.await.unwrap();
        let badges = |want: (bool, bool)| {
            let (shell, tab) = (&env.shell, tab.clone());
            move |cx: &mut AsyncApp| {
                cx.read_entity(shell, |shell, _| {
                    let row = shell.frame().tabs().iter().find(|t| t.tab == tab)?;
                    ((row.notes_holder.is_some(), row.held_by_you) == want).then_some(())
                })
            }
        };
        wait_for(cx, "the claimed notes", badges((true, false))).await;
        let hand = native.contentView().unwrap().bounds().size.width - 90.;
        click_toolbar(hand);
        wait_for(cx, "the person to hold the tab", badges((true, true))).await;
        pause(cx).await;
        capture(native, "tab-agents-rail-badges");
        click_toolbar(hand);
        wait_for(cx, "the tab handed back", badges((true, false))).await;
        click_toolbar(100.);
    }
    env.runtime
        .spawn(async move {
            for (agent, _, tab) in &mut agents {
                agent.close_tab(tab).await.unwrap();
            }
        })
        .await
        .unwrap();
    wait_for(cx, "the agents' tabs to close", |cx| {
        (marks(cx) == yours).then_some(())
    })
    .await;
    println!("ok joined_agents_mark_their_tabs");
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
