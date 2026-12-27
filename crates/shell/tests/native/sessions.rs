//! Watching and driving tabs from the Browser sessions sidebar against
//! a real service. Set `CLAST_SHELL_CAPTURE_DIR` for screenshots.

use std::panic::{AssertUnwindSafe, catch_unwind};
use std::path::{Path, PathBuf};
use std::time::Duration;

use clast_browser_sdk::{Client, Endpoint, SessionInfo, Tab, WorkspaceEngine, WorkspaceOptions};
use clast_browser_shell::instance::{Claim, Request, claim};
use clast_browser_shell::{Shell, host_workspace, open_shell};
use gpui::{AppContext as _, AsyncApp, Entity, WindowHandle};
use gpui_component::Root;
use objc2::{ClassType as _, MainThreadMarker, rc::Retained, runtime::NSObjectProtocol as _};
use objc2_app_kit::{
    NSApplication, NSEvent, NSEventModifierFlags, NSEventType, NSFloatingWindowLevel, NSImageView,
    NSScreen, NSTextField, NSView, NSWindow,
};
use objc2_foundation::{NSPoint, NSString};
use objc2_web_kit::WKWebView;
use raw_window_handle::{HasWindowHandle, RawWindowHandle};

#[path = "buttons.rs"]
mod buttons;
#[path = "../support/first_tab.rs"]
mod first_tab;
#[path = "../support/history_button.rs"]
mod history_button;
#[path = "menu_keys.rs"]
mod menu_keys;
use menu_keys::type_into_next_menu;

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
        cx.read_entity(&self.shell, |shell, cx| shell.session_counts(cx))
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

/// [`navigate`], once the person's hand back has reached the service.
async fn navigate_once_free(
    cx: &mut AsyncApp,
    env: &Env<'_>,
    mut agent: Client,
    tab: &Tab,
    url: &str,
) -> Client {
    for _ in 0..80 {
        let (back, navigated) = navigate(env, agent, tab, url).await;
        agent = back;
        match navigated {
            Ok(()) => return agent,
            Err(error) if error.code() == Some(clast_browser_sdk::ErrorCode::UnderHumanControl) => {
                cx.background_executor()
                    .timer(Duration::from_millis(25))
                    .await;
            }
            Err(error) => panic!("the agent could not navigate: {error}"),
        }
    }
    let retaken = cx.read_entity(&env.shell, |shell, _| shell.driving());
    panic!("the tab was not handed back; taken again by input: {retaken}");
}

/// Waits until the toolbar's address ends with `end`.
async fn address_becomes(cx: &mut AsyncApp, env: &Env<'_>, end: &str) {
    let mut seen = String::new();
    for _ in 0..400 {
        seen = cx.read_entity(&env.shell, |shell, cx| shell.address_text(cx).to_string());
        if seen.ends_with(end) {
            return;
        }
        cx.background_executor()
            .timer(Duration::from_millis(25))
            .await;
    }
    panic!("timed out waiting for an address ending {end:?}, saw {seen:?}");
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

fn click_at(native: &NSWindow, x: f64, y: f64) {
    let height = native.contentView().unwrap().bounds().size.height;
    let app = NSApplication::sharedApplication(MainThreadMarker::new().unwrap());
    for kind in [NSEventType::LeftMouseDown, NSEventType::LeftMouseUp] {
        let event = NSEvent::mouseEventWithType_location_modifierFlags_timestamp_windowNumber_context_eventNumber_clickCount_pressure(
            kind, NSPoint::new(x, height - y), NSEventModifierFlags::empty(), 0.,
            native.windowNumber(), None, 1, 1, 1.,
        ).unwrap();
        app.sendEvent(&event);
    }
}

fn mounted_hint(view: &NSView) -> Option<Retained<NSView>> {
    let class = objc2::runtime::AnyClass::get(c"ClastSidebarHint")?;
    view.subviews().iter().find_map(|child| {
        if child.isKindOfClass(class) {
            Some(child)
        } else {
            mounted_hint(&child)
        }
    })
}

fn hint_text(view: &NSView) -> Vec<String> {
    let mut hints = Vec::new();
    for child in view.subviews().iter() {
        if child.isHidden() {
            continue;
        }
        if let Some(label) = child.downcast_ref::<NSTextField>() {
            let text = label.stringValue().to_string();
            if text.starts_with("Clast CPU")
                || text.starts_with("Tabs:")
                || text.starts_with("A long tab")
                || text.starts_with("Close tab")
                || text == "New tab"
            {
                hints.push(text);
            }
        }
        hints.extend(hint_text(&child));
    }
    hints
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
        let grant = owner
            .create_workspace_on(WorkspaceOptions::new(WorkspaceEngine::Webkit))
            .await
            .unwrap();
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

    // #996: Annotate says why it cannot pick here, and a click on it neither
    // stops watching nor picks in the window's own tab.
    let content = native.contentView().unwrap();
    let annotate = |title: &str| title == "Annotate";
    let x = toolbar_button(cx, &content, "the Annotate button", annotate).await;
    assert!(buttons::find_button(&content, true, &annotate).is_none());
    hover_until(cx, env, &content, (x, 20.), "why it is disabled", |hint| {
        hint.contains("agent's WebKit tab")
    })
    .await;
    capture(native, "annotate-on-a-backstage-tab");
    click_at(native, f64::from(x), 20.);
    cx.background_executor()
        .timer(Duration::from_millis(500))
        .await;
    assert_eq!(web_views(native), own_views + 1, "the tab still shows");
    let own = own_tabs(cx, env);
    cx.read_entity(&env.shell, |shell, _| {
        let notes = shell.notes_frame().notes();
        assert!(own.iter().all(|tab| notes.picker(tab).is_none()));
    });
    println!("ok annotate_is_off_on_a_shown_backstage_tab");

    let agent = files_of_a_shown_backstage_tab(cx, env, native, agent).await;

    // #912: Close Tab parks the agent's tab and closes none of the window's.
    // The click beside the banner's text gives the shell its keys, as the
    // click on the tab in the section does for a person.
    let tabs = own_tabs(cx, env);
    assert!(!tabs.is_empty(), "the window has a tab behind the agent's");
    click_at(native, 600., 56.);
    file_action(cx, env, "Close Tab");
    wait_for(cx, "the view back in the backstage", |_| {
        (web_views(native) == own_views).then_some(())
    })
    .await;
    assert_eq!(own_tabs(cx, env), tabs);
    cx.background_executor()
        .timer(Duration::from_millis(500))
        .await;
    let (id, parked) = backstage_page(env, &agent, &tab).await;
    assert_eq!(id, loaded, "parking the tab reloaded it");
    assert!(parked > shown_ticks, "the parked page runs");
    println!("ok show_a_backstage_tab_and_park_it_again");

    let agent = Agent::try_unwrap(agent).unwrap_or_else(|_| panic!("the fixture owns the agent"));
    let agent =
        move_a_shown_backstage_tab(cx, env, native, &grant.workspace, &tab, agent.into_inner())
            .await;
    if crate::native_focus::focus_tests_enabled() {
        take_a_shown_backstage_tab(cx, env, native, &grant.workspace, &tab, agent).await;
    } else {
        println!(
            "skip take_a_shown_backstage_tab_and_hand_it_back (set CLAST_NATIVE_FOCUS_TESTS=1)"
        );
    }
    let workspace = grant.workspace.clone();
    env.runtime
        .spawn(async move { owner.browser().end_session(&workspace).await.unwrap() })
        .await
        .unwrap();
}

/// The WebKit page in `view` that is not the window's `own`.
fn guest_view(view: Retained<NSView>, own: usize) -> Option<Retained<WKWebView>> {
    if view.isKindOfClass(WKWebView::class()) {
        return (Retained::as_ptr(&view) as usize != own)
            .then(|| view.downcast::<WKWebView>().unwrap());
    }
    view.subviews()
        .iter()
        .find_map(|view| guest_view(view, own))
}

/// The window asks about a download of the shown tab's session in the line
/// above it, and stops answering when the person stops watching (#533).
async fn files_of_a_shown_backstage_tab(
    cx: &mut AsyncApp,
    env: &Env<'_>,
    native: &NSWindow,
    agent: Agent,
) -> Agent {
    let agent = Agent::try_unwrap(agent).unwrap_or_else(|_| panic!("the fixture owns the agent"));
    let mut agent = agent.into_inner();
    let page = "data:text/html,<title>files</title><script>setTimeout(() => {\
        const a = document.createElement('a'); a.download = 'notes.txt';\
        a.href = URL.createObjectURL(new Blob(['notes'])); a.click() }, 300)</script>";
    // In a tab of its own: the one on show goes on as it is.
    let (agent, other) = env
        .runtime
        .spawn(async move {
            let other = agent.open_tab(Some(page)).await.unwrap();
            (agent, other)
        })
        .await
        .unwrap();
    let line = |cx: &mut AsyncApp| cx.read_entity(&env.shell, |shell, _| shell.file_line());
    let says = wait_for(cx, "the line above the page to ask", |cx| line(cx)).await;
    assert_eq!(says, "Another tab: Save “notes.txt” from this page?");
    cx.background_executor()
        .timer(Duration::from_millis(300))
        .await;
    capture(native, "show-backstage-tab-download");
    let agent = env
        .runtime
        .spawn(async move {
            let mut agent = agent;
            agent.close_tab(&other).await.unwrap();
            agent
        })
        .await
        .unwrap();
    // The question went with its tab.
    wait_for(cx, "the line to go", |cx| line(cx).is_none().then_some(())).await;
    println!("ok the_line_above_a_backstage_tab_asks_for_its_session");
    Agent::new(agent.into())
}

/// #408: the mouse's history buttons move an agent's WebKit tab, which the
/// person takes with them only when there is history that way.
async fn move_a_shown_backstage_tab(
    cx: &mut AsyncApp,
    env: &Env<'_>,
    native: &NSWindow,
    workspace: &str,
    tab: &Tab,
    agent: Client,
) -> Client {
    // Nothing in them for WebKit to percent-encode.
    const ONE: &str = "data:text/html,one";
    const TWO: &str = "data:text/html,two";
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
    let (agent, navigated) = navigate(env, agent, tab, ONE).await;
    navigated.unwrap();
    let (agent, navigated) = navigate(env, agent, tab, TWO).await;
    navigated.unwrap();
    address_becomes(cx, env, TWO).await;
    history_button::press(&view, history_button::FORWARD);
    cx.background_executor()
        .timer(Duration::from_millis(300))
        .await;
    assert!(
        !cx.read_entity(&env.shell, |shell, _| shell.driving()),
        "a button with nowhere to go took the tab"
    );
    for (button, want) in [(history_button::BACK, ONE), (history_button::FORWARD, TWO)] {
        history_button::press(&view, button);
        address_becomes(cx, env, want).await;
        assert!(cx.read_entity(&env.shell, |shell, _| shell.driving()));
    }
    env.act(cx, |shell, cx| shell.hand_back_watched(cx));
    let agent = navigate_once_free(cx, env, agent, tab, ONE).await;
    env.act(cx, |shell, cx| shell.stop_watching(cx));
    println!("ok mouse_history_buttons_move_a_shown_backstage_tab");
    agent
}

async fn take_a_shown_backstage_tab(
    cx: &mut AsyncApp,
    env: &Env<'_>,
    native: &NSWindow,
    workspace: &str,
    tab: &Tab,
    agent: Client,
) {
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
    // #912: ⌘W while the person types in the page. The own tab stays open.
    let tabs = own_tabs(cx, env);
    send_chord(native, "w", 13, NSEventModifierFlags::Command);
    wait_for(cx, "⌘W to stop watching", |cx| {
        cx.read_entity(&env.shell, |shell, _| {
            shell.watched().is_none().then_some(())
        })
    })
    .await;
    assert_eq!(own_tabs(cx, env), tabs);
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

// The capture fixture has three active rows, one settled row and a
// 200-point sidebar. Move straight from the label to its close button.
async fn check_hints(cx: &mut AsyncApp, env: &Env<'_>, native: &NSWindow, surface: &str) {
    let (title, y) = if surface == "chromium" || surface == "empty" {
        ("New tab", 105.)
    } else {
        ("A long tab", 137.)
    };
    let content = native.contentView().unwrap();
    let hover = |cx: &mut AsyncApp, x, y| {
        cx.update_window(env.window.into(), |_, window, cx| {
            window.simulate_mouse_move(gpui::point(gpui::px(x), gpui::px(y)), cx);
        })
        .unwrap();
    };
    for (name, x, y, expected) in [
        ("card", 143., 410., "Tabs:"),
        ("title", 100., y, title),
        ("close", 180., y, "Close tab (⌘W)"),
    ] {
        if surface == "empty" && name == "card" {
            continue;
        }
        let focus = native.firstResponder();
        // The person's mouse moves the hover away: point again.
        let mut polls = 0;
        wait_for(cx, expected, |cx| {
            if polls % 40 == 0 {
                hover(cx, x, y);
            }
            polls += 1;
            let hints = hint_text(&content);
            (hints.len() == 1 && hints[0].starts_with(expected)).then_some(())
        })
        .await;
        cx.background_executor()
            .timer(Duration::from_millis(150))
            .await;
        capture(native, &format!("{surface}-{name}"));
        let frame = mounted_hint(&content).unwrap().frame();
        assert!(frame.origin.x >= 200., "{name} covers the row: {frame:?}");
        assert!(frame.origin.x + frame.size.width <= content.bounds().size.width);
        let hints = hint_text(&content);
        assert_eq!(hints.len(), 1, "{surface}-{name}: {hints:?}");
        assert!(hints[0].starts_with(expected));
        assert_eq!(
            native.firstResponder(),
            focus,
            "a hint never takes keyboard focus"
        );
        if name == "card" {
            assert!(hints[0].contains("Age:"));
            cx.update_window(env.window.into(), |_, window, cx| {
                window.dispatch_event(
                    gpui::PlatformInput::Scroll(gpui::ScrollEvent {
                        position: window.mouse_position(),
                        delta: gpui::ScrollDelta::Lines(gpui::point(0., 1.)),
                        ..Default::default()
                    }),
                    cx,
                );
            })
            .unwrap();
            assert!(hint_text(&content).is_empty());
        }
    }
    cx.update_window(env.window.into(), |_, window, cx| {
        window.dispatch_keystroke(gpui::Keystroke::parse("escape").unwrap(), cx);
    })
    .unwrap();
    assert!(hint_text(&content).is_empty(), "Escape dismisses the hint");
    if surface == "webkit" {
        hover(cx, 100., y);
        wait_for(cx, "title before resizing", |_| {
            (!hint_text(&content).is_empty()).then_some(())
        })
        .await;
        native.setContentSize(objc2_foundation::NSSize::new(700., 640.));
        wait_for(cx, "resize dismisses the hint", |_| {
            hint_text(&content).is_empty().then_some(())
        })
        .await;
    }
    hover(cx, 600., 300.);
    wait_for(cx, "native hint removed after pointer exit", |_| {
        mounted_hint(&content).is_none().then_some(())
    })
    .await;
    if surface != "empty" {
        // The row's card gives way to the hint of the button in the row.
        hover_until(cx, env, &content, (100., 414.), "the row's card", |hint| {
            hint.contains("Tabs:")
        })
        .await;
        hover_until(cx, env, &content, (181., 414.), "the End hint", |hint| {
            hint == "End session"
        })
        .await;
        // SAFETY: AppKit owns the superview on the main thread.
        let chrome = unsafe { mounted_hint(&content).unwrap().superview() }.unwrap();
        let class = objc2::runtime::AnyClass::get(c"ClastSidebarHint").unwrap();
        let cards = chrome.subviews();
        let cards = cards.iter().filter(|view| view.isKindOfClass(class));
        assert_eq!(cards.count(), 1, "{surface}: the row's card stays");
        capture_settled(cx, native, &format!("{surface}-end")).await;
    }
    // Buttons whose own tooltip the page would cover.
    let width = content.bounds().size.width as f32;
    let control = toolbar_button(cx, &content, "Take control", |name| name == "Take control").await;
    for (name, x, y, expected) in [
        ("back", 254., 22., "Back"),
        ("control", control, 22., "Take control"),
        ("notes", width - 26., 22., "Show notes"),
        ("home", 100., 58., "Home"),
    ] {
        let card = hover_until(cx, env, &content, (x, y), expected, |hint| hint == expected).await;
        // SAFETY: AppKit owns the superview on the main thread.
        let siblings = unsafe { card.superview() }.unwrap().subviews();
        assert_eq!(
            siblings.lastObject().as_deref(),
            Some(&*card),
            "{surface}-{name}: the page or another view covers the hint"
        );
        let frame = card.frame();
        assert!(frame.origin.x >= 0., "{surface}-{name}: {frame:?}");
        assert!(frame.origin.x + frame.size.width <= f64::from(width));
        capture_settled(cx, native, &format!("{surface}-{name}")).await;
        hover(cx, 600., 300.);
        wait_for(cx, "the button's hint to go", |_| {
            mounted_hint(&content).is_none().then_some(())
        })
        .await;
    }
}

/// How far from the left the middle of the toolbar's button `wanted` names is.
/// The buttons it stands between come and go with the tab.
async fn toolbar_button(
    cx: &mut AsyncApp,
    content: &NSView,
    label: &str,
    wanted: impl Fn(&str) -> bool,
) -> f32 {
    let frame = wait_for(cx, label, |_| buttons::find_button(content, false, &wanted)).await;
    let middle = NSPoint::new(frame.origin.x + frame.size.width / 2., frame.origin.y);
    let window = content.window().unwrap();
    window.convertPointFromScreen(middle).x as f32
}

/// Hover `at` until a hint that `wanted` accepts shows; returns its card.
/// The person's own pointer crossing the window ends the hover, so it is
/// made again every second.
async fn hover_until(
    cx: &mut AsyncApp,
    env: &Env<'_>,
    content: &NSView,
    at: (f32, f32),
    label: &str,
    wanted: impl Fn(&str) -> bool,
) -> Retained<NSView> {
    let mut polls = 0;
    wait_for(cx, label, |cx| {
        if polls % 40 == 0 {
            cx.update_window(env.window.into(), |_, window, cx| {
                window.simulate_mouse_move(gpui::point(gpui::px(at.0), gpui::px(at.1)), cx);
            })
            .unwrap();
        }
        polls += 1;
        wanted(&hint_label(content)?)
            .then(|| mounted_hint(content))
            .flatten()
    })
    .await
}

/// [`capture`] once the hint has faded in.
async fn capture_settled(cx: &mut AsyncApp, native: &NSWindow, name: &str) {
    if std::env::var_os("CLAST_SHELL_CAPTURE_DIR").is_some() {
        cx.background_executor()
            .timer(Duration::from_millis(150))
            .await;
        capture(native, name);
    }
}

/// What the hint on screen says.
fn hint_label(content: &NSView) -> Option<String> {
    let card = mounted_hint(content).filter(|card| !card.isHidden())?;
    let parts = card.subviews();
    let label = parts
        .iter()
        .find_map(|part| part.downcast::<NSTextField>().ok())?;
    Some(label.stringValue().to_string())
}

/// Right-click the tab row at `y` and pick `pick`, the menu's first item.
/// Copy for Agent follows it on a tab no agent has. A native menu is a
/// window above every view of this one.
async fn pick_in_tab_menu(
    cx: &mut AsyncApp,
    env: &Env<'_>,
    native: &NSWindow,
    y: f32,
    key: &'static [(&'static str, u16)],
    pick: &'static str,
) {
    let items = type_into_next_menu(native, key, pick);
    right_click(cx, env, 150., y);
    wait_for(cx, "the tab's menu", |_| {
        (!items.borrow().is_empty()).then_some(())
    })
    .await;
    assert_eq!(items.take(), [pick, "Copy for Agent"]);
}

/// Take the only tab from its row's menu and hand it back.
async fn check_tab_menu(cx: &mut AsyncApp, env: &Env<'_>, native: &NSWindow) {
    for (key, pick, taken) in [
        (&[("t", 17)], "Take control", true),
        (&[("h", 4)], "Hand back", false),
    ] {
        // The person's click elsewhere dismisses a menu before its pick.
        let mut landed = false;
        for attempt in 1..=3 {
            pick_in_tab_menu(cx, env, native, 105., key, pick).await;
            for _ in 0..120 {
                landed = cx.read_entity(&env.shell, |shell, _| {
                    shell.frame().tabs().iter().any(|tab| tab.held_by_you) == taken
                });
                if landed {
                    break;
                }
                cx.background_executor()
                    .timer(Duration::from_millis(25))
                    .await;
            }
            if landed {
                break;
            }
            eprintln!("{pick} did not land, attempt {attempt}");
        }
        assert!(landed, "{pick} from the tab's menu never landed");
    }
    println!("ok a_tab_rows_menu_is_native_and_its_pick_lands");
}

async fn check_usage(cx: &mut AsyncApp, env: &Env<'_>, native: &NSWindow, engine: &str) {
    let content = native.contentView().unwrap();
    let x = toolbar_button(cx, &content, "the usage gauge", |name| {
        name.ends_with("Toggle resource details")
    })
    .await;
    cx.update_window(env.window.into(), |_, window, cx| {
        window.simulate_mouse_move(gpui::point(gpui::px(x), gpui::px(22.)), cx);
    })
    .unwrap();
    let summary = wait_for(cx, "CPU gauge summary", |_| {
        hint_text(&content)
            .into_iter()
            .find(|line| line.starts_with("Clast CPU"))
    })
    .await;
    for label in ["App", "Service", "RAM", "Partial"] {
        assert!(summary.contains(label), "{summary}");
    }
    assert!(!summary.contains("unavailable"), "{summary}");
    let card = mounted_hint(&content).unwrap();
    let frame = card.convertRect_toView(card.bounds(), Some(&content));
    let top = if content.isFlipped() {
        frame.origin.y
    } else {
        content.bounds().size.height - frame.origin.y - frame.size.height
    };
    assert!(top >= 44., "usage hint overlaps the toolbar at {top}");
    cx.background_executor()
        .timer(Duration::from_millis(200))
        .await;
    capture(native, &format!("usage-{engine}-hover"));
    click_at(native, f64::from(x), 22.);
    cx.update_window(env.window.into(), |_, window, cx| {
        window.simulate_mouse_move(gpui::point(gpui::px(500.), gpui::px(300.)), cx);
    })
    .unwrap();
    cx.background_executor().timer(Duration::from_secs(2)).await;
    capture(native, &format!("usage-{engine}-details"));
    for (key, name) in [
        ("2", "memory"),
        ("3", "both"),
        ("h", "history"),
        ("r", "reset"),
    ] {
        cx.update_window(env.window.into(), |_, window, cx| {
            window.dispatch_keystroke(gpui::Keystroke::parse(key).unwrap(), cx);
        })
        .unwrap();
        cx.background_executor()
            .timer(Duration::from_millis(300))
            .await;
        capture(native, &format!("usage-{engine}-{name}"));
    }
    if engine == "webkit" {
        click_at(native, 440., 360.);
    }
    send_key(native, "\u{1b}", 53);
    cx.background_executor()
        .timer(Duration::from_millis(300))
        .await;
    capture(native, &format!("usage-{engine}-closed"));
}

fn own_tabs(cx: &mut AsyncApp, env: &Env<'_>) -> Vec<Tab> {
    cx.read_entity(&env.shell, |shell, _| {
        let tabs = shell.frame().tabs();
        tabs.iter().map(|tab| tab.tab.clone()).collect()
    })
}

fn file_action(cx: &mut AsyncApp, env: &Env<'_>, title: &str) {
    menu_action(cx, env, "File", title);
}

fn menu_action(cx: &mut AsyncApp, env: &Env<'_>, menu_name: &str, title: &str) {
    // Through the untyped handle: the typed one holds `Root`, which the draw
    // reads.
    cx.update_window(*env.window, |_, window, cx| {
        let file = cx
            .get_menus()
            .unwrap()
            .into_iter()
            .find(|menu| menu.name == menu_name)
            .unwrap();
        let action = file
            .items
            .into_iter()
            .find_map(|item| match item {
                gpui::OwnedMenuItem::Action { name, action, .. } if name == title => Some(action),
                _ => None,
            })
            .expect("menu action");
        // GPUI looks for the focused element in the last frame it drew. One
        // focused since then, as a new tab's page, has no actions there. A
        // key the person presses draws first too.
        window.draw(cx).clear(cx);
        assert!(window.is_action_available(action.as_ref(), cx), "{title}");
        window.dispatch_action(action, cx);
    })
    .unwrap();
}

async fn other_engine(cx: &mut AsyncApp, env: &Env<'_>, native: &NSWindow, answer: &'static str) {
    use objc2_app_kit::NSButton;
    fn find(view: Retained<NSView>, answer: &str) -> Option<Retained<NSButton>> {
        let children = view.subviews();
        view.downcast::<NSButton>()
            .ok()
            .filter(|button| button.title().to_string() == answer)
            .or_else(|| children.iter().find_map(|child| find(child, answer)))
    }
    // AppKit activates the app when it presents a sheet. In background
    // runs answer the same prompt through GPUI's in-window renderer.
    if !crate::native_focus::focus_tests_enabled() {
        let index = usize::from(answer != "Cancel");
        let (send, mut prompts) = tokio::sync::mpsc::unbounded_channel();
        let observer = cx.update(|cx| {
            cx.set_prompt_builder(move |level, message, detail, actions, handle, window, cx| {
                assert_eq!(actions[index].label().as_ref(), answer);
                gpui::fallback_prompt_renderer(level, message, detail, actions, handle, window, cx)
            });
            cx.observe_new::<gpui::FallbackPromptRenderer>(move |_, _, cx| {
                send.send(cx.entity()).unwrap();
            })
        });
        file_action(cx, env, "Open in Other Engine…");
        let prompt = wait_for(cx, answer, |_| prompts.try_recv().ok()).await;
        drop(observer);
        cx.update(|cx| {
            cx.reset_prompt_builder();
            prompt.update(cx, |_, cx| cx.emit(gpui::PromptResponse(index)));
        });
        return;
    }
    file_action(cx, env, "Open in Other Engine…");
    let button = wait_for(cx, answer, |_| {
        find(native.attachedSheet()?.contentView()?, answer)
    })
    .await;
    if answer == "Cancel" {
        cx.background_executor()
            .timer(Duration::from_millis(400))
            .await;
        capture(native, "open-in-confirmation");
    }
    // SAFETY: The live sheet owns the button and its action on the main thread.
    unsafe { button.performClick(None) };
    wait_for(cx, "engine sheet dismissed", |_| {
        native.attachedSheet().is_none().then_some(())
    })
    .await;
}

/// #397: a personal Chromium tab has a pixel for every pixel of the view
/// showing it, so it is as sharp as a WebKit view: when shown, after the
/// window is resized, and on a display of another density.
async fn fills_the_view(cx: &mut AsyncApp, env: &Env<'_>, native: &NSWindow) {
    let sharp = async |cx: &mut AsyncApp, label: &str| {
        wait_for(cx, label, |cx| {
            let view = watch_view(native)?.bounds().size;
            let scale = native.backingScaleFactor();
            let want = [view.width, view.height].map(|side| side.round() * scale);
            let frame = cx.read_entity(&env.shell, |shell, _| shell.watched_frame().cloned())?;
            let (width, height) = clast_browser_movie::jpeg_size(&frame)?;
            ([f64::from(width), f64::from(height)] == want).then_some(want)
        })
        .await
    };
    let shown = sharp(cx, "a frame with the view's pixels").await;
    let home = native.frame();
    let mut smaller = home;
    smaller.size.width -= 120.0;
    smaller.size.height -= 80.0;
    native.setFrame_display(smaller, true);
    let resized = sharp(cx, "a frame with the resized view's pixels").await;
    assert!(resized[0] < shown[0] && resized[1] < shown[1]);
    native.setFrame_display(home, true);
    assert_eq!(sharp(cx, "the first size again").await, shown);

    let here = native.backingScaleFactor();
    let screens = NSScreen::screens(MainThreadMarker::new().unwrap());
    let Some(other) = screens.iter().find(|s| s.backingScaleFactor() != here) else {
        println!("skipped: no display of another density");
        return;
    };
    let origin = other.frame().origin;
    native.setFrameOrigin(NSPoint::new(origin.x + 40.0, origin.y + 40.0));
    wait_for(cx, "the window on the other display", |_| {
        (native.backingScaleFactor() != here).then_some(())
    })
    .await;
    let moved = sharp(cx, "a frame at the other display's density").await;
    println!("personal Chromium pixels: {shown:?} at {here}x, {moved:?} on the other display");
    // The frame arrives before AppKit draws it.
    cx.background_executor()
        .timer(Duration::from_millis(300))
        .await;
    capture(native, "personal-chromium-other-display");
    native.setFrameOrigin(home.origin);
    wait_for(cx, "the window back on its display", |_| {
        (native.backingScaleFactor() == here).then_some(())
    })
    .await;
    sharp(cx, "a frame back at the first density").await;
}

async fn personal_chromium(cx: &mut AsyncApp, env: &Env<'_>, native: &NSWindow, state_dir: &Path) {
    use objc2_foundation::{NSNotFound, NSRange};
    use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
    let (url, server) = env.runtime.spawn(async {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/", listener.local_addr().unwrap());
        let server = tokio::spawn(async move {
            while let Ok((mut client, _)) = listener.accept().await {
                tokio::spawn(async move {
                    let mut request = [0; 4096];
                    if client.read(&mut request).await.is_ok() {
                        let _ = client.write_all(b"HTTP/1.1 200 OK\r\nContent-Type: text/html\r\nConnection: close\r\n\r\n<title>Personal form</title><input style='position:fixed;inset:0;width:100%;height:100%;font-size:48px' oninput='location.hash=this.value'><script>document.querySelector('input').focus(); location.hash=document.cookie || localStorage.seen ? 'shared' : 'ready'; document.cookie='seen=yes'; localStorage.seen='yes'</script>").await;
                    }
                });
            }
        });
        (url, server)
    }).await.unwrap();
    let before = env.sessions().await;
    clast_browser_sdk::settings::set(state_dir, "newtab.engine", "chromium").unwrap();
    file_action(cx, env, "New Tab");
    let frame =
        |cx: &mut AsyncApp| cx.read_entity(&env.shell, |shell, _| shell.watched_frame().cloned());
    wait_for(cx, "Home before opening Chromium", |cx| {
        cx.read_entity(&env.shell, |shell, _| shell.home_visible().then_some(()))
    })
    .await;
    assert!(frame(cx).is_none());
    assert_eq!(before.len(), env.sessions().await.len(), "no agent session");
    // Install the input handler before sending text. An occluded window
    // can stop receiving frame callbacks while Home is idle.
    cx.update_window(*env.window, |_, window, cx| window.draw(cx).clear(cx))
        .unwrap();
    assert!(
        env.window
            .update(cx, |_, window, cx| {
                env.shell.read(cx).address_has_focus(window, cx)
            })
            .unwrap()
    );
    let responder = native.firstResponder().unwrap();
    assert!(responder.respondsToSelector(objc2::sel!(insertText:replacementRange:)));
    let text = NSString::from_str(&url);
    // SAFETY: NSTextInputClient inserts at the selection for NSNotFound.
    let _: () = unsafe {
        objc2::msg_send![&responder, insertText: &*text, replacementRange: NSRange::new(NSNotFound as usize, 0)]
    };
    wait_for(cx, "typed Chromium address", |cx| {
        cx.read_entity(&env.shell, |shell, cx| {
            (shell.address_text(cx).as_ref() == url).then_some(())
        })
    })
    .await;
    send_key(native, "\r", 36);
    wait_for(cx, "personal form", |cx| {
        cx.read_entity(&env.shell, |shell, cx| {
            shell.address_text(cx).ends_with("#ready").then_some(())
        })
    })
    .await;
    wait_for(cx, "personal page rendered", frame).await;
    assert_eq!(before.len(), env.sessions().await.len(), "no agent session");
    // As with the watched page below, receiving the frame does not mount
    // its AppKit input view until the window draws.
    native.orderFrontRegardless();
    let view = wait_for(cx, "personal input view", |_| watch_view(native)).await;
    send_mouse_down(&view);
    send_mouse(&view, NSEventType::LeftMouseUp, 0.);
    send_key(native, "h", 4);
    wait_for(cx, "first personal key", |cx| {
        cx.read_entity(&env.shell, |shell, cx| {
            shell.address_text(cx).ends_with("#h").then_some(())
        })
    })
    .await;
    // #408: the key made a history entry for the mouse's buttons.
    for (button, want) in [
        (history_button::BACK, "#ready"),
        (history_button::FORWARD, "#h"),
    ] {
        history_button::press(&view, button);
        address_becomes(cx, env, want).await;
    }
    println!("ok mouse_history_buttons_move_a_personal_chromium_tab");
    menu_action(cx, env, "View", "Focus Address Bar");
    wait_for(cx, "focus personal address", |cx| {
        env.window
            .update(cx, |_, window, cx| {
                env.shell
                    .read(cx)
                    .address_has_focus(window, cx)
                    .then_some(())
            })
            .unwrap()
    })
    .await;
    menu_action(cx, env, "View", "Focus Page");
    wait_for(cx, "return focus to personal page", |cx| {
        env.window
            .update(cx, |_, window, cx| {
                (!env.shell.read(cx).address_has_focus(window, cx)).then_some(())
            })
            .unwrap()
    })
    .await;
    send_key(native, "i", 34);
    wait_for(cx, "personal form input", |cx| {
        cx.read_entity(&env.shell, |shell, cx| {
            shell.address_text(cx).ends_with("#hi").then_some(())
        })
    })
    .await;
    // Address events can arrive before AppKit draws the updated page.
    cx.background_executor()
        .timer(Duration::from_millis(300))
        .await;
    capture(native, "personal-chromium");
    fills_the_view(cx, env, native).await;
    other_engine(cx, env, native, "Cancel").await;
    assert!(cx.read_entity(&env.shell, |shell, cx| {
        shell.address_text(cx).ends_with("#hi")
    }));
    other_engine(cx, env, native, "Open in WebKit").await;
    wait_for(cx, "isolated WebKit form", |cx| {
        cx.read_entity(&env.shell, |shell, cx| {
            (shell.address_text(cx).ends_with("#ready") && shell.watched_frame().is_none())
                .then_some(())
        })
    })
    .await;
    assert_eq!(before.len(), env.sessions().await.len());
    let webkit = wait_for(cx, "visible isolated WebKit view", |_| {
        fn find(view: Retained<NSView>) -> Option<Retained<WKWebView>> {
            if view.isHidden() {
                return None;
            }
            let children = view.subviews();
            view.downcast::<WKWebView>()
                .ok()
                .or_else(|| children.iter().find_map(find))
        }
        find(native.contentView()?)
    })
    .await;
    menu_action(cx, env, "View", "Focus Page");
    wait_for(cx, "WebKit input focus", |_| {
        native
            .firstResponder()?
            .downcast::<NSView>()
            .ok()?
            .isDescendantOf(&webkit)
            .then_some(())
    })
    .await;
    send_mouse_down(&webkit);
    send_mouse(&webkit, NSEventType::LeftMouseUp, 0.);
    send_key(native, "w", 13);
    wait_for(cx, "WebKit edited independently", |cx| {
        cx.read_entity(&env.shell, |shell, cx| {
            shell.address_text(cx).ends_with("#w").then_some(())
        })
    })
    .await;
    cx.background_executor()
        .timer(Duration::from_millis(300))
        .await;
    capture(native, "open-in-webkit");
    clast_browser_sdk::settings::set(state_dir, "newtab.engine", "automatic").unwrap();
    other_engine(cx, env, native, "Open in Chromium").await;
    wait_for(cx, "isolated Chromium form", |cx| {
        cx.read_entity(&env.shell, |shell, cx| {
            (shell.address_text(cx).ends_with("#ready") && shell.watched_frame().is_some())
                .then_some(())
        })
    })
    .await;
    assert_eq!(before.len(), env.sessions().await.len());
    let destination = wait_for(cx, "isolated Chromium view", |_| watch_view(native)).await;
    send_mouse_down(&destination);
    send_mouse(&destination, NSEventType::LeftMouseUp, 0.);
    send_key(native, "c", 8);
    wait_for(cx, "Chromium edited independently", |cx| {
        cx.read_entity(&env.shell, |shell, cx| {
            shell.address_text(cx).ends_with("#c").then_some(())
        })
    })
    .await;
    cx.background_executor()
        .timer(Duration::from_millis(300))
        .await;
    capture(native, "open-in-chromium");
    file_action(cx, env, "Close Tab");
    wait_for(cx, "return to WebKit", |cx| {
        cx.read_entity(&env.shell, |shell, cx| {
            (shell.address_text(cx).ends_with("#w") && shell.watched_frame().is_none())
                .then_some(())
        })
    })
    .await;
    file_action(cx, env, "Close Tab");
    wait_for(cx, "edited original survives both closes", |cx| {
        cx.read_entity(&env.shell, |shell, cx| {
            (shell.address_text(cx).ends_with("#hi") && shell.watched_frame().is_some())
                .then_some(())
        })
    })
    .await;
    file_action(cx, env, "New Chromium Tab");
    wait_for(cx, "second Chromium tab", |cx| {
        cx.read_entity(&env.shell, |shell, cx| {
            (shell.address_text(cx).is_empty() && shell.watched_frame().is_some()).then_some(())
        })
    })
    .await;
    file_action(cx, env, "Close Tab");
    wait_for(cx, "original Chromium form", |cx| {
        cx.read_entity(&env.shell, |shell, cx| {
            (shell.address_text(cx).ends_with("#hi") && shell.watched_frame().is_some())
                .then_some(())
        })
    })
    .await;
    file_action(cx, env, "Close Tab");
    wait_for(cx, "original WebKit tab", |cx| {
        cx.read_entity(&env.shell, |shell, _| shell.own_page().map(|_| ()))
    })
    .await;
    server.abort();
    println!("ok personal_chromium_without_an_agent");
}

/// The menu on the new-tab button, opened from its arrow, by a right click
/// on + and from the keyboard. Each pick opens a tab of that engine.
async fn check_engine_menu(cx: &mut AsyncApp, env: &Env<'_>, native: &NSWindow) {
    const WEBKIT: (&[(&str, u16)], &str) = (&[("\u{f701}", 125)], "New WebKit Tab");
    const CHROMIUM: (&[(&str, u16)], &str) =
        (&[("\u{f701}", 125), ("\u{f701}", 125)], "New Chromium Tab");
    let tabs =
        |cx: &mut AsyncApp| cx.read_entity(&env.shell, |shell, _| shell.frame().tabs().len());
    let chromium =
        |cx: &mut AsyncApp| cx.read_entity(&env.shell, |shell, _| shell.watched_frame().is_some());
    let before = tabs(cx);
    for (how, dark, (keys, pick)) in [
        ("arrow", false, WEBKIT),
        ("right click on +", true, CHROMIUM),
        ("keyboard", false, CHROMIUM),
        ("keyboard", true, WEBKIT),
    ] {
        use_appearance(Some(dark));
        // The person's click elsewhere dismisses a menu before its pick.
        let mut opened = false;
        for attempt in 1..=3 {
            let items = type_into_next_menu(native, keys, pick);
            match how {
                "arrow" => click_at(native, 183., 76.),
                "keyboard" => press_engine_arrow(cx, env),
                _ => right_click(cx, env, 165., 76.),
            }
            wait_for(cx, &format!("the engine menu by {how}"), |_| {
                (!items.borrow().is_empty()).then_some(())
            })
            .await;
            assert_eq!(items.take(), [WEBKIT.1, CHROMIUM.1], "by {how}");
            for _ in 0..400 {
                opened = if pick == CHROMIUM.1 {
                    chromium(cx)
                } else {
                    tabs(cx) == before + 1
                };
                if opened {
                    break;
                }
                cx.background_executor()
                    .timer(Duration::from_millis(25))
                    .await;
            }
            if opened {
                break;
            }
            eprintln!("{pick} by {how} did not land, attempt {attempt}");
        }
        assert!(opened, "{pick} by {how} opened no tab");
        file_action(cx, env, "Close Tab");
        wait_for(cx, "the new tab to close", |cx| {
            (tabs(cx) == before && !chromium(cx)).then_some(())
        })
        .await;
    }
    use_appearance(None);
    println!("ok the_new_tab_buttons_menu_opens_a_tab_in_each_engine");
}

/// The engine menu still opens when the press that asks for it is followed
/// by a Chromium page leaving the window, which closes that page's popups.
async fn check_menu_outlives_page(cx: &mut AsyncApp, env: &Env<'_>, native: &NSWindow) {
    file_action(cx, env, "New Chromium Tab");
    // The last page's view can outlast it, so wait for this page's frame too.
    wait_for(cx, "the Chromium page", |cx| {
        cx.read_entity(&env.shell, |shell, _| shell.watched_frame().map(|_| ()))?;
        watch_view(native)
    })
    .await;
    let items = type_into_next_menu(
        native,
        &[("\u{f701}", 125), ("\u{f701}", 125)],
        "New Chromium Tab",
    );
    // No await between these: the draw that takes the page away comes after
    // the press and before AppKit shows the menu.
    file_action(cx, env, "New Tab");
    right_click(cx, env, 165., 76.);
    cx.update_window(*env.window, |_, window, cx| window.draw(cx).clear(cx))
        .unwrap();
    assert!(watch_view(native).is_none(), "the page left the window");
    wait_for(cx, "the engine menu as a page leaves", |_| {
        (!items.borrow().is_empty()).then_some(())
    })
    .await;
    assert_eq!(items.take(), ["New WebKit Tab", "New Chromium Tab"]);
    // The person's own keys can dismiss the open menu; then Close Tab goes
    // back from Home to the first page.
    let watched = |cx: &mut AsyncApp| {
        cx.read_entity(&env.shell, |shell, _| {
            shell.watched().map(|(_, tab)| tab.clone())
        })
    };
    for _ in 0..400 {
        if watched(cx).is_some() {
            break;
        }
        cx.background_executor()
            .timer(Duration::from_millis(25))
            .await;
    }
    if watched(cx).is_none() {
        file_action(cx, env, "Close Tab");
    }
    while let Some(tab) = watched(cx) {
        file_action(cx, env, "Close Tab");
        wait_for(cx, "the Chromium tab to close", |cx| {
            (watched(cx).as_ref() != Some(&tab)).then_some(())
        })
        .await;
    }
    println!("ok the_engine_menu_outlives_a_leaving_page");
}

/// Draws the app's native parts light or dark, or as the system does.
fn use_appearance(dark: Option<bool>) {
    let app = NSApplication::sharedApplication(MainThreadMarker::new().unwrap());
    let name = dark.map(|dark| {
        NSString::from_str(if dark {
            "NSAppearanceNameDarkAqua"
        } else {
            "NSAppearanceNameAqua"
        })
    });
    // SAFETY: NSAppearance's and NSApplication's own methods, on the main
    // thread; nil gives the app the system's appearance back.
    unsafe {
        let appearance: Option<Retained<objc2::runtime::AnyObject>> = name.and_then(
            |name| objc2::msg_send![objc2::class!(NSAppearance), appearanceNamed: &*name],
        );
        let _: () = objc2::msg_send![&app, setAppearance: appearance.as_deref()];
    }
}

/// Tab to the arrow, the third stop after Home and +, and press Space.
fn press_engine_arrow(cx: &mut AsyncApp, env: &Env<'_>) {
    cx.update_window(*env.window, |_, window, cx| {
        window.blur(cx);
        for _ in 0..3 {
            window.focus_next(cx);
        }
        window.draw(cx).clear(cx);
        let keystroke = gpui::Keystroke::parse("space").unwrap();
        window.dispatch_event(
            gpui::PlatformInput::KeyDown(gpui::KeyDownEvent {
                keystroke: keystroke.clone(),
                is_held: false,
                prefer_character_input: false,
            }),
            cx,
        );
        window.dispatch_event(
            gpui::PlatformInput::KeyUp(gpui::KeyUpEvent { keystroke }),
            cx,
        );
    })
    .unwrap();
}

fn right_click(cx: &mut AsyncApp, env: &Env<'_>, x: f32, y: f32) {
    cx.update_window(env.window.into(), |_, window, cx| {
        let position = gpui::point(gpui::px(x), gpui::px(y));
        window.simulate_mouse_move(position, cx);
        window.dispatch_event(
            gpui::PlatformInput::MouseDown(gpui::MouseDownEvent {
                button: gpui::MouseButton::Right,
                position,
                click_count: 1,
                ..Default::default()
            }),
            cx,
        );
    })
    .unwrap();
}

async fn check(cx: &mut AsyncApp, env: Env<'_>, state_dir: PathBuf) {
    let native = native_window(cx, env.window);
    // Keep the inactive test window drawing while AppKit mounts each view.
    native.setLevel(NSFloatingWindowLevel);
    native.orderFrontRegardless();
    let token = wait_for(cx, "the shell's workspace", |cx| {
        cx.read_entity(&env.shell, |shell, _| {
            shell.workspace_token().map(str::to_owned)
        })
    })
    .await;
    first_tab::open_first_tab(cx, &env.shell, env.window).await;
    wait_for(cx, "WebKit before opening Home", |cx| {
        cx.read_entity(&env.shell, |shell, _| shell.own_page().map(|_| ()))
    })
    .await;
    personal_chromium(cx, &env, &native, &state_dir).await;
    check_menu_outlives_page(cx, &env, &native).await;
    check_engine_menu(cx, &env, &native).await;
    let socket = env.endpoint.socket.clone();
    // An agent connection keeps the shell's own workspace from settling.
    let _own = env
        .runtime
        .spawn(async move { Client::connect(socket, &token).await.unwrap() })
        .await
        .unwrap();
    let (first, first_client) = env.workspace().await;
    let capture_session = std::env::var_os("CLAST_SHELL_CAPTURE_DIR").is_some();
    if capture_session {
        let (_, _second) = env.workspace().await;
        // A workspace no agent connects to gives the capture a Settled row.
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
        env.counts_become(cx, "the capture's three active and one settled", (3, 1))
            .await;
        env.act(cx, |shell, cx| shell.toggle_sessions(cx));
        cx.background_executor()
            .timer(Duration::from_millis(500))
            .await;
        capture(&native, "sessions-section");
        // #20: the hover card with the avatar, over the first Active row of
        // the default 960 × 640 window. A synthetic move leaves the person's
        // cursor alone. Through the untyped handle (#271): the typed one
        // holds `Root`, which the move reads.
        let hover = |cx: &mut AsyncApp, at: (f32, f32)| {
            cx.update_window(env.window.into(), |_, window, cx| {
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
        native.setContentSize(objc2_foundation::NSSize::new(720., 640.));
        let socket = env.endpoint.socket.clone();
        let token = cx.read_entity(&env.shell, |shell, _| {
            shell.workspace_token().unwrap().to_owned()
        });
        const PAGE: &str = "data:text/html,<title>A long tab title for testing sidebar hover hints \
            over a live page</title><h1>Live page</h1>";
        let (mut client, live) = env
            .runtime
            .spawn(async move {
                let mut client = Client::connect(socket, &token).await.unwrap();
                let tab = client.open_tab(Some(PAGE)).await.unwrap();
                (client, tab)
            })
            .await
            .unwrap();
        wait_for(cx, "background tab", |cx| {
            cx.read_entity(&env.shell, |shell, _| {
                shell
                    .frame()
                    .tabs()
                    .iter()
                    .find(|row| row.tab == live && !row.loading)
                    .map(|_| ())
            })
        })
        .await;
        check_hints(cx, &env, &native, "home").await;
        click_at(&native, 80., 137.);
        wait_for(cx, "live page", |_| (web_views(&native) > 0).then_some(())).await;
        check_hints(cx, &env, &native, "webkit").await;
        check_usage(cx, &env, &native, "webkit").await;
        check_tab_menu(cx, &env, &native).await;
        env.runtime
            .spawn(async move { client.close_tab(&live).await.unwrap() })
            .await
            .unwrap();
        native.setContentSize(objc2_foundation::NSSize::new(960., 640.));
    }
    if !capture_session {
        check_hints(cx, &env, &native, "empty").await;
        check_tab_menu(cx, &env, &native).await;
        env.act(cx, |shell, cx| shell.toggle_sessions(cx));
    }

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
    if capture_session {
        native.setContentSize(objc2_foundation::NSSize::new(720., 640.));
        check_hints(cx, &env, &native, "chromium").await;
        check_usage(cx, &env, &native, "chromium").await;
        // Taking the window's own tab ends the watch.
        check_tab_menu(cx, &env, &native).await;
        let banner = wait_for(cx, "the tab offered to watch again", |cx| {
            cx.read_entity(&env.shell, |shell, cx| shell.watch_offer(&first, &tab, cx))
        })
        .await;
        let again = tab.clone();
        env.act(cx, |shell, cx| {
            shell.watch_tab(first.clone(), again, banner, cx)
        });
        wait_for(cx, "a frame of the tab watched again", |cx| frame(cx)).await;
        native.setContentSize(objc2_foundation::NSSize::new(960., 640.));
    }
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

    // #408: the mouse's history buttons take the tab as a click does, but
    // not when there is no history that way.
    let view = wait_for(cx, "the watch view", |_| watch_view(&native)).await;
    address_becomes(cx, &env, "agent</h1>").await;
    history_button::press(&view, history_button::FORWARD);
    cx.background_executor()
        .timer(Duration::from_millis(300))
        .await;
    assert!(
        !cx.read_entity(&env.shell, |shell, _| shell.driving()),
        "a button with nowhere to go took the tab"
    );
    for (button, want) in [
        (history_button::BACK, "font-size:60px'>"),
        (history_button::FORWARD, "agent</h1>"),
    ] {
        history_button::press(&view, button);
        address_becomes(cx, &env, want).await;
    }
    wait_for(cx, "the person to drive the tab", |cx| {
        cx.read_entity(&env.shell, |shell, _| shell.driving().then_some(()))
    })
    .await;
    env.act(cx, |shell, cx| shell.hand_back_watched(cx));
    let held = agent.take().unwrap();
    agent = Some(navigate_once_free(cx, &env, held, &tab, &page("agent")).await);
    println!("ok mouse_history_buttons_move_a_watched_chromium_tab");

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
    let items = type_into_next_menu(&native, &[("l", 37)], "Lemon");
    send_mouse_down(&view);
    send_mouse(&view, NSEventType::LeftMouseUp, 0.0);
    // Opening the menu gets its own, longer wait than the page's.
    wait_for(cx, "the select's menu", |_| {
        (!items.borrow().is_empty()).then_some(())
    })
    .await;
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

    if capture_session {
        wait_for(
            cx,
            "the browser's totals and the watched tab's heap",
            |cx| {
                cx.read_entity(&env.shell, |shell, cx| {
                    let totals = shell.stats_totals(cx)?;
                    let heap = format!("{}: ≈", tab.0);
                    let card = shell.session_card(&first, cx)?;
                    (totals.contains("Memory")
                        && card
                            .iter()
                            .any(|line| line.starts_with(&heap) && line.ends_with(" JS heap")))
                    .then_some(())
                })
            },
        )
        .await;
        capture(&native, "sessions-stats");
    }
    joined_agents_mark_their_tabs(cx, &env, &native).await;

    show_a_backstage_tab(cx, &env, &state_dir, &native).await;
}

/// Approves joins in the native shell and captures their tab badges on demand.
async fn joined_agents_mark_their_tabs(cx: &mut AsyncApp, env: &Env<'_>, native: &NSWindow) {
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
        // `run` turns `auto_allow_join` off.
        wait_for(cx, "the join request", |cx| {
            cx.read_entity(&env.shell, |shell, cx| shell.join_request(cx))
        })
        .await;
        env.act(cx, |shell, cx| shell.answer_join(true, cx));
        agents.push(joining.await.unwrap());
        wait_for(cx, "the join request to go", |cx| {
            cx.read_entity(&env.shell, |shell, cx| {
                shell.join_request(cx).is_none().then_some(())
            })
        })
        .await;
    }
    wait_for(cx, "the joined agents' tabs to reach the sidebar", |cx| {
        cx.read_entity(&env.shell, |shell, _| {
            agents
                .iter()
                .all(|(_, join, tab)| {
                    shell.frame().tabs().iter().any(|row| {
                        row.tab == *tab
                            && row
                                .agent
                                .as_ref()
                                .is_some_and(|agent| agent.grant == join.grant)
                    })
                })
                .then_some(())
        })
    })
    .await;
    if std::env::var_os("CLAST_SHELL_CAPTURE_DIR").is_some() {
        // Clicks a toolbar button, `x` points from the left: a shortcut does
        // not reach a window that is not key.
        let click_toolbar = |x: f64| click_at(native, x, 22.);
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
        cx.update_window(env.window.into(), |_, window, cx| {
            window.simulate_mouse_move(gpui::point(gpui::px(26.), gpui::px(105.)), cx);
        })
        .unwrap();
        wait_for(cx, "collapsed tab title", |_| {
            (hint_text(&native.contentView().unwrap()) == ["New tab"]).then_some(())
        })
        .await;
        capture(native, "rail-title");
        cx.update_window(env.window.into(), |_, window, cx| {
            window.simulate_mouse_move(gpui::point(gpui::px(600.), gpui::px(300.)), cx);
        })
        .unwrap();

        // The second agent's tab with every badge: it takes the tab's notes,
        // and the person takes the tab with the toolbar's hand.
        let (_, join, tab) = &agents[1];
        let (socket, token) = (env.endpoint.socket.clone(), join.token.clone());
        let claimed = tab.clone();
        let claims = env.runtime.spawn(async move {
            let agent = Client::connect(&socket, &token).await.unwrap();
            let mut claims = clast_browser_sdk::NoteClaims::open(agent, "Claude Code")
                .await
                .unwrap();
            claims.claim(&claimed).await.unwrap();
            claims
        });
        let _claims = claims.await.unwrap();
        let badges = |want: (bool, bool)| {
            let (shell, tab) = (&env.shell, tab.clone());
            move |cx: &mut AsyncApp| {
                cx.read_entity(shell, |shell, _| {
                    let row = shell.frame().tabs().iter().find(|t| t.tab == tab)?;
                    let claimed = shell.frame().notes().holder(&tab).is_some();
                    ((claimed, row.held_by_you) == want).then_some(())
                })
            }
        };
        wait_for(cx, "the claimed notes", badges((true, false))).await;
        // A join can notify without selecting its tab. The toolbar acts on
        // the selected row, so click the second agent's tab in the rail.
        click_at(native, 26., 169.);
        wait_for(cx, "the second agent's tab to be selected", |cx| {
            cx.read_entity(&env.shell, |shell, _| {
                (shell.own_page()?.tab == *tab).then_some(())
            })
        })
        .await;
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
    println!("ok joined_agents_mark_their_tabs");
}

pub(crate) fn run() {
    let activation_watch = (!crate::native_focus::focus_tests_enabled())
        .then(crate::native_focus::ActivationWatch::start);
    let runtime = tokio::runtime::Runtime::new().unwrap();
    // Sessions settle quickly, and an agent's connection keeps one active.
    let settings = "[sessions]\nsettle_after = \"3s\"\nauto_allow_join = \"off\"\n";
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
