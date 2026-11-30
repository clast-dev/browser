//! The address suggestion list over a real WebKit page and on a new tab.

use std::panic::{AssertUnwindSafe, catch_unwind};
use std::path::PathBuf;
use std::time::Duration;

use clast_browser_sdk::Endpoint;
use clast_browser_shell::{Shell, open_shell};
use gpui::{AppContext as _, AsyncApp, Entity, WindowHandle};
use gpui_component::Root;
use objc2::{
    MainThreadMarker, Message as _, msg_send, rc::Retained, runtime::NSObjectProtocol as _, sel,
};
use objc2_app_kit::{
    NSAppearance, NSAppearanceCustomization as _, NSAppearanceNameAqua, NSAppearanceNameDarkAqua,
    NSApplication, NSEvent, NSEventModifierFlags, NSEventType, NSScrollView, NSTextField, NSView,
    NSWindow,
};
use objc2_foundation::{NSNotFound, NSPoint, NSRange, NSString};
use objc2_web_kit::WKWebView;
use raw_window_handle::{HasWindowHandle, RawWindowHandle};
use tokio::io::{AsyncBufReadExt as _, AsyncWriteExt as _, BufReader};
use tokio::net::TcpListener;

async fn serve() -> String {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move {
        while let Ok((mut client, _)) = listener.accept().await {
            tokio::spawn(async move {
                let mut request = BufReader::new(&mut client);
                let mut line = String::new();
                request.read_line(&mut line).await.unwrap();
                let title = match line.split_whitespace().nth(1) {
                    Some("/atlas") => "Atlas field notes",
                    _ => "Local travel guide",
                };
                let body = format!(
                    "<!doctype html><title>{title}</title><main style='font:20px system-ui;padding:72px 28px;color:#23334c'><h1>{title}</h1><p>A page from the local guide.</p></main>"
                );
                let reply = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: text/html\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = client.write_all(reply.as_bytes()).await;
            });
        }
    });
    base
}

async fn wait_for<T>(
    cx: &mut AsyncApp,
    label: &str,
    mut check: impl FnMut(&mut AsyncApp) -> Option<T>,
) -> T {
    for _ in 0..400 {
        if let Some(value) = check(cx) {
            return value;
        }
        cx.background_executor()
            .timer(Duration::from_millis(25))
            .await;
    }
    panic!("timed out waiting for {label}");
}

fn key(window: &NSWindow, text: &str, code: u16, modifiers: NSEventModifierFlags) {
    let chars = NSString::from_str(text);
    let event = NSEvent::keyEventWithType_location_modifierFlags_timestamp_windowNumber_context_characters_charactersIgnoringModifiers_isARepeat_keyCode(
        NSEventType::KeyDown, NSPoint::ZERO, modifiers, 0., window.windowNumber(),
        None, &chars, &chars, false, code,
    ).unwrap();
    if !modifiers.contains(NSEventModifierFlags::Command) || !window.performKeyEquivalent(&event) {
        window.firstResponder().unwrap().keyDown(&event);
    }
}

fn type_text(window: &NSWindow, text: &str) {
    let responder = window.firstResponder().unwrap();
    let text = NSString::from_str(text);
    assert!(responder.respondsToSelector(sel!(insertText:replacementRange:)));
    // SAFETY: The first responder implements NSTextInputClient. NSNotFound
    // inserts at its selection, as a text input method does.
    let _: () = unsafe {
        msg_send![&responder, insertText: &*text, replacementRange: NSRange::new(NSNotFound as usize, 0)]
    };
}

fn click(view: &NSView) {
    let app = NSApplication::sharedApplication(MainThreadMarker::new().unwrap());
    let window = view.window().unwrap();
    let bounds = view.bounds();
    let at = view.convertPoint_toView(
        NSPoint::new(bounds.size.width / 2., bounds.size.height / 2.),
        None,
    );
    for kind in [NSEventType::LeftMouseDown, NSEventType::LeftMouseUp] {
        let event = NSEvent::mouseEventWithType_location_modifierFlags_timestamp_windowNumber_context_eventNumber_clickCount_pressure(
            kind, at, NSEventModifierFlags::empty(), 0., window.windowNumber(), None, 1, 1, 1.,
        ).unwrap();
        app.sendEvent(&event);
    }
}

fn visible_rows(chrome: &NSView) -> Vec<Retained<NSView>> {
    chrome
        .subviews()
        .iter()
        .flat_map(|view| view.subviews().to_vec())
        .filter_map(|view| view.downcast::<NSScrollView>().ok())
        .filter(|view| !view.isHiddenOrHasHiddenAncestor())
        .flat_map(|view| view.documentView().unwrap().subviews().to_vec())
        .collect()
}

async fn expect_row(cx: &mut AsyncApp, chrome: &NSView, kind: &str, url: &str) -> Retained<NSView> {
    let rows = wait_for(cx, "native suggestion rows", |_| {
        let rows = visible_rows(chrome);
        (!rows.is_empty()).then_some(rows)
    })
    .await;
    assert_eq!(rows.len(), 1);
    let labels: Vec<_> = rows[0]
        .subviews()
        .iter()
        .map(|view| {
            view.downcast::<NSTextField>()
                .unwrap()
                .stringValue()
                .to_string()
        })
        .collect();
    assert_eq!(labels, [kind, "Atlas field notes", url]);
    rows.into_iter().next().unwrap()
}

async fn capture(cx: &mut AsyncApp, window: &NSWindow, name: &str) {
    let Some(dir) = std::env::var_os("CLAST_SHELL_CAPTURE_DIR") else {
        return;
    };
    cx.background_executor()
        .timer(Duration::from_millis(400))
        .await;
    let path = PathBuf::from(dir).join(format!("{name}.png"));
    let status = std::process::Command::new("screencapture")
        .args(["-x", "-o", "-l", &window.windowNumber().to_string()])
        .arg(path)
        .status()
        .unwrap();
    assert!(status.success(), "screencapture {name}: {status}");
}

struct Env {
    window: WindowHandle<Root>,
    shell: Entity<Shell>,
    chrome: Retained<NSView>,
    native: Retained<NSWindow>,
}

impl Env {
    fn address_has_focus(&self, cx: &mut AsyncApp) -> bool {
        self.window
            .update(cx, |_, window, cx| {
                self.shell.read(cx).address_has_focus(window, cx)
            })
            .unwrap()
    }

    async fn focus_address(&self, cx: &mut AsyncApp) {
        use NSEventModifierFlags as Mods;
        key(&self.native, "l", 37, Mods::Command);
        self.wait_for_address(cx).await;
    }

    async fn wait_for_address(&self, cx: &mut AsyncApp) {
        wait_for(cx, "the address input to accept text", |cx| {
            if !self.address_has_focus(cx) {
                return None;
            }
            let responder = self.native.firstResponder()?;
            if !responder.respondsToSelector(sel!(selectedRange)) {
                return None;
            }
            // SAFETY: The address's NSTextInputClient implements selectedRange.
            let selection: NSRange = unsafe { msg_send![&responder, selectedRange] };
            let text = cx.read_entity(&self.shell, |shell, cx| shell.address_text(cx));
            (selection == NSRange::new(0, text.encode_utf16().count())).then_some(())
        })
        .await;
    }

    fn type_address(&self, cx: &mut AsyncApp, text: &str) {
        type_text(&self.native, text);
        assert_eq!(
            cx.read_entity(&self.shell, |shell, cx| shell.address_text(cx))
                .as_ref(),
            text
        );
    }

    async fn wait_for_page(&self, cx: &mut AsyncApp, url: &str, title: &str) {
        wait_for(cx, title, |cx| {
            cx.read_entity(&self.shell, |shell, _| {
                shell
                    .frame()
                    .active()
                    .filter(|tab| tab.url == url && tab.title == title && !tab.loading)
                    .map(|_| ())
            })
        })
        .await;
    }
}

async fn check(
    cx: &mut AsyncApp,
    env: Env,
    runtime: &tokio::runtime::Runtime,
    endpoint: Endpoint,
    base: &str,
) {
    use NSEventModifierFlags as Mods;
    let window = &env.native;
    let enter = |window| key(window, "\r", 36, Mods::empty());
    let atlas = format!("{base}/atlas");
    let home = format!("{base}/guide");
    env.wait_for_address(cx).await;
    env.type_address(cx, &atlas);
    enter(window);
    env.wait_for_page(cx, &atlas, "Atlas field notes").await;
    // Wait for the person's visit to commit before replacing the page.
    for _ in 0..400 {
        let endpoint = endpoint.clone();
        let url = atlas.clone();
        if runtime
            .spawn(async move {
                let mut owner = endpoint.journal().await.unwrap();
                owner
                    .history(Some("atlas"), None)
                    .await
                    .unwrap()
                    .iter()
                    .any(|visit| visit.url == url && visit.agent.is_none())
            })
            .await
            .unwrap()
        {
            break;
        }
        cx.background_executor()
            .timer(Duration::from_millis(25))
            .await;
    }
    env.focus_address(cx).await;
    env.type_address(cx, &home);
    enter(window);
    env.wait_for_page(cx, &home, "Local travel guide").await;
    env.focus_address(cx).await;
    // SAFETY: These are AppKit's process-lifetime appearance names.
    let (light, dark) = unsafe { (NSAppearanceNameAqua, NSAppearanceNameDarkAqua) };
    window.setAppearance(NSAppearance::appearanceNamed(light).as_deref());
    env.type_address(cx, "atlas");
    let row = expect_row(cx, &env.chrome, "History", &atlas).await;
    assert!(env.address_has_focus(cx));
    assert!(env.chrome.subviews().iter().any(|view| {
        !view.isHidden()
            && view
                .subviews()
                .iter()
                .any(|child| child.downcast_ref::<WKWebView>().is_some() && !child.isHidden())
    }));
    // SAFETY: The harness and AppKit are on the main thread.
    let parent = unsafe { env.chrome.superview() };
    let at = row.convertPoint_toView(NSPoint::new(20., 20.), parent.as_deref());
    assert_eq!(env.chrome.hitTest(at).as_deref(), Some(&*row));
    // The chrome and the list stay dark in either system appearance.
    capture(cx, window, "suggestions-light-system").await;
    window.setAppearance(NSAppearance::appearanceNamed(dark).as_deref());
    capture(cx, window, "suggestions").await;

    key(window, "\u{1b}", 53, Mods::empty());
    wait_for(cx, "Escape to hide the list", |_| {
        visible_rows(&env.chrome).is_empty().then_some(())
    })
    .await;
    assert_eq!(
        cx.read_entity(&env.shell, |shell, cx| shell.address_text(cx))
            .as_ref(),
        "atlas"
    );
    env.focus_address(cx).await;
    env.type_address(cx, "atlas");
    expect_row(cx, &env.chrome, "History", &atlas).await;
    key(window, "l", 37, Mods::Command | Mods::Shift);
    wait_for(cx, "blur to hide the list", |cx| {
        (!env.address_has_focus(cx) && visible_rows(&env.chrome).is_empty()).then_some(())
    })
    .await;
    env.focus_address(cx).await;
    env.type_address(cx, "atlas");
    expect_row(cx, &env.chrome, "History", &atlas).await;
    key(window, "\u{f701}", 125, Mods::empty());
    capture(cx, window, "suggestions-selected").await;
    enter(window);
    env.wait_for_page(cx, &atlas, "Atlas field notes").await;
    assert!(visible_rows(&env.chrome).is_empty());
    assert!(!env.address_has_focus(cx));

    let before = cx.read_entity(&env.shell, |shell, _| {
        shell.frame().active().unwrap().tab.clone()
    });
    key(window, "t", 17, Mods::Command);
    wait_for(cx, "a fresh blank tab with address focus", |cx| {
        let blank = cx.read_entity(&env.shell, |shell, _| shell.frame().shows_new_tab());
        (blank && env.address_has_focus(cx)).then_some(())
    })
    .await;
    env.wait_for_address(cx).await;
    env.type_address(cx, "atlas");
    let row = expect_row(cx, &env.chrome, "Tab", &atlas).await;
    capture(cx, window, "suggestions-new-tab").await;
    click(&row);
    wait_for(cx, "the suggested tab to become active", |cx| {
        cx.read_entity(&env.shell, |shell, _| {
            shell
                .frame()
                .active()
                .filter(|tab| tab.tab == before)
                .map(|_| ())
        })
    })
    .await;
    assert!(visible_rows(&env.chrome).is_empty());
    assert!(!env.address_has_focus(cx));
    println!("ok native_address_suggestions_support_keyboard_and_mouse");
}

pub(crate) fn run() {
    let runtime = tokio::runtime::Runtime::new().unwrap();
    let base = runtime.block_on(serve());
    let settings = format!(
        "[search]\nsuggest = \"off\"\nengine = \"{base}/search?q=%s\"\n[newtab]\nscan_ports = \"off\"\n"
    );
    let (daemon, endpoint) = runtime.block_on(crate::daemon::start_with_settings(Some(&settings)));
    gpui_platform::application()
        .with_assets(clast_browser_shell::ShellAssets)
        .run(move |cx| {
            let window = open_shell(cx, runtime.handle(), Ok(endpoint.clone()), false);
            let (shell, chrome) = window
                .update(cx, |root, window, _| {
                    let RawWindowHandle::AppKit(handle) =
                        HasWindowHandle::window_handle(window).unwrap().as_raw()
                    else {
                        panic!("native harness needs an AppKit window")
                    };
                    // SAFETY: GPUI owns the live view and this harness retains it on the main thread.
                    let chrome = unsafe { handle.ns_view.cast::<NSView>().as_ref() }.retain();
                    (root.view().clone().downcast().ok().unwrap(), chrome)
                })
                .unwrap();
            let native = chrome.window().unwrap();
            let env = Env {
                window,
                shell,
                chrome,
                native,
            };
            cx.spawn(async move |cx| {
                let result = {
                    let mut test = std::pin::pin!(check(cx, env, &runtime, endpoint, &base));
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
