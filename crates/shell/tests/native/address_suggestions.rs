//! The address suggestion list over a real WebKit page and on a new tab.

use std::cell::Cell;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::path::PathBuf;
use std::rc::Rc;
use std::time::Duration;

use clast_browser_sdk::settings::Key;
use clast_browser_sdk::{Client, Endpoint, Tab};
use clast_browser_shell::search_engines;
use clast_browser_shell::settings::Section;
use clast_browser_shell::settings_search::Target;
use clast_browser_shell::{Shell, open_shell};
use gpui::{AppContext as _, AsyncApp, Entity, WindowHandle};
use gpui_component::Root;
use objc2::{
    MainThreadMarker, Message as _, msg_send, rc::Retained, runtime::NSObjectProtocol as _, sel,
};
use objc2_app_kit::{
    NSAccessibility as _, NSAccessibilityButtonRole, NSAccessibilityListRole, NSAppearance,
    NSAppearanceCustomization as _, NSAppearanceNameAqua, NSAppearanceNameDarkAqua, NSApplication,
    NSButton, NSColor, NSEvent, NSEventModifierFlags, NSEventType, NSFloatingWindowLevel,
    NSScrollView, NSTextField, NSTrackingAreaOptions, NSView, NSWindow, NSWindowOcclusionState,
};
use objc2_foundation::{NSNotFound, NSPoint, NSRange, NSString};
use objc2_web_kit::WKWebView;
use raw_window_handle::{HasWindowHandle, RawWindowHandle};
use tokio::io::{AsyncBufReadExt as _, AsyncWriteExt as _, BufReader};
use tokio::net::TcpListener;

async fn serve() -> String {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let origin = base.clone();
    tokio::spawn(async move {
        while let Ok((mut client, _)) = listener.accept().await {
            let origin = origin.clone();
            tokio::spawn(async move {
                let mut request = BufReader::new(&mut client);
                let mut line = String::new();
                request.read_line(&mut line).await.unwrap();
                let path = line.split_whitespace().nth(1);
                let title = match path {
                    Some("/atlas") => "Atlas field notes",
                    Some("/find?q=quiet%20trails") => "Guide results",
                    _ => "Local travel guide",
                };
                let body = if path == Some("/opensearch.xml") {
                    format!(
                        "<OpenSearchDescription xmlns='http://a9.com/-/spec/opensearch/1.1/'><ShortName>Trail guide</ShortName><Url type='text/html' template='{origin}/find?q={{searchTerms}}'/></OpenSearchDescription>"
                    )
                } else {
                    format!(
                        "<!doctype html><title>{title}</title><link rel='search' type='application/opensearchdescription+xml' href='/opensearch.xml'><main style='font:20px system-ui;padding:72px 28px;color:#23334c'><h1>{title}</h1><p>A page from the local guide.</p></main>"
                    )
                };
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
    wait_until(cx, label, |cx| check(cx).ok_or_else(String::new)).await
}

/// [`wait_for`] with a reason for each miss; a timeout names the last one.
async fn wait_until<T>(
    cx: &mut AsyncApp,
    label: &str,
    mut check: impl FnMut(&mut AsyncApp) -> Result<T, String>,
) -> T {
    let mut missing = String::new();
    for _ in 0..400 {
        match check(cx) {
            Ok(value) => return value,
            Err(why) => missing = why,
        }
        cx.background_executor()
            .timer(Duration::from_millis(25))
            .await;
    }
    if missing.is_empty() {
        panic!("timed out waiting for {label}");
    }
    panic!("timed out waiting for {label}: {missing}");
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
    let bounds = view.bounds();
    click_at(view, bounds.size.width / 2., bounds.size.height / 2.);
}

fn click_at(view: &NSView, x: f64, y: f64) {
    let app = NSApplication::sharedApplication(MainThreadMarker::new().unwrap());
    let window = view.window().unwrap();
    let at = view.convertPoint_toView(NSPoint::new(x, y), None);
    for kind in [NSEventType::LeftMouseDown, NSEventType::LeftMouseUp] {
        let event = NSEvent::mouseEventWithType_location_modifierFlags_timestamp_windowNumber_context_eventNumber_clickCount_pressure(
            kind, at, NSEventModifierFlags::empty(), 0., window.windowNumber(), None, 1, 1, 1.,
        ).unwrap();
        app.sendEvent(&event);
    }
}

fn hover(row: &NSView, entered: bool) {
    let kind = if entered {
        NSEventType::MouseEntered
    } else {
        NSEventType::MouseExited
    };
    let window = row.window().unwrap();
    let point = row.convertPoint_toView(NSPoint::new(20., 20.), None);
    // SAFETY: This synthetic tracking event carries no user data.
    let event = unsafe {
        NSEvent::enterExitEventWithType_location_modifierFlags_timestamp_windowNumber_context_eventNumber_trackingNumber_userData(
            kind, point, NSEventModifierFlags::empty(), 0., window.windowNumber(), None, 0, 0,
            std::ptr::null_mut(),
        )
    }.unwrap();
    if entered {
        row.mouseEntered(&event);
    } else {
        row.mouseExited(&event);
    }
}

fn row_fill(row: &NSView) -> Retained<NSColor> {
    // SAFETY: All suggestion rows have a backing CALayer with a CGColor fill.
    unsafe {
        let layer: &objc2::runtime::AnyObject = msg_send![row, layer];
        let color = std::ptr::NonNull::new(msg_send![layer, backgroundColor]).unwrap();
        NSColor::colorWithCGColor(color.as_ref()).unwrap()
    }
}

fn suggestion_children(chrome: &NSView) -> Vec<Retained<NSView>> {
    chrome
        .subviews()
        .iter()
        .flat_map(|view| view.subviews().to_vec())
        .filter_map(|view| view.downcast::<NSScrollView>().ok())
        .filter(|view| !view.isHiddenOrHasHiddenAncestor())
        .flat_map(|view| view.documentView().unwrap().subviews().to_vec())
        .collect()
}

fn visible_rows(chrome: &NSView) -> Vec<Retained<NSView>> {
    suggestion_children(chrome)
        .into_iter()
        .filter(|view| view.downcast_ref::<NSButton>().is_none())
        .collect()
}

async fn navigate(
    runtime: &tokio::runtime::Runtime,
    mut agent: Client,
    tab: &Tab,
    url: &str,
) -> Client {
    let (tab, url) = (tab.clone(), url.to_owned());
    runtime
        .spawn(async move {
            agent.navigate(&tab, &url).await.unwrap();
            agent
        })
        .await
        .unwrap()
}

/// The labels of each visible row: kind, title and URL.
fn row_labels(chrome: &NSView) -> Vec<Vec<String>> {
    visible_rows(chrome)
        .iter()
        .map(|row| {
            row.subviews()
                .iter()
                .map(|view| {
                    view.downcast::<NSTextField>()
                        .unwrap()
                        .stringValue()
                        .to_string()
                })
                .collect()
        })
        .collect()
}

/// The kind label of the only visible row, if there is exactly one.
fn only_row_kind(chrome: &NSView) -> Option<String> {
    match row_labels(chrome).as_slice() {
        [labels] => labels.first().cloned(),
        _ => None,
    }
}

async fn expect_row(cx: &mut AsyncApp, chrome: &NSView, kind: &str, url: &str) -> Retained<NSView> {
    // The row shows the URL as its title until the page's title arrives.
    let expected = [[kind, "Atlas field notes", url].map(str::to_owned).to_vec()];
    let mut labels = Vec::new();
    for _ in 0..400 {
        labels = row_labels(chrome);
        if labels == expected {
            break;
        }
        cx.background_executor()
            .timer(Duration::from_millis(25))
            .await;
    }
    assert_eq!(labels, expected);
    let rows = visible_rows(chrome);
    let row = &rows[0];
    assert!(
        row.subviews()
            .iter()
            .all(|view| !view.isAccessibilityElement())
    );
    // SAFETY: The row has a live AppKit parent on the main thread and the roles are static.
    let (list, list_role, button_role) = unsafe {
        (
            row.superview().unwrap(),
            NSAccessibilityListRole,
            NSAccessibilityButtonRole,
        )
    };
    assert!(list.isAccessibilityElement());
    assert_eq!(list.accessibilityRole().as_deref(), Some(list_role));
    assert_eq!(
        list.accessibilityLabel().unwrap().to_string(),
        "Suggestions"
    );
    let children = list.accessibilityChildren().unwrap();
    assert_eq!(children.len(), 1);
    assert_eq!(
        children.objectAtIndex(0).downcast::<NSView>().unwrap(),
        *row
    );
    assert!(row.isAccessibilityElement());
    assert_eq!(row.accessibilityRole().as_deref(), Some(button_role));
    assert_eq!(
        row.accessibilityLabel().unwrap().to_string(),
        format!("{kind}, Atlas field notes, {url}")
    );
    assert!(!row.isAccessibilitySelected());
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
        wait_until(cx, "the address input to accept text", |cx| {
            if !self.address_has_focus(cx) {
                return Err("the address bar has no focus".into());
            }
            let responder = self
                .native
                .firstResponder()
                .ok_or_else(|| "the window has no first responder".to_string())?;
            if !responder.respondsToSelector(sel!(selectedRange)) {
                return Err(format!(
                    "the first responder {} takes no text",
                    responder.class().name().to_string_lossy()
                ));
            }
            // SAFETY: The address's NSTextInputClient implements selectedRange.
            let selection: NSRange = unsafe { msg_send![&responder, selectedRange] };
            let text = cx.read_entity(&self.shell, |shell, cx| shell.address_text(cx));
            let all = NSRange::new(0, text.encode_utf16().count());
            if selection == all {
                Ok(())
            } else {
                Err(format!(
                    "the selection is {selection:?}, not all of {text:?}"
                ))
            }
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

    fn type_settings(&self, cx: &mut AsyncApp, text: &str) {
        let y = if self.chrome.isFlipped() {
            22.
        } else {
            self.chrome.bounds().size.height - 22.
        };
        let draw = |cx: &mut AsyncApp| {
            cx.update_window(*self.window, |_, window, cx| window.draw(cx).clear(cx))
                .unwrap();
        };
        // A click only finds the field once Settings has been drawn.
        draw(cx);
        click_at(&self.chrome, self.chrome.bounds().size.width - 130., y);
        // The newly focused field installs its input handler when it draws.
        draw(cx);
        type_text(&self.native, text);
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
    socket: PathBuf,
    base: &str,
) {
    use NSEventModifierFlags as Mods;
    let window = &env.native;
    let enter = |window| key(window, "\r", 36, Mods::empty());
    let atlas = format!("{base}/atlas");
    let home = format!("{base}/guide");
    env.wait_for_address(cx).await;
    assert!(cx.read_entity(&env.shell, |shell, _| shell.home_visible()
        && shell.frame().tabs().is_empty()));
    wait_for(cx, "Home to discover the fixture", |cx| {
        cx.read_entity(&env.shell, |shell, _| {
            matches!(shell.frame().dev_servers(), clast_browser_shell::DevServers::Available(groups)
                if groups.iter().flat_map(|group| &group.servers).any(|server| server.url == base && server.up))
                .then_some(())
        })
    }).await;
    capture(cx, window, "home-first-launch").await;
    // An empty selection can match before the first input handler is
    // installed. Finish drawing Home before sending the first URL.
    cx.update_window(*env.window, |_, window, cx| window.draw(cx).clear(cx))
        .unwrap();
    // The list opens before any page does, and must still open over the
    // page that comes later: the hit test below needs that.
    env.type_address(cx, "frames");
    wait_for(cx, "a setting in the list over Home", |_| {
        (!visible_rows(&env.chrome).is_empty()).then_some(())
    })
    .await;
    env.focus_address(cx).await;
    env.type_address(cx, &atlas);
    enter(window);
    env.wait_for_page(cx, &atlas, "Atlas field notes").await;
    assert!(
        !env.address_has_focus(cx),
        "Home kept the destination's keyboard focus"
    );
    wait_for(cx, "WebKit to receive focus after Return", |_| {
        let responder = window.firstResponder()?.downcast::<NSView>().ok()?;
        env.chrome.subviews().iter().find_map(|slot| {
            (!slot.isHidden()
                && slot.subviews().iter().any(|page| {
                    page.downcast_ref::<WKWebView>().is_some()
                        && !page.isHidden()
                        && responder.isDescendantOf(&page)
                }))
            .then_some(())
        })
    })
    .await;
    // Wait for the person's visit to commit before replacing the page.
    let mut committed = false;
    for _ in 0..400 {
        let endpoint = endpoint.clone();
        let url = atlas.clone();
        committed = runtime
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
            .unwrap();
        if committed {
            break;
        }
        cx.background_executor()
            .timer(Duration::from_millis(25))
            .await;
    }
    assert!(
        committed,
        "timed out waiting for the person's Atlas visit to commit"
    );
    env.focus_address(cx).await;
    env.type_address(cx, &home);
    enter(window);
    env.wait_for_page(cx, &home, "Local travel guide").await;
    env.focus_address(cx).await;
    env.type_address(cx, "no-matching-suggestion-4921");
    assert!(visible_rows(&env.chrome).is_empty());
    let escaped = Rc::new(Cell::new(false));
    let observer = cx.update(|cx| {
        let escaped = escaped.clone();
        cx.observe_keystrokes(move |event, _, _| {
            if event.keystroke.key == "escape" {
                escaped.set(true);
            }
        })
    });
    key(window, "\u{1b}", 53, Mods::empty());
    assert!(
        escaped.get(),
        "Escape should propagate with no suggestion rows"
    );
    drop(observer);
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
    let row = expect_row(cx, &env.chrome, "History", &atlas).await;
    assert!(
        row.trackingAreas()
            .iter()
            .any(|area| area.options().contains(
                NSTrackingAreaOptions::MouseEnteredAndExited | NSTrackingAreaOptions::InVisibleRect
            ))
    );
    let resting = row_fill(&row);
    hover(&row, true);
    let hovered = row_fill(&row);
    assert!(hovered.redComponent() > resting.redComponent());
    assert!(!row.isAccessibilitySelected());
    capture(cx, window, "suggestions-hovered").await;
    hover(&row, false);
    assert_eq!(row_fill(&row), resting);
    hover(&row, true);
    key(window, "\u{f701}", 125, Mods::empty());
    wait_for(cx, "the keyboard-selected accessibility row", |_| {
        row.isAccessibilitySelected().then_some(())
    })
    .await;
    // SAFETY: AppKit owns the row's live list on the main thread.
    let list = unsafe { row.superview().unwrap() };
    let selection = list.accessibilitySelectedChildren().unwrap();
    assert_eq!(selection.len(), 1);
    assert_eq!(
        selection.objectAtIndex(0).downcast::<NSView>().unwrap(),
        row
    );
    let selected = row_fill(&row);
    assert!(selected.redComponent() > hovered.redComponent());
    hover(&row, false);
    assert_eq!(row_fill(&row), selected);
    hover(&row, true);
    assert_eq!(row_fill(&row), selected);
    capture(cx, window, "suggestions-selected").await;
    enter(window);
    env.wait_for_page(cx, &atlas, "Atlas field notes").await;
    assert!(visible_rows(&env.chrome).is_empty());
    assert!(!env.address_has_focus(cx));

    let before = cx.read_entity(&env.shell, |shell, _| {
        shell.frame().active().unwrap().tab.clone()
    });
    key(window, "t", 17, Mods::Command);
    key(window, "t", 17, Mods::Command);
    wait_for(cx, "Home with address focus and no placeholder", |cx| {
        let visible = cx.read_entity(&env.shell, |shell, _| {
            shell.home_visible() && shell.frame().tabs().len() == 1
        });
        (visible && env.address_has_focus(cx)).then_some(())
    })
    .await;
    env.wait_for_address(cx).await;
    let token = cx.read_entity(&env.shell, |shell, _| {
        shell.workspace_token().unwrap().to_owned()
    });
    let mut agent = {
        let socket = socket.clone();
        runtime
            .spawn(async move { Client::connect(&socket, &token).await.unwrap() })
            .await
            .unwrap()
    };
    // An edit with no rows still follows the tabs: a background tab that
    // starts to match appears, and goes again when it stops matching.
    let harbor = format!("{base}/harbor");
    env.type_address(cx, "harbor");
    cx.background_executor()
        .timer(Duration::from_millis(500))
        .await;
    assert!(visible_rows(&env.chrome).is_empty());
    agent = navigate(runtime, agent, &before, &harbor).await;
    wait_for(cx, "a Tab row for the newly matching tab", |_| {
        (only_row_kind(&env.chrome).as_deref() == Some("Tab")).then_some(())
    })
    .await;
    agent = navigate(runtime, agent, &before, &atlas).await;
    wait_for(cx, "the row to go with the tab", |_| {
        visible_rows(&env.chrome).is_empty().then_some(())
    })
    .await;
    key(window, "a", 0, Mods::Command);
    env.type_address(cx, "atlas");
    expect_row(cx, &env.chrome, "Tab", &atlas).await;
    capture(cx, window, "suggestions-new-tab").await;
    drop(agent);
    let row = expect_row(cx, &env.chrome, "Tab", &atlas).await;
    click(&row);
    wait_for(cx, "the suggested tab to become active", |cx| {
        cx.read_entity(&env.shell, |shell, _| {
            shell
                .frame()
                .active()
                .filter(|tab| tab.tab == before && !shell.home_visible())
                .map(|_| ())
        })
    })
    .await;
    assert!(visible_rows(&env.chrome).is_empty());
    assert!(!env.address_has_focus(cx));
    env.focus_address(cx).await;
    env.type_address(cx, &home);
    enter(window);
    env.wait_for_page(cx, &home, "Local travel guide").await;
    env.focus_address(cx).await;
    env.type_address(cx, "atlas");
    let row = expect_row(cx, &env.chrome, "History", &atlas).await;
    assert!(row.accessibilityPerformPress());
    env.wait_for_page(cx, &atlas, "Atlas field notes").await;
    assert!(visible_rows(&env.chrome).is_empty());
    assert!(!env.address_has_focus(cx));
    key(window, "t", 17, Mods::Command);
    env.wait_for_address(cx).await;
    env.type_address(cx, &home);
    enter(window);
    env.wait_for_page(cx, &home, "Local travel guide").await;
    let active = cx.read_entity(&env.shell, |shell, _| {
        assert_eq!(shell.frame().tabs().len(), 2);
        shell.frame().active().unwrap().tab.clone()
    });
    for _ in 0..2 {
        key(window, "t", 17, Mods::Command);
        env.wait_for_address(cx).await;
    }
    capture(cx, window, "home-two-tabs").await;
    key(window, "\u{1b}", 53, Mods::empty());
    wait_for(cx, "Escape to return to the second tab", |cx| {
        cx.read_entity(&env.shell, |shell, _| {
            (shell.frame().tabs().len() == 2 && shell.own_page()?.tab == active).then_some(())
        })
    })
    .await;
    for remaining in [1, 0] {
        key(window, "w", 13, Mods::Command);
        wait_for(cx, "Close Tab to remove one tab", |cx| {
            cx.read_entity(&env.shell, |shell, _| {
                (shell.frame().tabs().len() == remaining).then_some(())
            })
        })
        .await;
    }
    env.wait_for_address(cx).await;
    assert!(cx.read_entity(&env.shell, |shell, _| shell.home_visible()));
    env.type_address(cx, "127.0.0");
    key(window, "\u{f701}", 125, Mods::empty());
    enter(window);
    env.wait_for_page(cx, &format!("{base}/"), "Local travel guide")
        .await;
    assert_eq!(
        cx.read_entity(&env.shell, |shell, _| shell.frame().tabs().len()),
        1
    );

    env.focus_address(cx).await;
    env.type_address(cx, "show the cursor");
    let toggle = |label: &str| {
        suggestion_children(&env.chrome)
            .into_iter()
            .find_map(|view| {
                let button = view.downcast::<NSButton>().ok()?;
                (button.title().to_string() == label).then_some(button)
            })
    };
    let on = wait_for(cx, "the suggestion's On button", |_| toggle("On")).await;
    assert!(on.isAccessibilityElement());
    // SAFETY: The live button's target handles its action on the main thread.
    unsafe { on.performClick(None) };
    wait_for(cx, "the suggestion to show Off", |_| toggle("Off")).await;
    assert!(!cx.read_entity(&env.shell, |shell, _| shell.settings_are_open()));

    // The service reads this one at start, so it has no button here.
    env.focus_address(cx).await;
    env.type_address(cx, "record full urls");
    wait_for(cx, "the restart setting without a button", |_| {
        (row_labels(&env.chrome).first()?.get(1)? == "Record full URLs").then_some(())
    })
    .await;
    assert!(toggle("On").is_none() && toggle("Off").is_none());

    env.focus_address(cx).await;
    env.type_address(cx, "frames");
    let frames = wait_for(cx, "frames as the first suggestion", |_| {
        let rows = visible_rows(&env.chrome);
        let row = rows.first()?;
        (row_labels(&env.chrome).first()?.get(1)? == "Frames a second for a watched tab")
            .then(|| row.clone())
    })
    .await;
    assert!(!frames.isAccessibilitySelected());
    capture(cx, window, "suggestions-settings").await;
    key(window, "\u{f701}", 125, Mods::empty());
    enter(window);
    wait_for(cx, "the watched-tab frame rate to be marked", |cx| {
        (cx.read_entity(&env.shell, |shell, _| shell.marked_setting())
            == Some((Section::Agents, Target::Key(Key::WatchFps))))
        .then_some(())
    })
    .await;
    capture(cx, window, "settings-highlighted-row").await;

    env.type_settings(cx, "tint");
    capture(cx, window, "settings-search-field").await;
    enter(window);
    wait_for(cx, "the Settings search to jump to Tint", |cx| {
        (cx.read_entity(&env.shell, |shell, _| shell.marked_setting())
            == Some((Section::AgentCursor, Target::Tint)))
        .then_some(())
    })
    .await;

    env.type_settings(cx, "address bar prefixes");
    enter(window);
    wait_for(
        cx,
        "the prefix list to be marked in Settings → Search",
        |cx| {
            (cx.read_entity(&env.shell, |shell, _| shell.marked_setting())
                == Some((Section::Search, Target::Prefixes)))
            .then_some(())
        },
    )
    .await;
    capture(cx, window, "settings-address-prefixes").await;

    let foot = if env.chrome.isFlipped() {
        env.chrome.bounds().size.height - 18.
    } else {
        18.
    };
    click_at(&env.chrome, 100., foot);
    wait_for(cx, "Back to tabs", |cx| {
        (!cx.read_entity(&env.shell, |shell, _| shell.settings_are_open())).then_some(())
    })
    .await;
    env.focus_address(cx).await;
    env.type_address(cx, "ch");
    wait_for(cx, "chrome: as the first suggestion", |_| {
        (row_labels(&env.chrome).first()?.get(1)? == "chrome:").then_some(())
    })
    .await;
    key(window, "\t", 48, Mods::empty());
    wait_for(
        cx,
        "Tab to accept the prefix into the address field",
        |cx| {
            (env.address_has_focus(cx)
                && cx.read_entity(&env.shell, |shell, cx| shell.address_text(cx).is_empty()))
            .then_some(())
        },
    )
    .await;
    capture(cx, window, "address-prefix-chip").await;
    key(window, "\u{7f}", 51, Mods::empty());

    env.type_address(cx, &format!("wk: {atlas}"));
    enter(window);
    env.wait_for_page(cx, &atlas, "Atlas field notes").await;
    assert_eq!(
        cx.read_entity(&env.shell, |shell, _| shell.frame().tabs().len()),
        2
    );

    env.focus_address(cx).await;
    env.type_address(cx, "settings: cursor");
    wait_for(cx, "only settings rows, without the mixed-list cap", |_| {
        let rows = row_labels(&env.chrome);
        (rows.len() > 3 && rows.iter().all(|row| row[0] == "Settings")).then_some(())
    })
    .await;
    assert!(
        visible_rows(&env.chrome)
            .iter()
            .all(|row| !row.isAccessibilitySelected())
    );
    enter(window);
    wait_for(
        cx,
        "unselected Return to open the best settings match",
        |cx| {
            (cx.read_entity(&env.shell, |shell, _| shell.marked_setting())
                == Some((Section::Agents, Target::Key(Key::CursorRefActions))))
            .then_some(())
        },
    )
    .await;

    // The pages above link to a description of the site's search.
    let state = socket.parent().unwrap();
    let guide = format!("{base}/find?q=%s");
    wait_for(cx, "the site's search to be listed, not enabled", |_| {
        let engines = search_engines::load(state).unwrap();
        let found = engines.iter().find(|e| e.fields.url == guide)?;
        assert_eq!(found.fields.name, "Trail guide");
        assert!(matches!(found.state, search_engines::State::Found(_)));
        assert_eq!(engines.len(), 1, "one site is listed once");
        Some(())
    })
    .await;
    env.type_settings(cx, "search engines");
    enter(window);
    wait_for(cx, "the engine list to be marked", |cx| {
        (cx.read_entity(&env.shell, |shell, _| shell.marked_setting())
            == Some((Section::Search, Target::Engines)))
        .then_some(())
    })
    .await;
    capture(cx, window, "settings-search-engines").await;
    search_engines::enable(state, &guide).unwrap();
    let fields = search_engines::Fields {
        name: "Trail guide".into(),
        url: guide.clone(),
        keyword: "guide".into(),
        suggest: String::new(),
    };
    search_engines::save(state, Some(&guide), &fields).unwrap();
    click_at(&env.chrome, 100., foot);
    wait_for(cx, "Back to tabs after the engine list", |cx| {
        (!cx.read_entity(&env.shell, |shell, _| shell.settings_are_open())).then_some(())
    })
    .await;
    env.focus_address(cx).await;
    env.type_address(cx, "gui");
    wait_for(cx, "the keyword as the first suggestion", |_| {
        (row_labels(&env.chrome).first()?.get(1)? == "guide").then_some(())
    })
    .await;
    capture(cx, window, "search-keyword-offer").await;
    key(window, "\t", 48, Mods::empty());
    wait_for(cx, "Tab to accept the keyword", |cx| {
        cx.read_entity(&env.shell, |shell, cx| shell.address_text(cx).is_empty())
            .then_some(())
    })
    .await;
    env.type_address(cx, "quiet trails");
    capture(cx, window, "search-keyword-chip").await;
    enter(window);
    let results = format!("{base}/find?q=quiet%20trails");
    env.wait_for_page(cx, &results, "Guide results").await;
    println!("ok native_address_suggestions_support_keyboard_and_mouse");
}

pub(crate) fn run() {
    let runtime = tokio::runtime::Runtime::new().unwrap();
    let base = runtime.block_on(serve());
    let (_, port) = base.rsplit_once(':').unwrap();
    let settings = format!(
        "[search]\nsuggest = \"off\"\nengine = \"{base}/search?q=%s\"\n[newtab]\nport_range = \"{port}-{port}\"\n"
    );
    let (daemon, endpoint) = runtime.block_on(crate::daemon::start_with_settings(Some(&settings)));
    let socket = daemon.1.path().join("browser.sock");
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
            // The active app can raise its windows at any time, so stay above
            // normal ones.
            native.setLevel(NSFloatingWindowLevel);
            native.orderFrontRegardless();
            // An occluded GPUI window does not draw, and takes no text until
            // it has. While another app is full screen this one is on a Space
            // nobody sees, so draw its frames here.
            let occluded = native.clone();
            cx.spawn(async move |cx| {
                loop {
                    cx.background_executor()
                        .timer(Duration::from_millis(25))
                        .await;
                    if !occluded
                        .occlusionState()
                        .contains(NSWindowOcclusionState::Visible)
                    {
                        // Not `window.update`, which holds the root view
                        // that drawing renders.
                        let _ = cx.update_window(*window, |_, window, cx| {
                            window.draw(cx).clear(cx);
                        });
                    }
                }
            })
            .detach();
            let env = Env {
                window,
                shell,
                chrome,
                native,
            };
            cx.spawn(async move |cx| {
                let result = {
                    let mut test =
                        std::pin::pin!(check(cx, env, &runtime, endpoint, socket, &base));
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
