//! #27: the settings gear stays at the sidebar's foot however many tabs it
//! lists and however narrow it is, and an agent-cursor value changed in the
//! view reaches the next cursor without a restart. #184: the update button
//! beside the gear follows the update check.

use std::panic::{AssertUnwindSafe, catch_unwind};
use std::path::PathBuf;
use std::time::Duration;

use clast_browser_sdk::{Client, Gesture, Origin, Snapshot, Tab, Unit};
use clast_browser_shell::agents::{Action, Agent, Status};
use clast_browser_shell::update::UpdateButton;
use clast_browser_shell::{AGENT_CURSOR_FILE, Shell, open_shell};
use gpui::{AppContext as _, AsyncApp, Entity, Window, WindowHandle};
use gpui_component::Root;
use objc2::{
    MainThreadMarker,
    rc::Retained,
    runtime::{AnyClass, NSObjectProtocol as _},
};
use objc2_app_kit::{
    NSApplication, NSEvent, NSEventModifierFlags, NSEventType, NSFloatingWindowLevel, NSView,
    NSWindow,
};
use objc2_foundation::{NSPoint, NSSize, NSString};
use raw_window_handle::{HasWindowHandle, RawWindowHandle};

type ShellWindow = WindowHandle<Root>;

/// The window's content size: 50 tabs overflow its sidebar.
const WINDOW: (f64, f64) = (740., 520.);
/// The sidebar's default and narrowest widths, and its rail.
const SIDEBAR_WIDTH: f64 = 200.;
const NARROWEST: f64 = 160.;
const RAIL: f64 = 52.;
/// The gear's row is 36 points tall at the sidebar's foot.
const GEAR_FROM_BOTTOM: f64 = 18.;
/// A page that is one large button, for the agent's pointer.
const PAD: &str =
    "data:text/html,%3Cbutton%20style%3D%22width%3A400px%3Bheight%3A300px%22%3EPad%3C%2Fbutton%3E";

fn chrome(window: &Window) -> &NSView {
    let RawWindowHandle::AppKit(handle) = HasWindowHandle::window_handle(window).unwrap().as_raw()
    else {
        panic!("the native harness needs an AppKit window");
    };
    // SAFETY: GPUI owns the live AppKit view for this window borrow.
    unsafe { handle.ns_view.cast::<NSView>().as_ref() }
}

async fn wait_for<T>(
    cx: &mut AsyncApp,
    label: &str,
    mut check: impl FnMut(&mut AsyncApp) -> Option<T>,
) -> T {
    for _ in 0..800 {
        if let Some(result) = check(cx) {
            return result;
        }
        cx.background_executor()
            .timer(Duration::from_millis(25))
            .await;
    }
    panic!("timed out waiting for {label}");
}

async fn delay(cx: &mut AsyncApp, time: Duration) {
    cx.background_executor().timer(time).await;
}

/// A mouse event of `kind` at `(x, y)` points from the view's top-left
/// corner; a button event holds the button.
fn mouse(view: &NSView, kind: NSEventType, x: f64, y: f64) {
    let app = NSApplication::sharedApplication(MainThreadMarker::new().unwrap());
    let window = view.window().unwrap();
    let y = if view.isFlipped() {
        y
    } else {
        view.bounds().size.height - y
    };
    let point = view.convertPoint_toView(NSPoint::new(x, y), None);
    let pressure = if kind == NSEventType::MouseMoved {
        0.
    } else {
        1.
    };
    let event = NSEvent::mouseEventWithType_location_modifierFlags_timestamp_windowNumber_context_eventNumber_clickCount_pressure(
        kind, point, NSEventModifierFlags::empty(), 0., window.windowNumber(), None, 1, 1, pressure,
    )
    .unwrap();
    app.sendEvent(&event);
}

/// A click at `(x, y)` points from the view's top-left corner.
fn click(view: &NSView, x: f64, y: f64) {
    mouse(view, NSEventType::LeftMouseDown, x, y);
    mouse(view, NSEventType::LeftMouseUp, x, y);
}

/// A left-button drag in `view`'s points, as AppKit delivers one.
fn drag(view: &NSView, from: (f64, f64), to: (f64, f64)) {
    let app = NSApplication::sharedApplication(MainThreadMarker::new().unwrap());
    let window = view.window().unwrap();
    let at = |(x, y): (f64, f64)| {
        let y = if view.isFlipped() {
            y
        } else {
            view.bounds().size.height - y
        };
        view.convertPoint_toView(NSPoint::new(x, y), None)
    };
    let steps = [
        (NSEventType::LeftMouseDown, from),
        (
            NSEventType::LeftMouseDragged,
            ((from.0 + to.0) / 2., (from.1 + to.1) / 2.),
        ),
        (NSEventType::LeftMouseDragged, to),
        (NSEventType::LeftMouseUp, to),
    ];
    for (kind, point) in steps {
        let event = NSEvent::mouseEventWithType_location_modifierFlags_timestamp_windowNumber_context_eventNumber_clickCount_pressure(
            kind, at(point), NSEventModifierFlags::empty(), 0., window.windowNumber(), None, 1, 1, 1.,
        )
        .unwrap();
        app.sendEvent(&event);
    }
}

/// ⌃⌘S, which collapses the sidebar to its rail and back.
fn toggle_sidebar(window: &NSWindow) {
    let chars = NSString::from_str("s");
    let event = NSEvent::keyEventWithType_location_modifierFlags_timestamp_windowNumber_context_characters_charactersIgnoringModifiers_isARepeat_keyCode(
        NSEventType::KeyDown,
        NSPoint::ZERO,
        NSEventModifierFlags::Control | NSEventModifierFlags::Command,
        0.,
        window.windowNumber(),
        None,
        &chars,
        &chars,
        false,
        1,
    )
    .unwrap();
    if crate::native_focus::focus_tests_enabled() {
        NSApplication::sharedApplication(MainThreadMarker::new().unwrap()).sendEvent(&event);
    } else if !window.performKeyEquivalent(&event) {
        window.firstResponder().unwrap().keyDown(&event);
    }
}

/// Save the window to `$CLAST_SHELL_CAPTURE_DIR/<name>.png` for PR evidence.
async fn capture(cx: &mut AsyncApp, window: &NSWindow, name: &str) {
    let Some(dir) = std::env::var_os("CLAST_SHELL_CAPTURE_DIR") else {
        return;
    };
    // Let GPUI and WebKit draw the change first.
    delay(cx, Duration::from_millis(500)).await;
    let path = PathBuf::from(dir).join(format!("{name}.png"));
    let status = std::process::Command::new("screencapture")
        .args(["-x", "-o", "-l", &window.windowNumber().to_string()])
        .arg(&path)
        .status()
        .unwrap();
    assert!(status.success(), "screencapture {name}: {status}");
}

fn settings_open(cx: &mut AsyncApp, shell: &Entity<Shell>) -> bool {
    cx.read_entity(shell, |shell, _| shell.settings_are_open())
}

fn tab_count(cx: &mut AsyncApp, shell: &Entity<Shell>) -> usize {
    cx.read_entity(shell, |shell, _| shell.frame().tabs().len())
}

/// A click at the foot of a sidebar `width` points wide opens the settings
/// view, and a second one there returns to the tabs.
async fn gear_at_foot(
    cx: &mut AsyncApp,
    chrome: &NSView,
    shell: &Entity<Shell>,
    width: f64,
    name: &str,
) {
    let native = chrome.window().unwrap();
    capture(cx, &native, name).await;
    let foot = chrome.bounds().size.height - GEAR_FROM_BOTTOM;
    assert!(!settings_open(cx, shell));
    click(chrome, width / 2., foot);
    wait_for(
        cx,
        &format!("the gear at the foot opens settings ({name})"),
        |cx| settings_open(cx, shell).then_some(()),
    )
    .await;
    click(chrome, width / 2., foot);
    wait_for(
        cx,
        &format!("the same spot returns to the tabs ({name})"),
        |cx| (!settings_open(cx, shell)).then_some(()),
    )
    .await;
    println!("ok settings_gear_at_sidebar_foot ({name})");
}

fn cursor_overlay(chrome: &NSView) -> Option<Retained<NSView>> {
    let overlay = AnyClass::get(c"ClastAgentCursorOverlay")?;
    chrome
        .subviews()
        .to_vec()
        .into_iter()
        .find(|view| view.isKindOfClass(overlay))
}

fn snapshot_ref<'a>(snapshot: &'a Snapshot, node: &str) -> &'a str {
    snapshot
        .content
        .text
        .lines()
        .filter(|line| line.contains(node))
        .find_map(|line| line.split_once("[ref=")?.1.split_once(']').map(|(r, _)| r))
        .unwrap_or_else(|| panic!("missing ref for {node} in {:?}", snapshot.content.text))
}

/// A page titled "Tab `n`". Blank tabs would show the new-tab page, which
/// lists this machine's dev servers in the captures.
fn tab_page(n: usize) -> String {
    format!("data:text/html,%3Ctitle%3ETab%20{n}%3C%2Ftitle%3E")
}

/// Opens tabs `numbers`; tab 1 is the launch tab, which is navigated.
async fn open_tabs(
    agent: &mut Option<Client>,
    runtime: &tokio::runtime::Runtime,
    numbers: std::ops::RangeInclusive<usize>,
) {
    let mut client = agent.take().unwrap();
    let client = runtime
        .spawn(async move {
            for n in numbers {
                if n == 1 {
                    let launch = client.list_tabs().await.unwrap().remove(0).tab;
                    client.navigate(&launch, &tab_page(n)).await.unwrap();
                } else {
                    client.open_tab(Some(&tab_page(n))).await.unwrap();
                }
            }
            client
        })
        .await
        .unwrap();
    *agent = Some(client);
}

async fn check_settings_view(
    cx: &mut AsyncApp,
    window: ShellWindow,
    shell: Entity<Shell>,
    socket: PathBuf,
    runtime: &tokio::runtime::Runtime,
) {
    let chrome = window
        .update(cx, |_, window, _| Retained::<NSView>::from(chrome(window)))
        .unwrap();
    let native = chrome.window().unwrap();
    // An occluded GPUI window does not draw. The active app can raise its
    // windows at any time, so stay above normal ones.
    native.setLevel(NSFloatingWindowLevel);
    native.orderFrontRegardless();
    native.setContentSize(NSSize::new(WINDOW.0, WINDOW.1));
    let token = wait_for(cx, "the shell to connect to a hosted workspace", |cx| {
        cx.read_entity(&shell, |shell, _| {
            shell.workspace_token().map(str::to_owned)
        })
    })
    .await;
    wait_for(cx, "the launch tab", |cx| {
        (tab_count(cx, &shell) == 1).then_some(())
    })
    .await;
    let agent_socket = socket.clone();
    let mut agent = Some(
        runtime
            .spawn(async move { Client::connect(agent_socket, &token).await.unwrap() })
            .await
            .unwrap(),
    );

    // 5 and 50 tabs: the list grows, and with 50 it scrolls above the gear.
    open_tabs(&mut agent, runtime, 1..=5).await;
    wait_for(cx, "5 tabs", |cx| {
        (tab_count(cx, &shell) == 5).then_some(())
    })
    .await;
    gear_at_foot(cx, &chrome, &shell, SIDEBAR_WIDTH, "gear-5-tabs").await;
    open_tabs(&mut agent, runtime, 6..=50).await;
    wait_for(cx, "50 tabs", |cx| {
        (tab_count(cx, &shell) == 50).then_some(())
    })
    .await;
    gear_at_foot(cx, &chrome, &shell, SIDEBAR_WIDTH, "gear-50-tabs").await;

    // The narrowest sidebar: a drag past its minimum stops there.
    drag(&chrome, (SIDEBAR_WIDTH, 200.), (40., 200.));
    gear_at_foot(cx, &chrome, &shell, NARROWEST, "gear-50-tabs-narrowest").await;
    toggle_sidebar(&native);
    wait_for(cx, "⌃⌘S to collapse the sidebar to its rail", |cx| {
        cx.read_entity(&shell, |shell, _| shell.sidebar_is_collapsed())
            .then_some(())
    })
    .await;
    gear_at_foot(cx, &chrome, &shell, RAIL, "gear-50-tabs-rail").await;
    toggle_sidebar(&native);
    wait_for(cx, "⌃⌘S to expand it again", |cx| {
        (!cx.read_entity(&shell, |shell, _| shell.sidebar_is_collapsed())).then_some(())
    })
    .await;
    drag(&chrome, (NARROWEST, 200.), (SIDEBAR_WIDTH, 200.));

    // No tabs at all.
    let client = agent.take().unwrap();
    agent = Some(
        runtime
            .spawn(async move {
                let mut client = client;
                for tab in client.list_tabs().await.unwrap() {
                    client.close_tab(&tab.tab).await.unwrap();
                }
                client
            })
            .await
            .unwrap(),
    );
    wait_for(cx, "no tabs", |cx| {
        (tab_count(cx, &shell) == 0).then_some(())
    })
    .await;
    gear_at_foot(cx, &chrome, &shell, SIDEBAR_WIDTH, "gear-0-tabs").await;

    agent_apps_connect_and_fix(cx, window, &chrome, &shell).await;

    agent_cursor_follows_the_view(
        cx,
        window,
        &chrome,
        &shell,
        &socket,
        agent.take().unwrap(),
        runtime,
    )
    .await;

    update_button_follows_the_check(cx, window, &chrome, &shell).await;
}

/// Serves a releases list at `/releases` whose alpha.2 has a Mac app (a
/// signed fixture built in `dir`) and its `SHA256SUMS` under `/assets/`,
/// 404 at `/missing`, and a page for every other path, until the test
/// ends. Returns its origin.
fn serve_release_feed(dir: &std::path::Path) -> String {
    use std::collections::HashMap;
    use std::io::{BufRead, BufReader, Write};

    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let origin = format!("http://{}", listener.local_addr().unwrap());
    let name = clast_browser_shell::update::mac_asset("0.1.0-alpha.2");
    let zip = clast_browser_shell::install::fixture_zip(dir, "0.1.0-alpha.2+abc1234", &name);
    let sums = std::process::Command::new("/usr/bin/shasum")
        .args(["-a", "256"])
        .arg(&name)
        .current_dir(dir)
        .output()
        .unwrap();
    assert!(sums.status.success());
    let mut files = HashMap::new();
    files.insert(format!("/assets/{name}"), std::fs::read(&zip).unwrap());
    files.insert("/assets/SHA256SUMS".to_owned(), sums.stdout);
    let asset = |name: &str| {
        format!(r#"{{"name":"{name}","browser_download_url":"{origin}/assets/{name}"}}"#)
    };
    let release = |tag: &str, assets: &[String]| {
        format!(
            r#"{{"tag_name":"{tag}","draft":false,"prerelease":true,"html_url":"{origin}/release/{tag}","assets":[{}]}}"#,
            assets.join(",")
        )
    };
    let feed = format!(
        "[{},{},{}]",
        release("v0.1.0-alpha.2", &[asset(&name), asset("SHA256SUMS")]),
        release("v0.1.0-nightly.20261207.abc1234", &[]),
        release("v0.1.0-alpha.1", &[]),
    );
    files.insert("/releases".to_owned(), feed.into_bytes());
    let answer = |mut stream: std::net::TcpStream, files: &HashMap<String, Vec<u8>>| {
        let mut reader = BufReader::new(stream.try_clone().unwrap());
        let mut request = String::new();
        let _ = reader.read_line(&mut request);
        let mut line = String::new();
        while reader.read_line(&mut line).unwrap_or(0) > 2 {
            line.clear();
        }
        let path = request.split(' ').nth(1).unwrap_or("/");
        let page;
        let (status, kind, body) = match (path, files.get(path)) {
            ("/missing", _) => (
                "404 Not Found",
                "application/json",
                &br#"{"message":"Not Found"}"#[..],
            ),
            (_, Some(file)) => ("200 OK", "application/octet-stream", &file[..]),
            _ => {
                page = format!("<title>Release</title><h1>Release {path}</h1>");
                ("200 OK", "text/html", page.as_bytes())
            }
        };
        let _ = write!(
            stream,
            "HTTP/1.1 {status}\r\ncontent-type: {kind}\r\ncontent-length: {}\r\nconnection: close\r\n\r\n",
            body.len()
        );
        let _ = stream.write_all(body);
    };
    let files = std::sync::Arc::new(files);
    // A connection each: an engine's idle preconnect must not hold the rest.
    std::thread::spawn(move || {
        for stream in listener.incoming().flatten() {
            let files = files.clone();
            std::thread::spawn(move || answer(stream, &files));
        }
    });
    origin
}

/// Checks as `build` against the feed at `url` and waits for the result.
async fn check_as(
    cx: &mut AsyncApp,
    window: ShellWindow,
    shell: &Entity<Shell>,
    url: &str,
    build: &str,
) -> UpdateButton {
    // SAFETY: the shell reads it only on the check it starts below.
    unsafe { std::env::set_var(clast_browser_shell::update::FEED_ENV, url) };
    let started = window
        .update(cx, |_, _, cx| {
            shell.update(cx, |shell, cx| {
                shell.check_for_updates_as(build, cx);
                shell.update_button_state(cx)
            })
        })
        .unwrap();
    assert_eq!(started, Some(UpdateButton::Checking), "{build}");
    wait_for(cx, &format!("the check as {build}"), |cx| {
        cx.read_entity(shell, |shell, cx| shell.update_button_state(cx))
            .filter(|state| *state != UpdateButton::Checking)
    })
    .await
}

/// The button beside the gear checks, says when the build is current, and
/// turns into Update when the channel has a newer build, which opens its
/// release page in a new tab. A failed check leaves it on Check.
async fn update_button_follows_the_check(
    cx: &mut AsyncApp,
    window: ShellWindow,
    chrome: &NSView,
    shell: &Entity<Shell>,
) {
    let native = chrome.window().unwrap();
    let fixtures = tempfile::tempdir().unwrap();
    let origin = serve_release_feed(fixtures.path());
    let feed = format!("{origin}/releases");
    assert_eq!(
        cx.read_entity(shell, |shell, cx| shell.update_button_state(cx)),
        None,
        "a local test build shows no update button"
    );

    let failed = check_as(
        cx,
        window,
        shell,
        &format!("{origin}/missing"),
        "0.1.0-alpha.1+633078a",
    )
    .await;
    assert_eq!(
        failed,
        UpdateButton::Check {
            tooltip: "Check for updates".into()
        },
        "a failed check stays out of the sidebar"
    );
    capture(cx, &native, "update-idle-sidebar").await;
    toggle_sidebar(&native);
    wait_for(cx, "the rail", |cx| {
        cx.read_entity(shell, |shell, _| shell.sidebar_is_collapsed())
            .then_some(())
    })
    .await;
    capture(cx, &native, "update-idle-rail").await;
    toggle_sidebar(&native);
    window
        .update(cx, |_, window, cx| {
            shell.update(cx, |shell, cx| shell.show_updates(window, cx))
        })
        .unwrap();
    capture(cx, &native, "settings-updates-failed").await;

    let current = check_as(cx, window, shell, &feed, "0.1.0-alpha.2+633078a").await;
    assert_eq!(
        current,
        UpdateButton::Check {
            tooltip: "Up to date · 0.1.0-alpha.2".into()
        },
        "an alpha is not offered the newer nightly"
    );
    capture(cx, &native, "settings-updates-current").await;

    let available = check_as(cx, window, shell, &feed, "0.1.0-alpha.1+633078a").await;
    let UpdateButton::Update { tooltip, release } = available else {
        panic!("alpha.1 is offered alpha.2, got {available:?}");
    };
    assert_eq!(tooltip, "Update to 0.1.0-alpha.2");
    capture(cx, &native, "settings-updates-available").await;
    let foot = chrome.bounds().size.height - GEAR_FROM_BOTTOM;
    click(chrome, SIDEBAR_WIDTH / 2., foot);
    wait_for(cx, "the gear to return to the tabs", |cx| {
        (!settings_open(cx, shell)).then_some(())
    })
    .await;
    capture(cx, &native, "update-available-sidebar").await;
    toggle_sidebar(&native);
    wait_for(cx, "the rail", |cx| {
        cx.read_entity(shell, |shell, _| shell.sidebar_is_collapsed())
            .then_some(())
    })
    .await;
    capture(cx, &native, "update-available-rail").await;

    // The rail's update button sits right above the gear. The pointer
    // reaches it first, as a person's does.
    let tabs = tab_count(cx, shell);
    mouse(chrome, NSEventType::MouseMoved, RAIL / 2., foot - 36.);
    delay(cx, Duration::from_millis(300)).await;
    click(chrome, RAIL / 2., foot - 36.);
    wait_for(cx, "Update to open the release page in a new tab", |cx| {
        cx.read_entity(shell, |shell, _| {
            let frame = shell.frame();
            (frame.tabs().len() == tabs + 1
                && frame.active().is_some_and(|tab| tab.url == release.page))
            .then_some(())
        })
    })
    .await;
    toggle_sidebar(&native);
    wait_for(cx, "the sidebar to expand again", |cx| {
        (!cx.read_entity(shell, |shell, _| shell.sidebar_is_collapsed())).then_some(())
    })
    .await;
    capture(cx, &native, "update-release-page").await;
    println!("ok update_button_follows_the_check");

    // Run from an app bundle, Update downloads, checks and unpacks the
    // release, then offers Restart.
    let installed = tempfile::tempdir().unwrap();
    let bundle = installed.path().join(clast_browser_shell::install::APP);
    std::fs::create_dir_all(&bundle).unwrap();
    let cache = installed.path().join("cache");
    cx.update_entity(shell, |shell, cx| {
        shell.install_updates_into(bundle.clone(), cache.clone(), cx);
    });
    let x = NARROWEST - 18.;
    mouse(chrome, NSEventType::MouseMoved, x, foot);
    delay(cx, Duration::from_millis(300)).await;
    click(chrome, x, foot);
    let restart = wait_for(cx, "Update to download and unpack the release", |cx| {
        cx.read_entity(shell, |shell, cx| shell.update_button_state(cx))
            .filter(|state| !matches!(state, UpdateButton::Downloading { .. }))
    })
    .await;
    assert_eq!(
        restart,
        UpdateButton::Restart {
            tooltip: "Restart to update to 0.1.0-alpha.2".into()
        }
    );
    let app = clast_browser_shell::install::download_dir(&cache, "0.1.0-alpha.2")
        .join("Clast-Browser-0.1.0-alpha.2-macos-arm64/Clast Browser.app");
    assert!(
        app.join("Contents/MacOS/clast-browser").is_file(),
        "the unpacked app waits in the cache"
    );
    capture(cx, &native, "update-restart-sidebar").await;
    toggle_sidebar(&native);
    wait_for(cx, "the rail", |cx| {
        cx.read_entity(shell, |shell, _| shell.sidebar_is_collapsed())
            .then_some(())
    })
    .await;
    capture(cx, &native, "update-restart-rail").await;
    toggle_sidebar(&native);
    window
        .update(cx, |_, window, cx| {
            shell.update(cx, |shell, cx| shell.show_updates(window, cx))
        })
        .unwrap();
    capture(cx, &native, "settings-updates-restart").await;
    println!("ok update_downloads_and_waits_for_restart");
}

/// A stand-in `claude` keeping one entry in `$CLAST_STUB_DIR`, printing
/// what `claude mcp get` prints for it.
const STUB_CLAUDE: &str = r#"#!/bin/sh
s="$CLAST_STUB_DIR/claude.store"
case "$2" in
get) [ -f "$s" ] || { echo "No MCP server named \"$3\"."; exit 1; }
  echo "$3:"; echo "  Type: stdio"; cat "$s";;
remove) rm -f "$s";;
add) shift 2; env=""
  while [ $# -gt 0 ]; do case "$1" in
    -s) shift 2;; -e) env="$env    $2
"; shift 2;; --) shift; break;; *) shift;; esac; done
  cmd=$1; shift
  { echo "  Command: $cmd"; echo "  Args: $*"; echo "  Environment:"; printf %s "$env"; } > "$s";;
esac
"#;

/// Points the agent apps at stand-ins before the shell reads them: a
/// `claude` that starts with a stale entry, and a link. Returns the stub
/// directory.
fn stub_agents() -> PathBuf {
    use std::os::unix::fs::PermissionsExt as _;
    let dir = tempfile::tempdir().unwrap().keep();
    let bin = dir.join("bin");
    std::fs::create_dir_all(&bin).unwrap();
    let claude = bin.join("claude");
    std::fs::write(&claude, STUB_CLAUDE).unwrap();
    std::fs::set_permissions(&claude, std::fs::Permissions::from_mode(0o755)).unwrap();
    let link = dir.join("link/clast-browser");
    std::fs::create_dir_all(link.parent().unwrap()).unwrap();
    std::fs::write(&link, "#!/bin/sh\necho build-native\n").unwrap();
    std::fs::set_permissions(&link, std::fs::Permissions::from_mode(0o755)).unwrap();
    std::fs::write(
        dir.join("claude.store"),
        "  Command: /home/u/.cargo/bin/clast-browser-mcp\n  Args:\n  Environment:\n    CLAST_BROWSER_TOKEN=old\n",
    )
    .unwrap();
    let path = std::env::var_os("PATH").unwrap_or_default();
    let path =
        std::env::join_paths(std::iter::once(bin).chain(std::env::split_paths(&path))).unwrap();
    // SAFETY: before the application starts any thread that reads them.
    unsafe {
        std::env::set_var("PATH", path);
        std::env::set_var("CLAST_STUB_DIR", &dir);
        std::env::set_var("CLAST_BROWSER_LINK_DIR", link.parent().unwrap());
    }
    dir
}

/// The Agents section reads the agents through their CLIs; Fix replaces the
/// stale entry with the link and no token, off the UI thread.
async fn agent_apps_connect_and_fix(
    cx: &mut AsyncApp,
    window: ShellWindow,
    chrome: &NSView,
    shell: &Entity<Shell>,
) {
    let stub = PathBuf::from(std::env::var_os("CLAST_STUB_DIR").unwrap());
    let foot = chrome.bounds().size.height - GEAR_FROM_BOTTOM;
    click(chrome, SIDEBAR_WIDTH / 2., foot);
    wait_for(cx, "the gear to open settings", |cx| {
        settings_open(cx, shell).then_some(())
    })
    .await;
    window
        .update(cx, |_, _, cx| {
            shell.update(cx, |shell, cx| shell.show_agent_apps(cx))
        })
        .unwrap();
    let claude = |cx: &mut AsyncApp| {
        cx.read_entity(shell, |shell, _| {
            shell
                .agent_reports()?
                .into_iter()
                .find(|report| report.agent == Agent::Claude)
        })
    };
    let report = wait_for(cx, "the agents to be read", claude).await;
    assert!(matches!(report.status, Status::NeedsFix(_)), "{report:?}");
    assert_eq!(report.build.as_deref(), Some("build-native"));
    assert_eq!(report.actions(), [Action::Fix, Action::Remove]);
    capture(cx, &chrome.window().unwrap(), "settings-agents-needs-fix").await;

    window
        .update(cx, |_, _, cx| {
            shell.update(cx, |shell, cx| {
                shell.change_agent(Agent::Claude, Action::Fix, cx)
            })
        })
        .unwrap();
    let report = wait_for(cx, "Fix to finish", |cx| {
        claude(cx).filter(|report| report.status == Status::Current)
    })
    .await;
    assert_eq!(report.actions(), [Action::Remove]);
    let stored = std::fs::read_to_string(stub.join("claude.store")).unwrap();
    assert!(stored.contains("link/clast-browser"), "{stored}");
    assert!(!stored.contains("CLAST_BROWSER_TOKEN"), "{stored}");
    capture(cx, &chrome.window().unwrap(), "settings-agents-connected").await;

    click(chrome, SIDEBAR_WIDTH / 2., foot);
    wait_for(cx, "the tabs to come back", |cx| {
        (!settings_open(cx, shell)).then_some(())
    })
    .await;
    println!("ok agent_apps_fix_replaces_a_stale_entry");
}

/// The agent hovers the pad; returns the client.
async fn hover(runtime: &tokio::runtime::Runtime, client: Client, tab: Tab, x: f64) -> Client {
    runtime
        .spawn(async move {
            let mut client = client;
            let snapshot = client.snapshot(&tab).await.unwrap();
            let pad = snapshot_ref(&snapshot, "button \"Pad\"").to_owned();
            client
                .pointer(
                    &tab,
                    &pad,
                    Gesture::Hover { x, y: 120. },
                    Origin::Border,
                    Unit::Px,
                )
                .await
                .unwrap();
            client
        })
        .await
        .unwrap()
}

async fn agent_cursor_follows_the_view(
    cx: &mut AsyncApp,
    window: ShellWindow,
    chrome: &NSView,
    shell: &Entity<Shell>,
    socket: &std::path::Path,
    client: Client,
    runtime: &tokio::runtime::Runtime,
) {
    let native = chrome.window().unwrap();
    let file = socket.parent().unwrap().join(AGENT_CURSOR_FILE);
    let (client, tab) = runtime
        .spawn(async move {
            let mut client = client;
            let tab = client.open_tab(Some(PAD)).await.unwrap();
            client.select_tab(&tab).await.unwrap();
            (client, tab)
        })
        .await
        .unwrap();
    wait_for(cx, "the pad tab to be active", |cx| {
        cx.read_entity(shell, |shell, _| {
            shell
                .frame()
                .active()
                .and_then(|row| (row.tab == tab && !row.loading).then_some(()))
        })
    })
    .await;
    let client = hover(runtime, client, tab.clone(), 100.).await;
    let size = |cx: &mut AsyncApp| {
        cx.read_entity(shell, |shell, _| {
            shell
                .agent_cursor_settings()
                .map(|settings| settings.visibility.size_px)
        })
    };
    let before = wait_for(cx, "the cursor to draw with the default size", |cx| {
        size(cx).filter(|&size| size == 26.)
    })
    .await;
    let overlay = wait_for(cx, "the overlay to show the cursor", |_| {
        cursor_overlay(chrome).filter(|overlay| !overlay.isHidden())
    })
    .await;
    capture(cx, &native, "agent-cursor-before").await;

    // The view's slider, moved as an arrow key moves it, writes the file.
    let foot = chrome.bounds().size.height - GEAR_FROM_BOTTOM;
    click(chrome, SIDEBAR_WIDTH / 2., foot);
    wait_for(cx, "the gear to open settings", |cx| {
        settings_open(cx, shell).then_some(())
    })
    .await;
    let moved = window
        .update(cx, |_, window, cx| {
            shell.update(cx, |shell, cx| {
                shell.step_cursor_slider("visibility.size_px", 18., window, cx)
            })
        })
        .unwrap();
    assert!(moved, "the view has a Size slider");
    // The settings view covers the page, and its cursor with it.
    wait_for(cx, "the cursor to hide under the settings view", |_| {
        overlay.isHidden().then_some(())
    })
    .await;
    let written = wait_for(cx, "the view to write agent-cursor.json", |_| {
        let json = std::fs::read_to_string(&file).ok()?;
        let settings = clast_browser_cursor::Settings::from_json(&json).ok()?;
        (settings.visibility.size_px > 40.).then_some(settings.visibility.size_px)
    })
    .await;
    capture(cx, &native, "settings-agent-cursor").await;

    // Back to the tabs: the next cursor draws with the new size, from the
    // same service and window.
    click(chrome, SIDEBAR_WIDTH / 2., foot);
    wait_for(cx, "the tabs to come back", |cx| {
        (!settings_open(cx, shell)).then_some(())
    })
    .await;
    let _client = hover(runtime, client, tab, 140.).await;
    wait_for(cx, "the next cursor to draw with the view's size", |cx| {
        size(cx).filter(|&size| size == written)
    })
    .await;
    // The overlay reads the size before it shows over the uncovered page.
    wait_for(cx, "the cursor to be back over its page", |_| {
        (!overlay.isHidden()).then_some(())
    })
    .await;
    capture(cx, &native, "agent-cursor-after").await;
    println!("ok cursor_value_from_the_view_reaches_the_next_cursor ({before} to {written})");
}

pub(crate) fn run() {
    let focus_tests = crate::native_focus::focus_tests_enabled();
    let activation_watch = (!focus_tests).then(crate::native_focus::ActivationWatch::start);
    stub_agents();
    let runtime = tokio::runtime::Runtime::new().unwrap();
    let (daemon, endpoint) = runtime.block_on(crate::daemon::start());
    let socket = endpoint.socket.clone();

    gpui_platform::application()
        .with_assets(clast_browser_shell::ShellAssets)
        .run(move |cx| {
            let window = open_shell(cx, runtime.handle(), Ok(endpoint), focus_tests);
            let shell = window
                .update(cx, |root, _, _| {
                    root.view().clone().downcast().ok().unwrap()
                })
                .unwrap();
            if focus_tests {
                cx.activate(true);
            }
            cx.spawn(async move |cx| {
                let result = {
                    let mut test = std::pin::pin!(async {
                        check_settings_view(cx, window, shell, socket, &runtime).await;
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
