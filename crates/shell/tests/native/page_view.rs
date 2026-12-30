use std::panic::{AssertUnwindSafe, catch_unwind};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

use block2::RcBlock;
use clast_browser_import::{Browser, KeySource, logins};
use clast_browser_sdk::{
    Area, Client, ErrorCode, Event, Gesture, NoteStatus, Origin, Snapshot, Tab, Unit,
};
use clast_browser_shell::logins::{ImportPlan, Login, Site};
use clast_browser_shell::{LoginStore, PickerState, Shell, open_shell};
use clast_browser_view::AgentCursorState;
use gpui::{
    AppContext as _, AsyncApp, Entity, MouseButton, MouseDownEvent, MouseMoveEvent, MouseUpEvent,
    OwnedMenuItem, PlatformInput, Window, WindowHandle, point, px,
};
use gpui_component::Root;
#[path = "../support/first_tab.rs"]
mod first_tab;
use objc2::{
    MainThreadMarker, msg_send,
    rc::Retained,
    runtime::{AnyClass, AnyObject, NSObject, NSObjectProtocol as _, ProtocolObject},
    sel,
};
use objc2_app_kit::{
    NSApplication, NSControlStateValueOff, NSControlStateValueOn, NSEvent, NSEventModifierFlags,
    NSEventType, NSFloatingWindowLevel, NSImage, NSMenu, NSMenuItem, NSPasteboard,
    NSPasteboardItem, NSPasteboardTypeString, NSPasteboardWriting, NSScreen, NSView, NSWindow,
};
use objc2_foundation::{NSArray, NSError, NSPoint, NSRange, NSRect, NSSize, NSString};
use objc2_web_kit::{WKSnapshotConfiguration, WKWebView};
use raw_window_handle::{HasWindowHandle, RawWindowHandle};
use tokio::io::{AsyncBufReadExt as _, AsyncWriteExt as _, BufReader};
use tokio::net::TcpListener;
use tokio::sync::{Notify, oneshot};

type ShellWindow = WindowHandle<Root>;

#[path = "buttons.rs"]
mod buttons;
#[path = "../support/history_button.rs"]
mod history_button;
#[path = "menu_keys.rs"]
mod menu_keys;
#[path = "recording_clip.rs"]
mod recording_clip;
#[path = "traffic_evidence.rs"]
mod traffic_evidence;
#[path = "watched_notes.rs"]
mod watched_notes;
use menu_keys::type_into_next_menu;

// Chrome geometry in points from the window's top-left corner, with the
// sidebar expanded: a 44-point header beside a 200-point sidebar.
const SIDEBAR_WIDTH: f64 = 200.;
const PAGE_INSET: f64 = 8.;
const TOOLBAR_Y: f64 = 22.;
// 28-point buttons, 4 points apart, after the sidebar button at x = 210.
const BACK: (f64, f64) = (256., TOOLBAR_Y);
const FORWARD: (f64, f64) = (288., TOOLBAR_Y);
const RELOAD: (f64, f64) = (320., TOOLBAR_Y);
// The icon actions at the header's trailing edge, before its 12-point
// padding: activity, control, picker, notes.
const PICK_FROM_RIGHT: f64 = 58.;
const NOTES_FROM_RIGHT: f64 = 26.;
const CONTROL_FROM_RIGHT: f64 = 90.;
const ACTIVITY_FROM_RIGHT: f64 = 122.;
// Inside the Notes panel's first card, from the window's trailing edge and
// top: below the panel header and the active tab's title, clear of the
// card's buttons.
const NOTE_CARD: (f64, f64) = (80., 150.);
// The fill bar's More… button, from the window's trailing edge.
const FILL_MORE: (f64, f64) = (32., 56.);
// On a tab without notes: the Other tabs header below the empty-panel
// hint, and its first card once expanded.
const OTHER_TABS_Y: f64 = 170.;
const OTHER_TABS_CARD_Y: f64 = 220.;

/// The vertical center of the sidebar's tab row `index`.
fn tab_row(index: u32) -> f64 {
    105. + 32. * f64::from(index)
}

fn chrome(window: &Window) -> &NSView {
    let RawWindowHandle::AppKit(handle) = HasWindowHandle::window_handle(window).unwrap().as_raw()
    else {
        panic!("the native harness needs an AppKit window");
    };
    // SAFETY: GPUI owns the live AppKit view for this window borrow.
    unsafe { handle.ns_view.cast::<NSView>().as_ref() }
}

/// WebKit's docked Web Inspector is a WKWebView subclass beside the page.
/// Key-value observing renames it `NSKVONotifying_WKInspectorWKWebView`.
fn is_inspector(view: &NSView) -> bool {
    view.class()
        .name()
        .to_bytes()
        .windows(b"WKInspector".len())
        .any(|part| part == b"WKInspector")
}

fn mounted_web_view(parent: &NSView) -> Option<Retained<WKWebView>> {
    for view in parent.subviews().to_vec() {
        if is_inspector(&view) {
            continue;
        }
        match view.downcast::<WKWebView>() {
            Ok(view) => return Some(view),
            Err(view) => {
                if let Some(page) = mounted_web_view(&view) {
                    return Some(page);
                }
            }
        }
    }
    None
}

/// The docked inspector and the page beside it, when one is docked.
fn docked_inspector(page: &WKWebView) -> Option<Retained<NSView>> {
    // SAFETY: the retained page belongs to this AppKit thread.
    let parent = unsafe { page.superview() }?;
    parent
        .subviews()
        .to_vec()
        .into_iter()
        .find(|view| is_inspector(view))
}

async fn wait_for_docked_inspector(cx: &mut AsyncApp, page: &WKWebView) {
    let inspector = wait_for(cx, "the inspector to dock beside the page", |_| {
        docked_inspector(page)
    })
    .await;
    // The page and the inspector split the slot without overlapping.
    wait_for(cx, "the page to make room for the inspector", |_| {
        let (page, inspector) = (page.frame(), inspector.frame());
        let apart = |a: NSRect, b: NSRect| {
            a.origin.x >= b.origin.x + b.size.width || a.origin.y >= b.origin.y + b.size.height
        };
        (inspector.size.height > 0. && (apart(page, inspector) || apart(inspector, page)))
            .then_some(())
    })
    .await;
}

fn mounted(cx: &mut AsyncApp, window: ShellWindow) -> Option<Retained<WKWebView>> {
    window
        .update(cx, |_, window, _| mounted_web_view(chrome(window)))
        .unwrap()
}

async fn wait_for<T>(
    cx: &mut AsyncApp,
    label: &str,
    mut check: impl FnMut(&mut AsyncApp) -> Option<T>,
) -> T {
    for _ in 0..400 {
        if let Some(result) = check(cx) {
            return result;
        }
        cx.background_executor()
            .timer(Duration::from_millis(25))
            .await;
    }
    panic!("timed out waiting for {label}");
}

async fn javascript(page: &WKWebView, script: &str) -> String {
    let (send, receive) = oneshot::channel();
    let send = std::cell::Cell::new(Some(send));
    let callback = RcBlock::new(move |result: *mut AnyObject, error: *mut NSError| {
        // SAFETY: WebKit lends both pointers for the duration of the callback.
        let value = unsafe { result.as_ref() }
            .and_then(AnyObject::downcast_ref::<NSString>)
            .map(ToString::to_string);
        let error = unsafe { error.as_ref() }.map(|error| error.localizedDescription().to_string());
        if let Some(send) = send.take() {
            let _ = send.send((value, error));
        }
    });
    // SAFETY: The block owns its captures and borrows the result only in the callback.
    unsafe {
        page.evaluateJavaScript_completionHandler(&NSString::from_str(script), Some(&callback))
    };
    let (value, error) = receive.await.unwrap();
    value.unwrap_or_else(|| panic!("JavaScript did not return a string: {script}: {error:?}"))
}

fn key_event(
    window: &NSWindow,
    c: &str,
    code: u16,
    modifiers: NSEventModifierFlags,
) -> Retained<NSEvent> {
    key_down_event(window, c, code, modifiers, false)
}

fn key_down_event(
    window: &NSWindow,
    c: &str,
    code: u16,
    modifiers: NSEventModifierFlags,
    repeat: bool,
) -> Retained<NSEvent> {
    let chars = NSString::from_str(c);
    NSEvent::keyEventWithType_location_modifierFlags_timestamp_windowNumber_context_characters_charactersIgnoringModifiers_isARepeat_keyCode(
        NSEventType::KeyDown,
        NSPoint::ZERO,
        modifiers,
        0.,
        window.windowNumber(),
        None,
        &chars,
        &chars,
        repeat,
        code,
    )
    .unwrap()
}

fn field_editor(window: &NSWindow) -> Option<Retained<objc2_app_kit::NSTextView>> {
    window.firstResponder()?.downcast().ok()
}

fn key(window: &NSWindow, c: &str, code: u16, modifiers: NSEventModifierFlags) {
    // AppKit and WebKit can use the physical key as well as the supplied
    // characters. On QWERTZ, for example, key 6 produces Y instead of Z.
    let mut event = key_event(window, c, code, modifiers);
    if modifiers == NSEventModifierFlags::Command
        && matches!(c.as_bytes(), [b'a'..=b'z'])
        && event
            .charactersByApplyingModifiers(modifiers)
            .is_some_and(|s| s.to_string() != c)
        && let Some(mapped) = (0..=50)
            .map(|code| key_event(window, c, code, modifiers))
            .find(|e| {
                e.charactersByApplyingModifiers(modifiers)
                    .is_some_and(|s| s.to_string() == c)
            })
    {
        event = mapped;
    }
    // The note editor handles its commands in an application event monitor,
    // before the window's responder chain, even in a background fixture.
    let editor_command = modifiers.contains(NSEventModifierFlags::Command)
        && matches!(c, "p" | "z" | "\r")
        && field_editor(window).is_some();
    if crate::native_focus::focus_tests_enabled() || editor_command {
        NSApplication::sharedApplication(MainThreadMarker::new().unwrap()).sendEvent(&event);
    } else if c == "v"
        && modifiers == NSEventModifierFlags::Command
        && let Some(editor) = field_editor(window)
    {
        // The Edit menu has no key window to deliver Paste to in this mode.
        // SAFETY: AppKit's field editor is live on the main thread.
        unsafe { editor.paste(None) };
    } else {
        // NSApplication routes key events through the key window. Use this
        // window's responder chain when the fixture is running in the background.
        if !(modifiers.contains(NSEventModifierFlags::Command)
            && window.performKeyEquivalent(&event))
        {
            window.firstResponder().unwrap().keyDown(&event);
        }
    }
}

fn view_menu() -> Retained<NSMenu> {
    let app = NSApplication::sharedApplication(MainThreadMarker::new().unwrap());
    let view = app
        .mainMenu()
        .and_then(|menu| menu.itemWithTitle(&NSString::from_str("View")))
        .and_then(|item| item.submenu())
        .expect("shell View menu");
    // Validation runs GPUI's action availability check, as opening it does.
    view.update();
    view
}

fn view_menu_item(title: &str) -> Retained<NSMenuItem> {
    view_menu()
        .itemWithTitle(&NSString::from_str(title))
        .expect(title)
}

async fn choose_view_menu_item(cx: &mut AsyncApp, window: ShellWindow, title: &str) {
    if !crate::native_focus::focus_tests_enabled() {
        // GPUI's native menu dispatch needs an AppKit main window. Exercise
        // the same actions in the fixture window without making it key.
        wait_for(cx, &format!("{title} action to enable"), |cx| {
            window
                .update(cx, |_, window, cx| {
                    let view = cx
                        .get_menus()?
                        .into_iter()
                        .find(|menu| menu.name == "View")?;
                    let action = view.items.into_iter().find_map(|item| match item {
                        OwnedMenuItem::Action { name, action, .. } if name == title => Some(action),
                        _ => None,
                    })?;
                    window.is_action_available(action.as_ref(), cx).then(|| {
                        window.dispatch_action(action, cx);
                    })
                })
                .unwrap()
        })
        .await;
        return;
    }
    // GPUI validates actions against its rendered dispatch tree. Mounting
    // or detaching the NSView alone does not establish menu readiness.
    let (menu, item) = wait_for(cx, &format!("{title} to enable"), |_| {
        let menu = view_menu();
        let item = menu.itemWithTitle(&NSString::from_str(title)).expect(title);
        item.isEnabled().then_some((menu, item))
    })
    .await;
    menu.performActionForItemAtIndex(menu.indexOfItem(&item));
}

fn inspectable(page: &WKWebView) -> bool {
    // SAFETY: the fixture runs macOS 13.3+ on the AppKit thread.
    unsafe { page.isInspectable() }
}

fn click(view: &NSView, x: f64, y: f64) {
    click_with_flags(view, x, y, NSEventModifierFlags::empty());
}

fn click_with_flags(view: &NSView, x: f64, y: f64, flags: NSEventModifierFlags) {
    let app = NSApplication::sharedApplication(MainThreadMarker::new().unwrap());
    let window = view.window().unwrap();
    let point = window_point(view, x, y);
    // AppKit can consume the first click on WebKit in a non-key window.
    // Preserve the window's hit testing for overlays before sending the click.
    let background_target = (view.downcast_ref::<WKWebView>().is_some() && !window.isKeyWindow())
        .then(|| hit_view(&window, point).unwrap());
    for kind in [NSEventType::LeftMouseDown, NSEventType::LeftMouseUp] {
        let event = NSEvent::mouseEventWithType_location_modifierFlags_timestamp_windowNumber_context_eventNumber_clickCount_pressure(
            kind, point, flags, 0., window.windowNumber(), None, 1, 1, 1.,
        )
        .unwrap();
        match (&background_target, kind) {
            (Some(target), NSEventType::LeftMouseDown) => target.mouseDown(&event),
            (Some(target), _) => target.mouseUp(&event),
            (None, _) => app.sendEvent(&event),
        }
    }
}

fn window_point(view: &NSView, x: f64, y: f64) -> NSPoint {
    let y = if view.isFlipped() {
        y
    } else {
        view.bounds().size.height - y
    };
    view.convertPoint_toView(NSPoint::new(x, y), None)
}

fn hit_view(window: &NSWindow, point: NSPoint) -> Option<Retained<NSView>> {
    let content = window.contentView()?;
    // SAFETY: AppKit owns the live view hierarchy on this thread.
    let parent = unsafe { content.superview() }?;
    content.hitTest(parent.convertPoint_fromView(point, None))
}

struct Clipboard {
    board: Retained<NSPasteboard>,
    saved: Vec<Retained<ProtocolObject<dyn NSPasteboardWriting>>>,
    last_write: isize,
}

impl Clipboard {
    fn save() -> Self {
        let board = NSPasteboard::generalPasteboard();
        let last_write = board.changeCount();
        let saved = board
            .pasteboardItems()
            .into_iter()
            .flat_map(|items| items.to_vec())
            .map(|item| {
                let saved = NSPasteboardItem::new();
                for kind in item.types().to_vec() {
                    if let Some(data) = item.dataForType(&kind) {
                        saved.setData_forType(&data, &kind);
                    }
                }
                ProtocolObject::from_retained(saved)
            })
            .collect();
        Self {
            board,
            saved,
            last_write,
        }
    }

    fn write(&mut self, text: &str) {
        self.board.clearContents();
        // SAFETY: AppKit owns the process-lifetime string type constant.
        assert!(
            self.board
                .setString_forType(&NSString::from_str(text), unsafe { NSPasteboardTypeString })
        );
        self.last_write = self.board.changeCount();
    }

    /// The code text the app under test copied, which goes like the test's
    /// own; the person's copy meanwhile stays.
    fn copied_code(&mut self) -> Option<String> {
        let count = self.board.changeCount();
        // SAFETY: as in `write`.
        let text = self
            .board
            .stringForType(unsafe { NSPasteboardTypeString })?
            .to_string();
        text.starts_with("/clast-browser claim ").then(|| {
            self.last_write = count;
            text
        })
    }
}

impl Drop for Clipboard {
    fn drop(&mut self) {
        if self.board.changeCount() == self.last_write {
            self.board.clearContents();
            if !self.saved.is_empty() {
                self.board
                    .writeObjects(&NSArray::from_retained_slice(&self.saved));
            }
        }
    }
}

fn page_has_focus(page: &WKWebView) -> bool {
    page.window()
        .and_then(|window| window.firstResponder())
        .and_then(|responder| responder.downcast::<NSView>().ok())
        .is_some_and(|view| view.isDescendantOf(page))
}

async fn page_click_routes_edit_shortcuts(
    cx: &mut AsyncApp,
    window: ShellWindow,
    shell: &Entity<Shell>,
    page: &WKWebView,
) {
    let native = page.window().unwrap();
    let center = javascript(page, "(() => { const r = document.querySelector('#draft').getBoundingClientRect(); return [r.x + r.width / 2, r.y + r.height / 2].join(','); })()").await;
    let (x, y) = center.split_once(',').unwrap();
    let address = |cx: &mut AsyncApp| {
        window
            .update(cx, |_, _, cx| shell.read(cx).address_text(cx))
            .unwrap()
    };
    let original = address(cx);
    key(&native, "l", 37, NSEventModifierFlags::Command);
    click(page, x.parse().unwrap(), y.parse().unwrap());
    assert_eq!(javascript(page, "document.activeElement.id").await, "draft");
    assert!(page_has_focus(page));
    wait_for(cx, "page click to drop address focus", |cx| {
        window
            .update(cx, |_, window, cx| {
                (!shell.read(cx).address_has_focus(window, cx)).then_some(())
            })
            .unwrap()
    })
    .await;

    key(&native, "a", 0, NSEventModifierFlags::Command);
    let selection = javascript(page, "(() => { const field = document.querySelector('#draft'); return field.value.slice(field.selectionStart, field.selectionEnd); })()").await;
    assert_eq!(
        selection, "x",
        "Cmd+A must select the page field after clicking out of the address bar"
    );
    {
        let mut clipboard = Clipboard::save();
        clipboard.write("abc");
        key(&native, "v", 9, NSEventModifierFlags::Command);
        assert_eq!(
            javascript(page, "document.querySelector('#draft').value").await,
            "abc"
        );
    }
    assert_eq!(address(cx), original);
    println!("ok page_click_routes_edit_shortcuts");
}

async fn page_editing_keys_reach_the_field(cx: &mut AsyncApp, page: &WKWebView) {
    let native = page.window().unwrap();
    let app = NSApplication::sharedApplication(MainThreadMarker::new().unwrap());
    wait_for(
        cx,
        "the shell to become the key window for Edit menu actions",
        |_| (app.isActive() && native.isKeyWindow() && page_has_focus(page)).then_some(()),
    )
    .await;
    javascript(page, "const draft = document.querySelector('#draft'); draft.setSelectionRange(2, 2); draft.onkeydown = event => { draft.dataset.key = event.key; }; draft.value").await;
    let function = NSEventModifierFlags::Function | NSEventModifierFlags::NumericPad;
    key(&native, "\u{f702}", 123, function);
    assert_eq!(
        javascript(page, "[draft.dataset.key, draft.selectionStart].join(':')").await,
        "ArrowLeft:1"
    );
    key(&native, "\u{f703}", 124, function);
    assert_eq!(
        javascript(page, "[draft.dataset.key, draft.selectionStart].join(':')").await,
        "ArrowRight:2"
    );
    key(&native, "\u{7f}", 51, NSEventModifierFlags::empty());
    assert_eq!(
        javascript(page, "[draft.dataset.key, draft.value].join(':')").await,
        "Backspace:ac"
    );
    key(&native, "\r", 36, NSEventModifierFlags::empty());
    assert_eq!(javascript(page, "draft.dataset.key").await, "Enter");
    let journal = "document.querySelector('#journal').value";
    assert_eq!(
        javascript(page, "const journal = document.querySelector('#journal'); journal.focus(); journal.setSelectionRange(2, 2); journal.value").await,
        "ab"
    );
    key(&native, "c", 8, NSEventModifierFlags::empty());
    assert_eq!(javascript(page, journal).await, "abc");
    key(&native, "z", 6, NSEventModifierFlags::Command);
    assert_eq!(javascript(page, journal).await, "ab");
    let edit = app
        .mainMenu()
        .unwrap()
        .itemWithTitle(&NSString::from_str("Edit"))
        .unwrap()
        .submenu()
        .unwrap();
    let redo = edit.itemWithTitle(&NSString::from_str("Redo")).unwrap();
    wait_for(
        cx,
        "Edit menu to enable Redo after undoing the edit",
        |_| {
            edit.update();
            redo.isEnabled().then_some(())
        },
    )
    .await;
    assert_eq!(redo.keyEquivalent().to_string(), "z");
    assert_eq!(
        redo.keyEquivalentModifierMask(),
        NSEventModifierFlags::Command | NSEventModifierFlags::Shift
    );
    edit.performActionForItemAtIndex(edit.indexOfItem(&redo));
    assert_eq!(javascript(page, journal).await, "abc");
    println!("ok page_editing_keys_reach_the_field");
}

/// The form for a server gives the keys back to the page.
async fn the_page_has_the_keys_again_after_the_server_form(cx: &mut AsyncApp, page: &WKWebView) {
    let native = page.window().unwrap();
    let press = async |cx: &mut AsyncApp, label: &str| {
        let button = wait_for(cx, label, |_| labelled(&*native.contentView()?, label)).await;
        // SAFETY: a node of the live AccessKit tree, on AppKit's main thread.
        let frame: NSRect = unsafe { msg_send![&button, accessibilityFrame] };
        let at = native.convertPointFromScreen(NSPoint::new(
            frame.origin.x + frame.size.width / 2.,
            frame.origin.y + frame.size.height / 2.,
        ));
        let content = native.contentView().unwrap();
        let at = content.convertPoint_fromView(at, None);
        let y = match content.isFlipped() {
            true => at.y,
            false => content.bounds().size.height - at.y,
        };
        click(&content, at.x, y);
    };
    let draft = "document.querySelector('#draft').value";
    let before = javascript(page, draft).await;
    javascript(page, "(() => { const draft = document.querySelector('#draft'); draft.value = ''; draft.focus(); return ''; })()").await;
    native.makeFirstResponder(Some(page));
    key(&native, "1", 18, NSEventModifierFlags::empty());
    assert_eq!(javascript(page, draft).await, "1");
    for (typed, close) in [("12", "Cancel"), ("123", "Escape")] {
        press(cx, "Add a server").await;
        wait_for(cx, "the form to have the keys", |_| {
            let open = labelled(&*native.contentView()?, "Cancel").is_some();
            (open && !page_has_focus(page)).then_some(())
        })
        .await;
        key(&native, "9", 25, NSEventModifierFlags::empty());
        match close {
            "Escape" => key(&native, "\u{1b}", 53, NSEventModifierFlags::empty()),
            button => press(cx, button).await,
        }
        wait_for(cx, "the page to have the keys", |_| {
            page_has_focus(page).then_some(())
        })
        .await;
        let next = &typed[typed.len() - 1..];
        let code = if next == "2" { 19 } else { 20 };
        key(&native, next, code, NSEventModifierFlags::empty());
        assert_eq!(javascript(page, draft).await, typed, "after {close}");
    }
    javascript(page, &format!("{draft} = {before:?}")).await;
    println!("ok the_page_has_the_keys_again_after_the_server_form");
}

struct Fixtures {
    base: String,
    held: Arc<Notify>,
}

impl Fixtures {
    fn url(&self, path: &str) -> String {
        format!("{}/{path}", self.base)
    }
}

async fn serve_fixtures() -> Fixtures {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let held = Arc::new(Notify::new());
    let requests = held.clone();
    tokio::spawn(async move {
        while let Ok((mut client, _)) = listener.accept().await {
            let requests = requests.clone();
            tokio::spawn(async move {
                let mut request = BufReader::new(&mut client);
                let mut first = String::new();
                request.read_line(&mut first).await.unwrap();
                let mut header = String::new();
                while request
                    .read_line(&mut header)
                    .await
                    .is_ok_and(|size| size > 2)
                {
                    header.clear();
                }
                let body = match first.split_whitespace().nth(1) {
                    Some("/held") => {
                        requests.notify_one();
                        // Hold the response until WebKit abandons the request.
                        let _ = request.fill_buf().await;
                        return;
                    }
                    Some("/a") => {
                        "<!doctype html><title>Page A</title><a id='next' href='/b'>Page B</a>"
                    }
                    Some("/b") => "<!doctype html><title>Page B</title><h1>Page B</h1>",
                    Some("/recording") => recording_clip::PAGE,
                    Some("/note-group.html") => {
                        include_str!("../../../../fixtures/note-group.html")
                    }
                    Some("/sign-in") => include_str!("../../../../fixtures/sign-in.html"),
                    // A single-page sign-in that keeps its address. The test
                    // lets each response through after the form has gone.
                    Some("/sign-in-in-place") => concat!(
                        "<!doctype html><title>Sign in here</title><main id='app'></main>",
                        "<script>const form = () => { app.innerHTML = ",
                        "\"<form><input aria-label='Email' type='email' autocomplete='username'>",
                        "<input aria-label='Password' type='password'>",
                        "<button>Sign in</button></form><p id='note'></p>\"; ",
                        "app.querySelector('form').onsubmit = event => { event.preventDefault(); ",
                        "const right = app.querySelector('[type=password]').value === 'hunter2'; ",
                        "app.innerHTML = '<p>Checking</p>'; ",
                        "window.finishSignIn = () => { if (right) app.innerHTML = '<h1>Welcome</h1>'; ",
                        "else { form(); note.textContent = 'Wrong password'; } ",
                        "return app.innerText; }; }; }; ",
                        "form();</script>",
                    ),
                    // One flat pad at the viewport's origin that counts its clicks.
                    Some("/pad") => concat!(
                        "<!doctype html><title>Pad</title><style>body { margin: 0 } ",
                        "#pad { width: 240px; height: 180px; background: rgb(30, 110, 60) }",
                        "</style><div id='pad' role='button' aria-label='Pad'></div>",
                        "<p id='hits'>0</p><script>pad.onclick = () => ",
                        "hits.textContent = 1 + +hits.textContent</script>",
                    ),
                    Some("/opens-pad") => {
                        "<!doctype html><title>Opens</title><a href=/pad target=_blank>Open a pad</a>"
                    }
                    Some("/ref-cursor") => concat!(
                        "<!doctype html><title>Ref cursor</title><style>",
                        "body { margin: 0; padding: 24px; font: 16px system-ui }",
                        "body > * { display: block; box-sizing: border-box; width: 200px; ",
                        "height: 40px; margin: 0 0 16px; font: inherit }",
                        "#activate { background: #226938; color: white; padding: 10px }",
                        "</style><div id='activate' role='button' onclick='this.dataset.clicked = 1'>",
                        "Activate</div>",
                        "<input id='typed' aria-label='Type here'>",
                        "<input id='filled' aria-label='Fill here'>",
                        "<input id='pressed' aria-label='Press here'>",
                        "<select id='selected' aria-label='Choose here'>",
                        "<option>First</option><option>Second</option></select>",
                    ),
                    // Keep the heading the same size with the panel open or
                    // closed. Leave the button clear of the inline editor.
                    Some("/counter") => concat!(
                        include_str!("../../../../fixtures/counter.html"),
                        "<style>h1 { max-width: 280px; margin-bottom: 140px }</style>",
                    ),
                    Some("/note-group") => include_str!("../../../../fixtures/note-group.html"),
                    _ => concat!(
                        include_str!("../../../../fixtures/counter.html"),
                        "<label>Draft <input id='draft'></label>",
                        "<label>Journal <input id='journal' value='ab'></label>",
                    ),
                };
                let response = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: text/html\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len(),
                );
                let _ = client.write_all(response.as_bytes()).await;
            });
        }
    });
    Fixtures { base, held }
}

fn enter_address(window: &NSWindow, url: &str) {
    let mut clipboard = Clipboard::save();
    clipboard.write(url);
    key(window, "l", 37, NSEventModifierFlags::Command);
    key(window, "v", 9, NSEventModifierFlags::Command);
    key(window, "\r", 36, NSEventModifierFlags::empty());
}

async fn wait_for_page_chrome(
    cx: &mut AsyncApp,
    shell: &Entity<Shell>,
    url: &str,
    title: &str,
    history: (bool, bool),
    label: &str,
) {
    let mut seen = String::from("no active tab");
    for _ in 0..400 {
        let settled = cx.read_entity(shell, |shell, cx| {
            let Some(tab) = shell.frame().active() else {
                return false;
            };
            let address = shell.address_text(cx);
            seen = format!(
                "{address} {:?} loading={} history={:?}",
                tab.title,
                tab.loading,
                (tab.can_go_back, tab.can_go_forward)
            );
            address.as_ref() == url
                && tab.title == title
                && !tab.loading
                && (tab.can_go_back, tab.can_go_forward) == history
        });
        if settled {
            return;
        }
        cx.background_executor()
            .timer(Duration::from_millis(25))
            .await;
    }
    panic!("timed out waiting for {label}: expected {url} {title:?} {history:?}, saw {seen}");
}

/// Click a toolbar button once its current state is on screen.
///
/// AppKit delivers a click to the toolbar as last painted, not as the shell
/// state now stands. A click straight after a state change (Forward enabled by
/// Back, Reload swapped from Stop) can hit the stale disabled or Stop button
/// and be dropped, so wait for the frame that paints the state first.
async fn click_toolbar(
    cx: &mut AsyncApp,
    window: ShellWindow,
    chrome: &NSView,
    (x, y): (f64, f64),
) {
    wait_for_next_frame(cx, window).await;
    click(chrome, x, y);
}

async fn wait_for_next_frame(cx: &mut AsyncApp, window: ShellWindow) {
    let (painted, receive) = oneshot::channel();
    window
        .update(cx, |_, window, _| {
            window.on_next_frame(move |_, _| {
                let _ = painted.send(());
            });
        })
        .unwrap();
    receive.await.unwrap();
}

async fn hosted_page_navigation_updates_shell_chrome(
    cx: &mut AsyncApp,
    window: ShellWindow,
    shell: &Entity<Shell>,
    page: &WKWebView,
    chrome: &NSView,
    fixtures: &Fixtures,
) {
    let a = fixtures.url("a");
    let b = fixtures.url("b");
    wait_for_page_chrome(cx, shell, &a, "Page A", (false, false), "seeded page A").await;

    let center = javascript(page, "(() => { const r = document.querySelector('#next').getBoundingClientRect(); return [r.x + r.width / 2, r.y + r.height / 2].join(','); })()").await;
    let (x, y) = center.split_once(',').unwrap();
    click(page, x.parse().unwrap(), y.parse().unwrap());
    wait_for_page_chrome(
        cx,
        shell,
        &b,
        "Page B",
        (true, false),
        "native link click to B",
    )
    .await;
    assert_eq!(javascript(page, "location.href").await, b);
    println!("ok hosted_link_click_updates_shell_chrome");

    click_toolbar(cx, window, chrome, BACK).await;
    wait_for_page_chrome(
        cx,
        shell,
        &a,
        "Page A",
        (false, true),
        "Back after link click",
    )
    .await;
    // #408: the mouse's own buttons do the same over the page. The second
    // Back has nowhere to go.
    history_button::press(page, history_button::FORWARD);
    wait_for_page_chrome(cx, shell, &b, "Page B", (true, false), "forward button").await;
    history_button::press(page, history_button::BACK);
    wait_for_page_chrome(cx, shell, &a, "Page A", (false, true), "back button").await;
    history_button::press(page, history_button::BACK);
    cx.background_executor()
        .timer(Duration::from_millis(300))
        .await;
    wait_for_page_chrome(cx, shell, &a, "Page A", (false, true), "no history").await;
    println!("ok mouse_history_buttons_move_the_windows_own_tab");
    let state = fixtures.url("a?mode=detail");
    assert_eq!(
        javascript(
            page,
            "history.pushState({}, '', '/a?mode=detail'); location.href"
        )
        .await,
        state
    );
    wait_for_page_chrome(
        cx,
        shell,
        &state,
        "Page A",
        (true, false),
        "pushState updates address and enables Back",
    )
    .await;
    println!("ok hosted_push_state_updates_shell_chrome");
}

async fn hosted_toolbar_controls_the_mounted_page(
    cx: &mut AsyncApp,
    window: ShellWindow,
    shell: &Entity<Shell>,
    fixtures: &Fixtures,
    socket: PathBuf,
    runtime: &tokio::runtime::Runtime,
) {
    let chrome = window
        .update(cx, |_, window, _| Retained::<NSView>::from(chrome(window)))
        .unwrap();
    let native = chrome.window().unwrap();
    key(&native, "t", 17, NSEventModifierFlags::Command);
    let a = fixtures.url("a");
    let b = fixtures.url("b");
    enter_address(&native, &a);
    wait_for_page_chrome(cx, shell, &a, "Page A", (true, false), "typed URL A").await;
    let page = wait_for(cx, "history tab to mount", |cx| mounted(cx, window)).await;
    assert_eq!(javascript(&page, "location.href").await, a);
    enter_address(&native, &b);
    wait_for_page_chrome(cx, shell, &b, "Page B", (true, false), "typed URL B").await;
    assert_eq!(javascript(&page, "location.href").await, b);

    click_toolbar(cx, window, &chrome, BACK).await;
    wait_for_page_chrome(
        cx,
        shell,
        &a,
        "Page A",
        (true, true),
        "Back enables Forward",
    )
    .await;
    assert_eq!(javascript(&page, "location.href").await, a);
    click_toolbar(cx, window, &chrome, FORWARD).await;
    wait_for_page_chrome(
        cx,
        shell,
        &b,
        "Page B",
        (true, false),
        "Forward returns to B",
    )
    .await;
    assert_eq!(javascript(&page, "location.href").await, b);

    let (token, tab) = cx.read_entity(shell, |shell, _| {
        (
            shell.workspace_token().unwrap().to_owned(),
            shell.frame().active().unwrap().tab.clone(),
        )
    });
    let (mut agent, tab, before) = runtime
        .spawn(async move {
            let mut agent = Client::connect(socket, &token).await.unwrap();
            let before = agent.tab_info(&tab).await.unwrap().revision;
            (agent, tab, before)
        })
        .await
        .unwrap();
    click_toolbar(cx, window, &chrome, RELOAD).await;
    assert!(page_has_focus(&page), "Reload returns focus to the page");
    let mut agent = runtime
        .spawn(async move {
            tokio::time::timeout(Duration::from_secs(10), async {
                loop {
                    if agent.tab_info(&tab).await.unwrap().revision > before {
                        break;
                    }
                    tokio::time::sleep(Duration::from_millis(25)).await;
                }
            })
            .await
            .expect("Reload must bump the hosted revision");
            agent
        })
        .await
        .unwrap();
    wait_for_page_chrome(cx, shell, &b, "Page B", (true, false), "Reload keeps B").await;
    assert_eq!(javascript(&page, "location.href").await, b);
    println!("ok hosted_toolbar_navigates_back_forward_and_reloads");

    let content_bounds = page.frame();
    enter_address(&native, &fixtures.url("held"));
    runtime
        .spawn({
            let held = fixtures.held.clone();
            async move { tokio::time::timeout(Duration::from_secs(10), held.notified()).await }
        })
        .await
        .unwrap()
        .expect("WebKit reached the held response");
    wait_for(cx, "the hosted load to show Stop", |cx| {
        cx.read_entity(shell, |shell, _| {
            shell.frame().active()?.loading.then_some(())
        })
    })
    .await;
    // SAFETY: The mounted view stays on the AppKit thread.
    assert!(unsafe { page.isLoading() });
    let held_tab = cx.read_entity(shell, |shell, _| {
        shell.frame().active().unwrap().tab.clone()
    });
    let (agent_back, held_tab, before_stop) = runtime
        .spawn(async move {
            let revision = agent.tab_info(&held_tab).await.unwrap().revision;
            (agent, held_tab, revision)
        })
        .await
        .unwrap();
    let mut agent = agent_back;
    // Give GPUI frames to repaint the toolbar's Reload slot as Stop.
    cx.background_executor()
        .timer(Duration::from_millis(300))
        .await;
    click_toolbar(cx, window, &chrome, RELOAD).await;
    wait_for(cx, "Stop to end the held hosted load", |cx| {
        cx.read_entity(shell, |shell, _| {
            let tab = shell.frame().active()?;
            // SAFETY: The mounted view stays on the AppKit thread.
            (!tab.loading && !unsafe { page.isLoading() }).then_some(())
        })
    })
    .await;
    assert_eq!(javascript(&page, "location.href").await, b);
    // A Reload of B would also end the held load, but it commits a new document.
    let (agent_back, after_stop) = runtime
        .spawn(async move {
            let revision = agent.tab_info(&held_tab).await.unwrap().revision;
            (agent, revision)
        })
        .await
        .unwrap();
    agent = agent_back;
    assert_eq!(after_stop, before_stop, "the click must Stop, not Reload");
    assert!(
        cx.read_entity(shell, |shell, _| shell
            .frame()
            .active()
            .unwrap()
            .navigation_error
            .is_none()),
        "Stop must not leave a navigation error"
    );
    assert_eq!(
        page.frame(),
        content_bounds,
        "Stop must not show an error banner"
    );
    assert_eq!(mounted(cx, window).as_ref(), Some(&page));
    println!("ok hosted_toolbar_stops_a_held_load_without_an_error_banner");

    // The shell sends no request for an agent's load: Stop shows only
    // because the hosted view reports the load's start.
    let held_tab = cx.read_entity(shell, |shell, _| {
        shell.frame().active().unwrap().tab.clone()
    });
    let held = fixtures.url("held");
    let navigation = runtime.spawn(async move {
        let result = agent.navigate(&held_tab, &held).await;
        (agent, result)
    });
    runtime
        .spawn({
            let held = fixtures.held.clone();
            async move { tokio::time::timeout(Duration::from_secs(10), held.notified()).await }
        })
        .await
        .unwrap()
        .expect("WebKit reached the agent's held response");
    wait_for(cx, "the agent's hosted load to show Stop", |cx| {
        cx.read_entity(shell, |shell, _| {
            shell.frame().active()?.loading.then_some(())
        })
    })
    .await;
    cx.background_executor()
        .timer(Duration::from_millis(300))
        .await;
    click_toolbar(cx, window, &chrome, RELOAD).await;
    wait_for(cx, "Stop to end the agent's held load", |cx| {
        cx.read_entity(shell, |shell, _| {
            let tab = shell.frame().active()?;
            // SAFETY: The mounted view stays on the AppKit thread.
            (!tab.loading && !unsafe { page.isLoading() }).then_some(())
        })
    })
    .await;
    let (agent_back, stopped) = runtime
        .spawn(async move { tokio::time::timeout(Duration::from_secs(10), navigation).await })
        .await
        .unwrap()
        .expect("Stop must end the agent's navigation")
        .unwrap();
    let mut agent = agent_back;
    assert_eq!(
        stopped.unwrap_err().code(),
        Some(clast_browser_sdk::ErrorCode::NavigationFailed)
    );
    assert_eq!(javascript(&page, "location.href").await, b);
    println!("ok hosted_toolbar_stops_an_agents_held_load");

    // Opening A directly leaves no blank entry behind it, so the in-page
    // navigation must enable Back on its own.
    let seeded = runtime
        .spawn(async move { agent.open_tab(Some(&a)).await.unwrap() })
        .await
        .unwrap();
    wait_for(cx, "seeded tab to appear in the shell", |cx| {
        cx.read_entity(shell, |shell, _| {
            shell
                .frame()
                .tabs()
                .iter()
                .any(|tab| tab.tab == seeded)
                .then_some(())
        })
    })
    .await;
    click(&chrome, 70., tab_row(1));
    let seeded_page = wait_for(cx, "seeded page to mount", |cx| {
        mounted(cx, window).filter(|mounted| mounted != &page)
    })
    .await;
    hosted_page_navigation_updates_shell_chrome(cx, window, shell, &seeded_page, &chrome, fixtures)
        .await;
}

async fn note_editor_leaves_the_row_clickable(
    cx: &mut AsyncApp,
    window: ShellWindow,
    shell: &Entity<Shell>,
    fixtures: &Fixtures,
    chrome: &NSView,
) {
    let native = chrome.window().unwrap();
    let url = fixtures.url("note-group.html");
    enter_address(&native, &url);
    wait_for(cx, "button row for picking", |cx| {
        cx.read_entity(shell, |shell, _| {
            let tab = shell.frame().active()?;
            (tab.url == url && !tab.loading && tab.title == "Note group").then_some(())
        })
    })
    .await;
    let page = mounted(cx, window).unwrap();
    let picking = |cx: &mut AsyncApp| {
        cx.read_entity(shell, |shell, _| {
            let frame = shell.frame();
            frame.notes().picker(&frame.active()?.tab).cloned()
        })
    };
    click(
        chrome,
        chrome.bounds().size.width - PICK_FROM_RIGHT,
        TOOLBAR_Y,
    );
    wait_for(cx, "picker starts on the row", |cx| {
        (picking(cx) == Some(PickerState::Picking)).then_some(())
    })
    .await;

    let mut previous = None;
    for (index, label) in ["Save", "Archive", "Delete"].into_iter().enumerate() {
        let script = format!(
            "(() => {{ const r = document.querySelectorAll('main button')[{index}].getBoundingClientRect(); \
             return [r.x + r.width / 2, r.y + r.height / 2].join(','); }})()"
        );
        let center = javascript(&page, &script).await;
        let (x, y) = center.split_once(',').unwrap();
        let (x, y) = (x.parse().unwrap(), y.parse().unwrap());
        // A click intercepted by the text field can start AppKit's own
        // mouse tracking loop. Fail at the hit test before dispatching it.
        assert!(
            hit_view(&native, window_point(&page, x, y))
                .is_some_and(|view| view.isDescendantOf(&page)),
            "the note editor covers {label}"
        );
        let flags = if index == 0 {
            NSEventModifierFlags::empty()
        } else {
            NSEventModifierFlags::Shift
        };
        click_with_flags(&page, x, y, flags);
        previous = Some(
            wait_for(cx, &format!("note editor leaves {label} clickable"), |cx| {
                picking(cx).filter(|pick| {
                    matches!(pick, PickerState::Picked { .. }) && Some(pick) != previous.as_ref()
                })
            })
            .await,
        );
        wait_for_next_frame(cx, window).await;
        if index == 0 {
            capture_note_state(cx, &native, "note-row-first").await;
        }
    }
    capture_note_state(cx, &native, "note-row-group").await;
    NSApplication::sharedApplication(MainThreadMarker::new().unwrap()).sendEvent(&key_event(
        &native,
        "\u{1b}",
        53,
        NSEventModifierFlags::empty(),
    ));
    wait_for(cx, "row draft cancelled", |cx| {
        picking(cx).is_none().then_some(())
    })
    .await;
    println!("ok note_editor_leaves_the_row_clickable");
}

async fn native_picker_queues_a_note_and_draws_its_marker(
    cx: &mut AsyncApp,
    window: ShellWindow,
    shell: &Entity<Shell>,
    fixtures: &Fixtures,
) {
    let chrome = window
        .update(cx, |_, window, _| Retained::<NSView>::from(chrome(window)))
        .unwrap();
    let native = chrome.window().unwrap();
    note_editor_leaves_the_row_clickable(cx, window, shell, fixtures, &chrome).await;
    let url = fixtures.url("counter");
    enter_address(&native, &url);
    wait_for(cx, "counter page for picking", |cx| {
        cx.read_entity(shell, |shell, _| {
            let tab = shell.frame().active()?;
            (tab.url == url && !tab.loading && tab.title == "Counter").then_some(())
        })
    })
    .await;
    let page = mounted(cx, window).unwrap();
    let original_width = page.frame().size.width;
    // Keep the button clear of the composer below the heading without
    // changing the heading's aspect ratio in the pinned note capture.
    javascript(
        &page,
        "document.querySelector('button').style.marginTop = '140px'",
    )
    .await;
    let editing = || field_editor(&native).map(|view| view.string().to_string());
    let pick = || {
        click(
            &chrome,
            chrome.bounds().size.width - PICK_FROM_RIGHT,
            TOOLBAR_Y,
        )
    };
    let picking = |cx: &mut AsyncApp| {
        cx.read_entity(shell, |shell, _| {
            let frame = shell.frame();
            frame.notes().picker(&frame.active()?.tab).cloned()
        })
    };

    pick();
    wait_for(cx, "picker button starts the pick", |cx| {
        (picking(cx) == Some(PickerState::Picking)).then_some(())
    })
    .await;
    key(&native, "\u{1b}", 53, NSEventModifierFlags::empty());
    wait_for(cx, "Escape cancels the pick", |cx| {
        picking(cx).is_none().then_some(())
    })
    .await;

    pick();
    wait_for(cx, "picker restarts", |cx| {
        (picking(cx) == Some(PickerState::Picking)).then_some(())
    })
    .await;
    let center = javascript(&page, "(() => { const r = document.querySelector('h1').getBoundingClientRect(); return [r.x + 20, r.y + r.height / 2].join(','); })()").await;
    let (x, y) = center.split_once(',').unwrap();
    click(&page, x.parse().unwrap(), y.parse().unwrap());
    wait_for(
        cx,
        "the inline composer leaves the page at its original width",
        |cx| {
            (matches!(picking(cx), Some(PickerState::Picked { .. }))
                && page.frame().size.width == original_width)
                .then_some(())
        },
    )
    .await;
    // No note exists yet, so the overlay can only be the picked outline.
    wait_for(
        cx,
        "the picked element stays outlined while composing",
        |_| has_marker_overlay(&page).then_some(()),
    )
    .await;
    capture(&native, "note-composing");
    // Cancel from WebKit, not from the native field's Escape handler.
    native.makeFirstResponder(Some(&page));
    key(&native, "\u{1b}", 53, NSEventModifierFlags::empty());
    wait_for(cx, "page cancellation removes the outline", |cx| {
        (picking(cx).is_none() && !has_marker_overlay(&page)).then_some(())
    })
    .await;
    pick();
    wait_for(cx, "restart after page cancellation", |cx| {
        (picking(cx) == Some(PickerState::Picking)).then_some(())
    })
    .await;
    let heading = || click(&page, x.parse().unwrap(), y.parse().unwrap());
    heading();
    wait_for(cx, "heading selected again", |cx| {
        (matches!(picking(cx), Some(PickerState::Picked { .. })) && !page_has_focus(&page))
            .then_some(())
    })
    .await;
    // A background-window click need not move focus. Require the repeat
    // pick to return it before sending the next click to the rearmed picker.
    assert!(native.makeFirstResponder(Some(&page)));
    heading();
    wait_for(cx, "repeat pick returns focus to the editor", |_| editing()).await;

    {
        let mut clipboard = Clipboard::save();
        clipboard.write("Check the counter heading");
        key(&native, "v", 9, NSEventModifierFlags::Command);
    }
    let field = field_editor(&native).unwrap();
    field.setSelectedRange(NSRange::new(5, 0));
    let picked = picking(cx);
    watched_notes::click_beside_the_field(cx, window, &chrome).await;
    assert_eq!(picking(cx), picked, "a click on the editor picks nothing");
    watched_notes::refused_add_goes_on(cx, &native).await;
    let first = picking(cx).unwrap();
    let pick_shortcut = || {
        let event = key_event(
            &native,
            "p",
            35,
            NSEventModifierFlags::Command | NSEventModifierFlags::Option,
        );
        NSApplication::sharedApplication(MainThreadMarker::new().unwrap()).sendEvent(&event);
    };
    pick_shortcut();
    wait_for(cx, "Pick Again gives WebKit the keys", |_| {
        page_has_focus(&page).then_some(())
    })
    .await;
    pick_shortcut();
    wait_for(cx, "Pick Again gives the editor its keys back", |_| {
        (editing().as_deref() == Some("Check the counter heading")).then_some(())
    })
    .await;
    assert_eq!(picking(cx).as_ref(), Some(&first), "only focus changed");
    pick_shortcut();
    wait_for(cx, "Pick Again gives WebKit the keys again", |_| {
        page_has_focus(&page).then_some(())
    })
    .await;
    javascript(
        &page,
        "document.querySelector('button').focus({ preventScroll: true }); 'ok'",
    )
    .await;
    key(&native, "\r", 36, NSEventModifierFlags::Shift);
    wait_for(
        cx,
        "Shift+Enter picks and returns focus to the composer",
        |cx| {
            let next = picking(cx)?;
            (matches!(next, PickerState::Picked { .. })
                && next != first
                && editing().as_deref() == Some("Check the counter heading"))
            .then_some(())
        },
    )
    .await;
    let repeat = key_down_event(&native, "\r", 36, NSEventModifierFlags::Shift, true);
    NSApplication::sharedApplication(MainThreadMarker::new().unwrap()).sendEvent(&repeat);
    assert_eq!(editing().as_deref(), Some("Check the counter heading"));
    wait_for_next_frame(cx, window).await;
    capture_note_state(cx, &native, "note-group-composing").await;
    key(&native, "z", 6, NSEventModifierFlags::Command);
    wait_for(cx, "Undo restores the first pick", |cx| {
        (picking(cx).as_ref() == Some(&first)).then_some(())
    })
    .await;
    wait_for_next_frame(cx, window).await;
    let point = javascript(&page, "(() => { const r = document.querySelector('button').getBoundingClientRect(); return [r.x + 5, r.y + 5].join(','); })()").await;
    let (x, y) = point.split_once(',').unwrap();
    if !native.isKeyWindow() {
        native.makeFirstResponder(Some(&page));
    }
    click(&page, x.parse().unwrap(), y.parse().unwrap());
    wait_for(
        cx,
        "second click moves the note without activating the button",
        |cx| {
            let next = picking(cx)?;
            (matches!(next, PickerState::Picked { .. }) && next != first && !page_has_focus(&page))
                .then_some(())
        },
    )
    .await;
    wait_for(cx, "button pick focuses the note editor", |_| editing()).await;
    key(&native, "x", 7, NSEventModifierFlags::empty());
    assert_eq!(editing().as_deref(), Some("Check the counter headingx"));
    let second = picking(cx).unwrap();
    if !native.isKeyWindow() {
        native.makeFirstResponder(Some(&page));
    }
    heading();
    wait_for(cx, "move back to the heading", |cx| {
        (picking(cx).as_ref() == Some(&first) && !page_has_focus(&page)).then_some(())
    })
    .await;
    wait_for(cx, "heading pick focuses the note editor", |_| editing()).await;
    key(&native, "z", 6, NSEventModifierFlags::Command);
    wait_for(cx, "undo returns to the edited button", |cx| {
        (picking(cx).as_ref() == Some(&second)).then_some(())
    })
    .await;
    wait_for_next_frame(cx, window).await;
    key(&native, "z", 6, NSEventModifierFlags::Command);
    assert_eq!(editing().as_deref(), Some("Check the counter heading"));
    assert_ne!(picking(cx).as_ref(), Some(&first));
    key(&native, "z", 6, NSEventModifierFlags::Command);
    wait_for(cx, "second undo restores the heading", |cx| {
        (picking(cx).as_ref() == Some(&first)).then_some(())
    })
    .await;
    wait_for_next_frame(cx, window).await;
    watched_notes::add_and_type_on(&native);
    wait_for(cx, "the note is queued in the panel", |cx| {
        cx.read_entity(shell, |shell, _| {
            let note = shell.frame().notes().items().first()?;
            (note.status == NoteStatus::Draft
                && note.text == "Check the counter heading"
                && shell.frame().notes().pinned_capture(&note.note).is_some())
            .then_some(())
        })
    })
    .await;
    wait_for(cx, "the page shows the native note marker", |_| {
        has_marker_overlay(&page).then_some(())
    })
    .await;
    assert_eq!(
        javascript(&page, "document.querySelector('h1').textContent").await,
        "Count: 0"
    );

    javascript(
        &page,
        "document.querySelector('button').style.marginTop = ''",
    )
    .await;
    let button = javascript(&page, "(() => { const r = document.querySelector('button').getBoundingClientRect(); return [r.x + r.width / 2, r.y + r.height / 2].join(','); })()").await;
    let (x, y) = button.split_once(',').unwrap();
    click(&page, x.parse().unwrap(), y.parse().unwrap());
    let deadline = std::time::Instant::now() + Duration::from_secs(10);
    loop {
        let count = javascript(&page, "document.querySelector('h1').textContent").await;
        if count == "Count: 1" {
            break;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "the page button should still work with a queued note, saw {count:?}"
        );
        cx.background_executor()
            .timer(Duration::from_millis(25))
            .await;
    }

    capture(&native, "note-private");
    // Opening the note scrolls back to its element and outlines it.
    javascript(&page, "document.body.insertAdjacentHTML('beforeend', '<div style=\"height: 3000px\"></div>'); scrollTo(0, 2000); String(scrollY)").await;
    click(
        &chrome,
        chrome.bounds().size.width - NOTE_CARD.0,
        NOTE_CARD.1,
    );
    wait_for(cx, "the opened note is marked open", |cx| {
        cx.read_entity(shell, |shell, _| {
            let notes = shell.frame().notes();
            (notes.opened() == Some(notes.items().first()?.note.as_str())).then_some(())
        })
    })
    .await;
    let deadline = std::time::Instant::now() + Duration::from_secs(10);
    while javascript(&page, "String(scrollY)").await != "0" {
        assert!(
            std::time::Instant::now() < deadline,
            "opening the note scrolls to its element"
        );
        cx.background_executor()
            .timer(Duration::from_millis(25))
            .await;
    }
    assert!(has_marker_overlay(&page));
    if std::env::var_os("CLAST_SHELL_CAPTURE_DIR").is_some() {
        // WebKit repaints the scrolled page a few frames after the scroll.
        cx.background_executor()
            .timer(Duration::from_millis(500))
            .await;
    }
    capture(&native, "note-opened");

    javascript(&page, "document.querySelector('h1').remove(); 'ok'").await;
    wait_for(
        cx,
        "the open note shows Element missing and its capture",
        |cx| {
            cx.read_entity(shell, |shell, _| {
                let notes = shell.frame().notes();
                let note = notes.items().first()?;
                (notes.missing(note) && notes.pinned_capture(&note.note).is_some()).then_some(())
            })
        },
    )
    .await;
    if std::env::var_os("CLAST_SHELL_CAPTURE_DIR").is_some() {
        cx.background_executor()
            .timer(Duration::from_millis(300))
            .await;
    }
    capture(&native, "note-missing");
    println!("ok native_picker_queues_a_note_and_draws_its_marker");
    println!("ok opening_a_note_reveals_and_outlines_its_element");
}

/// #955: the Notes panel lists the active tab's notes; another tab's sit
/// in the collapsed Other tabs group, and clicking one goes back to its tab.
async fn notes_follow_the_active_tab(
    cx: &mut AsyncApp,
    window: ShellWindow,
    shell: &Entity<Shell>,
    fixtures: &Fixtures,
    socket: PathBuf,
    runtime: &tokio::runtime::Runtime,
) {
    let chrome = window
        .update(cx, |_, window, _| Retained::<NSView>::from(chrome(window)))
        .unwrap();
    let native = chrome.window().unwrap();
    let opened = |cx: &mut AsyncApp| {
        cx.read_entity(shell, |shell, _| {
            shell.frame().notes().opened().map(str::to_owned)
        })
    };
    // The picker test left its note open; opening it from another tab
    // would close it instead.
    let note = opened(cx).expect("the picker test left a note open");
    click(
        &chrome,
        chrome.bounds().size.width - NOTE_CARD.0,
        NOTE_CARD.1,
    );
    wait_for(cx, "the note to close", |cx| {
        opened(cx).is_none().then_some(())
    })
    .await;
    let (token, first) = cx.read_entity(shell, |shell, _| {
        (
            shell.workspace_token().unwrap().to_owned(),
            shell.frame().active().unwrap().tab.clone(),
        )
    });
    let url = fixtures.url("b");
    let (mut agent, second) = runtime
        .spawn(async move {
            let mut agent = Client::connect(socket, &token).await.unwrap();
            let tab = agent.open_tab(Some(&url)).await.unwrap();
            agent.select_tab(&tab).await.unwrap();
            (agent, tab)
        })
        .await
        .unwrap();
    wait_for(cx, "the second tab to show", |cx| {
        cx.read_entity(shell, |shell, _| {
            let active = shell.frame().active()?;
            (active.tab == second && active.title == "Page B").then_some(())
        })
    })
    .await;
    cx.background_executor()
        .timer(Duration::from_millis(300))
        .await;
    capture(&native, "notes-other-tabs-collapsed");

    let right = chrome.bounds().size.width - NOTE_CARD.0;
    click(&chrome, right, OTHER_TABS_Y);
    cx.background_executor()
        .timer(Duration::from_millis(300))
        .await;
    capture(&native, "notes-other-tabs-expanded");
    click(&chrome, right, OTHER_TABS_CARD_Y);
    wait_for(cx, "the note opens on its own tab", |cx| {
        let active = cx.read_entity(shell, |shell, _| {
            shell.frame().active().map(|tab| tab.tab.clone())
        });
        (active.as_ref() == Some(&first) && opened(cx).as_ref() == Some(&note)).then_some(())
    })
    .await;
    cx.background_executor()
        .timer(Duration::from_millis(300))
        .await;
    capture(&native, "notes-back-on-its-tab");

    let save = chrome.bounds().size.width - 188.;
    edit_note_text(cx, window, &chrome, "Discard this edit").await;
    click_toolbar(
        cx,
        window,
        &chrome,
        (chrome.bounds().size.width - 137., 275.),
    )
    .await;
    edit_note_text(cx, window, &chrome, "Inspect the counter title").await;
    capture_note_state(cx, &native, "note-private-edit").await;
    assert_eq!(
        cx.read_entity(shell, |shell, _| shell.frame().notes().items()[0]
            .text
            .clone()),
        "Check the counter heading"
    );
    click_toolbar(cx, window, &chrome, (save, 275.)).await;
    wait_for(cx, "saving edits the private draft in place", |cx| {
        cx.read_entity(shell, |shell, _| {
            let item = shell.frame().notes().items().first()?;
            (item.note == note
                && item.status == NoteStatus::Draft
                && item.text == "Inspect the counter title")
                .then_some(())
        })
    })
    .await;

    let original = cx.read_entity(shell, |shell, _| {
        shell.frame().notes().pinned_capture(&note).unwrap().clone()
    });
    // No joined agent is here, so the button itself is Copy for Agent (#567).
    type_into_next_menu(&native, &[("s", 1)], "Send 1 from this tab");
    recording_clip::click_button(cx, window, &chrome, "More ways to send notes").await;
    let waiting_revision = wait_for(cx, "sending publishes the draft", |cx| {
        cx.read_entity(shell, |shell, _| {
            let item = shell.frame().notes().items().first()?;
            (item.status == NoteStatus::Open).then_some(item.request_revision?)
        })
    })
    .await;
    capture_note_state(cx, &native, "note-waiting").await;

    edit_note_text(cx, window, &chrome, "Inspect the heading after reload").await;
    capture_note_state(cx, &native, "note-waiting-edit").await;
    let id = note.clone();
    agent = runtime
        .spawn(async move {
            let current = agent.notes().list_notes(false).await.unwrap();
            assert_eq!(current.len(), 1);
            assert_eq!(current[0].note, id);
            assert_eq!(current[0].text, "Inspect the counter title");
            assert_eq!(current[0].request_revision, Some(waiting_revision));
            agent
        })
        .await
        .unwrap();
    recording_clip::click_button(cx, window, &chrome, "Save").await;
    let revision = wait_for(cx, "saving replaces the waiting request", |cx| {
        cx.read_entity(shell, |shell, _| {
            let item = shell.frame().notes().items().first()?;
            (item.note == note
                && item.status == NoteStatus::Open
                && item.text == "Inspect the heading after reload")
                .then_some(item.request_revision?)
        })
    })
    .await;
    assert_eq!(revision, waiting_revision + 1);

    edit_note_text(cx, window, &chrome, "Check the counter button too").await;
    let id = note.clone();
    agent = runtime
        .spawn(async move {
            assert!(
                agent
                    .notes()
                    .acknowledge_note_at(&id, waiting_revision)
                    .await
                    .is_err()
            );
            assert!(
                agent
                    .notes()
                    .answer_note_at(&id, waiting_revision, "Old request")
                    .await
                    .is_err()
            );
            let latest = agent
                .notes()
                .list_notes(false)
                .await
                .unwrap()
                .into_iter()
                .find(|note| note.note == id)
                .unwrap();
            assert_eq!(latest.request_revision, Some(revision));
            assert_eq!(latest.text, "Inspect the heading after reload");
            agent
                .notes()
                .acknowledge_note_at(&id, latest.request_revision.unwrap())
                .await
                .unwrap();
            agent
        })
        .await
        .unwrap();
    wait_for(cx, "the agent picked up the note", |cx| {
        cx.read_entity(shell, |shell, _| {
            (shell.frame().notes().items().first()?.status == NoteStatus::Acknowledged)
                .then_some(())
        })
    })
    .await;
    capture_note_state(cx, &native, "note-edit-pickup").await;
    cx.read_entity(shell, |shell, _| {
        let notes = shell.frame().notes().items();
        assert_eq!(notes.len(), 1, "pickup does not create a follow-up");
        assert_eq!(notes[0].text, "Inspect the heading after reload");
    });
    click_toolbar(cx, window, &chrome, (save, 361.)).await;
    let follow_up = wait_for(
        cx,
        "only the explicit action saves a private follow-up",
        |cx| {
            cx.read_entity(shell, |shell, _| {
                let notes = shell.frame().notes();
                let item = notes.items().iter().find(|item| item.note != note)?;
                (item.status == NoteStatus::Draft
                    && item.text == "Check the counter button too"
                    && item.tab == first.0
                    && notes.pinned_capture(&item.note) == Some(&original))
                .then(|| item.note.clone())
            })
        },
    )
    .await;
    capture_note_state(cx, &native, "note-private-follow-up").await;
    capture_note_state(cx, &native, "note-picked-up").await;
    let id = note.clone();
    agent = runtime
        .spawn(async move {
            assert!(
                agent
                    .notes()
                    .list_notes(false)
                    .await
                    .unwrap()
                    .iter()
                    .all(|note| note.note != follow_up)
            );
            agent
                .notes()
                .answer_note_at(&id, revision, "Removed the counter heading")
                .await
                .unwrap();
            agent
        })
        .await
        .unwrap();
    wait_for(
        cx,
        "the viewport answer appears beside the original",
        |cx| {
            cx.read_entity(shell, |shell, _| {
                let notes = shell.frame().notes();
                let item = notes.items().first()?;
                (item.status == NoteStatus::Answered
                    && item.answer.as_ref()?.element_missing
                    && notes.capture(&note).is_some()
                    && notes.pinned_capture(&note) == Some(&original))
                .then_some(())
            })
        },
    )
    .await;
    capture_note_state(cx, &native, "note-answered").await;
    wait_for_next_frame(cx, window).await;
    recording_clip::click_button_id(cx, window, &chrome, &format!("note-before-{note}")).await;
    wait_for(
        cx,
        "viewport fallback opens both captures without a divider",
        |cx| {
            cx.read_entity(shell, |shell, cx| {
                (shell.note_viewer_label(cx) == Some("Side by side")
                    && shell.note_viewer_zoom(cx).is_some())
                .then_some(())
            })
        },
    )
    .await;
    key(&native, "d", 2, NSEventModifierFlags::empty());
    wait_for_next_frame(cx, window).await;
    assert_eq!(
        cx.read_entity(shell, |shell, cx| shell.note_viewer_label(cx)),
        Some("Side by side")
    );
    capture_note_state(cx, &native, "note-viewer-fallback").await;
    key(&native, "\u{1b}", 53, NSEventModifierFlags::empty());
    wait_for(cx, "close the viewport comparison", |cx| {
        cx.read_entity(shell, |shell, cx| {
            shell.note_viewer_label(cx).is_none().then_some(())
        })
    })
    .await;

    // Reload restores the picked heading. A new answer should pair the
    // current element with the original, even after the viewport fallback.
    // The pin predates the Notes panel opening. Restore that viewport.
    let panel = (chrome.bounds().size.width - NOTES_FROM_RIGHT, TOOLBAR_Y);
    click_toolbar(cx, window, &chrome, panel).await;
    wait_for(cx, "the page fills the window beside the sidebar", |cx| {
        let width = mounted(cx, window)?.frame().size.width;
        (width == chrome.bounds().size.width - SIDEBAR_WIDTH - 2. * PAGE_INSET).then_some(())
    })
    .await;
    let id = note.clone();
    let reload = first.clone();
    agent = runtime
        .spawn(async move {
            agent.reload(&reload).await.unwrap();
            agent
        })
        .await
        .unwrap();
    // Keep the text anchor intact while making the returned image distinct.
    let page = mounted(cx, window).unwrap();
    javascript(
        &page,
        "document.querySelector('h1').style.color = 'teal'; 'ok'",
    )
    .await;
    agent = runtime
        .spawn(async move {
            let item = agent
                .notes()
                .list_notes(false)
                .await
                .unwrap()
                .into_iter()
                .find(|item| item.note == id)
                .unwrap();
            assert_eq!(item.tab, first.0);
            assert_eq!(item.status, NoteStatus::Answered);
            agent
                .notes()
                .answer_note_at(&id, revision, "Restored the counter heading")
                .await
                .unwrap();
            agent
        })
        .await
        .unwrap();
    wait_for(cx, "both element images after reload", |cx| {
        cx.read_entity(shell, |shell, _| {
            let notes = shell.frame().notes();
            let answer = notes.items().first()?.answer.as_ref()?;
            (!answer.element_missing
                && notes.capture(&note)? != &original
                && notes.pinned_capture(&note) == Some(&original))
            .then_some(())
        })
    })
    .await;
    click_toolbar(cx, window, &chrome, panel).await;
    // The card exists only once the reopened panel has narrowed the page.
    wait_for(cx, "the Notes panel narrows the page", |cx| {
        let width = mounted(cx, window)?.frame().size.width;
        (width < chrome.bounds().size.width - SIDEBAR_WIDTH - 2. * PAGE_INSET).then_some(())
    })
    .await;
    capture_note_state(cx, &native, "note-expanded").await;
    click_toolbar(cx, window, &chrome, (right, NOTE_CARD.1)).await;
    wait_for(cx, "close the note for side-by-side previews", |cx| {
        opened(cx).is_none().then_some(())
    })
    .await;
    capture_note_state(cx, &native, "note-paired").await;
    note_captures_open_in_the_viewer(cx, window, shell, &chrome, &native).await;
    assert!(
        opened(cx).is_none(),
        "thumbnail clicks leave the card collapsed"
    );
    let mut agent = note_round_history(cx, window, shell, &note, agent, runtime).await;
    // Pick a plain heading, then remove it while the composer is open.
    let page = mounted(cx, window).unwrap();
    click(
        &chrome,
        chrome.bounds().size.width - PICK_FROM_RIGHT,
        TOOLBAR_Y,
    );
    wait_for(cx, "pick for a text-only note", |cx| {
        cx.read_entity(shell, |shell, _| {
            let frame = shell.frame();
            matches!(
                frame.notes().picker(&frame.active()?.tab),
                Some(PickerState::Picking)
            )
            .then_some(())
        })
    })
    .await;
    let center = javascript(&page, "(() => { const r = document.querySelector('h1').getBoundingClientRect(); return [r.x + 20, r.y + r.height / 2].join(','); })()").await;
    let (x, y) = center.split_once(',').unwrap();
    click(&page, x.parse().unwrap(), y.parse().unwrap());
    wait_for(cx, "second note composer", |cx| {
        field_editor(&native)?;
        cx.read_entity(shell, |shell, _| {
            let frame = shell.frame();
            matches!(
                frame.notes().picker(&frame.active()?.tab),
                Some(PickerState::Picked { .. })
            )
            .then_some(())
        })
    })
    .await;
    javascript(&page, "document.querySelector('h1').remove(); 'ok'").await;
    wait_for(cx, "text-only note editor to receive focus", |_| {
        field_editor(&native)
    })
    .await;
    {
        let mut clipboard = Clipboard::save();
        clipboard.write("The heading disappeared");
        key(&native, "v", 9, NSEventModifierFlags::Command);
    }
    assert_eq!(
        field_editor(&native).unwrap().string().to_string(),
        "The heading disappeared"
    );
    key(&native, "\r", 36, NSEventModifierFlags::Command);
    wait_for(cx, "failed WebKit capture keeps a text-only draft", |cx| {
        cx.read_entity(shell, |shell, _| {
            let notes = shell.frame().notes();
            let item = notes
                .items()
                .iter()
                .find(|item| item.text == "The heading disappeared")?;
            (item.status == NoteStatus::Draft
                && !item.screenshot
                && notes.pinned_capture(&item.note).is_none())
            .then_some(())
        })
    })
    .await;
    println!("ok failed_webkit_capture_keeps_text_only_draft");
    capture_note_state(cx, &native, "note-text-only").await;

    let closing = second.clone();
    runtime
        .spawn(async move { agent.close_tab(&closing).await.unwrap() })
        .await
        .unwrap();
    wait_for(cx, "the second tab to close", |cx| {
        cx.read_entity(shell, |shell, _| {
            shell
                .frame()
                .tabs()
                .iter()
                .all(|tab| tab.tab != second)
                .then_some(())
        })
    })
    .await;
    println!("ok notes_follow_the_active_tab");
}

/// #567: with no agent here, the panel's button is Copy for Agent. The code
/// from its menu hands the tab's draft to a new agent, whose answer shows;
/// while it holds the tab, the button sends.
async fn a_new_agent_gets_the_tabs_notes_with_the_code(
    cx: &mut AsyncApp,
    window: ShellWindow,
    shell: &Entity<Shell>,
    socket: PathBuf,
    runtime: &tokio::runtime::Runtime,
) {
    let chrome = window
        .update(cx, |_, window, _| Retained::<NSView>::from(chrome(window)))
        .unwrap();
    let native = chrome.window().unwrap();
    let content = native.contentView().unwrap();
    let button = |title: &str| {
        let (content, title) = (content.clone(), NSString::from_str(title));
        move |_: &mut AsyncApp| recording_clip::button_frame(&content, &title).map(drop)
    };
    let draft = |cx: &mut AsyncApp| {
        cx.read_entity(shell, |shell, _| {
            let notes = shell.frame().notes();
            let note = notes.items().iter().find(|note| note.text == DRAFT)?;
            Some((note.note.clone(), note.status))
        })
    };
    const DRAFT: &str = "The heading disappeared";
    let (note, status) = draft(cx).expect("the notes test left a draft");
    assert_eq!(status, NoteStatus::Draft);
    wait_for(
        cx,
        "Copy for Agent without an agent",
        button("Copy for Agent"),
    )
    .await;
    capture_note_state(cx, &native, "notes-send-without-an-agent").await;
    // The menu's button stays in a narrow window.
    let size = content.bounds().size;
    native.setContentSize(NSSize::new(480., size.height));
    let arrow = NSString::from_str("More ways to send notes");
    wait_for(cx, "the menu's button inside the narrow window", |_| {
        let (button, window) = (
            recording_clip::button_frame(&content, &arrow)?,
            native.frame(),
        );
        let right = button.origin.x + button.size.width;
        (window.size.width < 500.
            && button.size.width > 15.
            && right <= window.origin.x + window.size.width)
            .then_some(())
    })
    .await;
    capture_note_state(cx, &native, "notes-send-narrow").await;

    let mut clipboard = Clipboard::save();
    clipboard.write("");
    let items = type_into_next_menu(&native, &[("c", 8)], "Copy for Agent");
    recording_clip::click_button(cx, window, &chrome, "More ways to send notes").await;
    let text = wait_for(cx, "the copied code", |_| clipboard.copied_code()).await;
    drop(clipboard);
    native.setContentSize(size);
    wait_for_next_frame(cx, window).await;
    // The note history test left drafts too.
    assert_eq!(items.take(), ["Send 3 from this tab", "Copy for Agent"]);
    let line = text.lines().next().unwrap();
    let code = line.strip_prefix("/clast-browser claim ").unwrap();
    assert_eq!(
        draft(cx).unwrap().1,
        NoteStatus::Draft,
        "copying sends nothing"
    );

    let (code, sent) = (code.to_owned(), note.clone());
    let agent = runtime
        .spawn(async move {
            let mut agent = Client::claim_tab(&socket, &code).await.unwrap();
            let notes = agent.notes().list_notes(false).await.unwrap();
            let item = notes.iter().find(|item| item.note == sent).unwrap();
            assert_eq!(item.text, DRAFT);
            let request = item.request_revision.unwrap();
            let notes = agent.notes();
            notes.acknowledge_note_at(&sent, request).await.unwrap();
            let notes = agent.notes();
            let answer = notes.answer_note_at(&sent, request, "Put it back").await;
            answer.unwrap();
            agent
        })
        .await
        .unwrap();
    wait_for(cx, "the new agent's answer on the card", |cx| {
        (draft(cx)?.1 == NoteStatus::Answered).then_some(())
    })
    .await;
    wait_for(cx, "Send while an agent holds the tab", button("Send")).await;
    let notice = cx.read_entity(shell, |shell, _| shell.notice().map(str::to_owned));
    assert_eq!(
        notice.as_deref(),
        Some(clast_browser_shell::SHARE_CLAIMED),
        "the code is spent and the notes are sent"
    );
    capture_note_state(cx, &native, "notes-send-with-an-agent").await;
    drop(agent);
    println!("ok a_new_agent_gets_the_tabs_notes_with_the_code");
}

fn has_label(node: &NSObject, wanted: &str) -> bool {
    labelled(node, wanted).is_some()
}

fn labelled(node: &NSObject, wanted: &str) -> Option<Retained<NSObject>> {
    // SAFETY: this reads the live AccessKit tree on AppKit's main thread.
    unsafe {
        if node.respondsToSelector(sel!(accessibilityTitle)) {
            let title: Option<Retained<NSString>> = msg_send![node, accessibilityTitle];
            if title.is_some_and(|text| text.to_string() == wanted) {
                return Some(Retained::from(node));
            }
        }
        if !node.respondsToSelector(sel!(accessibilityChildren)) {
            return None;
        }
        let children: Option<Retained<NSArray<NSObject>>> = msg_send![node, accessibilityChildren];
        children?.iter().find_map(|child| labelled(&child, wanted))
    }
}

async fn create_note_group(
    agent: &mut Client,
    url: &str,
    targets: &[&str],
    words: &str,
    screenshot: bool,
) -> (Tab, Vec<String>) {
    let tab = agent.open_tab(Some(url)).await.unwrap();
    agent.select_tab(&tab).await.unwrap();
    let snap = agent.snapshot(&tab).await.unwrap();
    let mut ids = Vec::<String>::new();
    for target in targets {
        let r = snapshot_ref(&snap, &format!("button \"{target}\""));
        let note = if let Some(first) = ids.first() {
            agent
                .notes()
                .create_grouped_note(first, &tab, r, snap.revision, words, screenshot)
                .await
        } else {
            agent
                .notes()
                .create_note(&tab, r, snap.revision, words, screenshot)
                .await
        }
        .unwrap();
        ids.push(note.note);
    }
    agent.notes().send_tab_notes(&tab).await.unwrap();
    (tab, ids)
}

async fn a_group_card_pages_through_separate_notes(
    cx: &mut AsyncApp,
    window: ShellWindow,
    shell: &Entity<Shell>,
    fixtures: &Fixtures,
    socket: PathBuf,
    runtime: &tokio::runtime::Runtime,
) {
    let chrome = window
        .update(cx, |_, window, _| Retained::<NSView>::from(chrome(window)))
        .unwrap();
    let native = chrome.window().unwrap();
    let content = native.contentView().unwrap();
    let size = content.bounds().size;
    let page_width = mounted(cx, window).unwrap().frame().size.width;
    native.setContentSize(NSSize::new(size.width, size.height.max(740.)));
    let (token, previous) = cx.read_entity(shell, |shell, _| {
        (
            shell.workspace_token().unwrap().to_owned(),
            shell.frame().active().unwrap().tab.clone(),
        )
    });
    let url = fixtures.url("note-group");
    let group_url = url.clone();
    let (mut agent, tab, members) = runtime
        .spawn(async move {
            let mut agent = Client::connect(socket, &token).await.unwrap();
            let (tab, members) = create_note_group(
                &mut agent,
                &group_url,
                &["Save", "Archive"],
                "Match the button heights",
                true,
            )
            .await;
            (agent, tab, members)
        })
        .await
        .unwrap();
    let [first, second]: [String; 2] = members.try_into().unwrap();
    wait_for(cx, "both targets are open", |_| {
        (has_label(&content, "○ 2 open") && has_label(&content, &format!("{second}, open")))
            .then_some(())
    })
    .await;
    recording_clip::click_button_id(cx, window, &chrome, &format!("note-member-{second}")).await;
    let opened = |cx: &mut AsyncApp, id: &str| {
        cx.read_entity(shell, |shell, _| {
            (shell.frame().notes().opened() == Some(id)).then_some(())
        })
    };
    wait_for(cx, "paging opens the second target", |cx| {
        opened(cx, &second)
    })
    .await;
    let id = second.clone();
    let fixed = tab.clone();
    agent = runtime
        .spawn(async move {
            let note = agent
                .notes()
                .list_notes(false)
                .await
                .unwrap()
                .into_iter()
                .find(|note| note.note == id)
                .unwrap();
            let request = note.request_revision.unwrap();
            agent
                .notes()
                .acknowledge_note_at(&id, request)
                .await
                .unwrap();
            let snap = agent.snapshot(&fixed).await.unwrap();
            agent
                .click(&fixed, snapshot_ref(&snap, "button \"Fix heights\""))
                .await
                .unwrap();
            agent
                .notes()
                .answer_note_at(&id, request, "The buttons are now 44 px high.")
                .await
                .unwrap();
            agent
        })
        .await
        .unwrap();
    wait_for(
        cx,
        "coverage shows the answer and the remaining open target",
        |cx| {
            let pair = cx.read_entity(shell, |shell, _| {
                let notes = shell.frame().notes();
                notes.pinned_capture(&second).is_some() && notes.capture(&second).is_some()
            });
            (pair && has_label(&content, "● 1 answered · ○ 1 open")).then_some(())
        },
    )
    .await;
    recording_clip::click_button_id(cx, window, &chrome, &format!("note-member-{first}")).await;
    wait_for(
        cx,
        "the first member is shown with the second answered",
        |cx| {
            (opened(cx, &first).is_some() && has_label(&content, &format!("{second}, answered")))
                .then_some(())
        },
    )
    .await;
    capture_note_state(cx, &native, "note-group-card").await;

    recording_clip::click_button_id(cx, window, &chrome, &format!("note-member-{second}")).await;
    wait_for(cx, "the answered member is shown", |cx| opened(cx, &second)).await;
    recording_clip::click_button(cx, window, &chrome, "Resolve").await;
    wait_for(cx, "only the shown member is resolved", |cx| {
        let expected = cx.read_entity(shell, |shell, _| {
            let notes = shell.frame().notes();
            let status = |id: &str| {
                notes
                    .items()
                    .iter()
                    .find(|note| note.note == id)
                    .map(|note| note.status)
            };
            status(&first) == Some(NoteStatus::Open)
                && status(&second) == Some(NoteStatus::Resolved)
        });
        (expected
            && has_label(&content, "○ 1 open · ✓ 1 resolved")
            && has_label(&content, &format!("{second}, resolved")))
        .then_some(())
    })
    .await;
    capture_note_state(cx, &native, "note-group-card-resolved").await;
    let shared = tab.clone();
    let (mut agent, separate) = runtime
        .spawn(async move {
            let snap = agent.snapshot(&shared).await.unwrap();
            let separate = agent
                .notes()
                .create_note(
                    &shared,
                    snapshot_ref(&snap, "button \"Archive\""),
                    snap.revision,
                    "Check the label too",
                    false,
                )
                .await
                .unwrap();
            agent.notes().send_tab_notes(&shared).await.unwrap();
            (agent, separate.note)
        })
        .await
        .unwrap();
    wait_for(cx, "the chooser offers the independent note", |_| {
        has_label(&content, "Also on this element:")
            .then(|| recording_clip::button_frame(&content, &NSString::from_str(&separate)))
            .flatten()
    })
    .await;
    capture_note_state(cx, &native, "note-shared-element").await;
    recording_clip::click_button(cx, window, &chrome, &separate).await;
    wait_for(cx, "the chooser opens the independent note", |cx| {
        opened(cx, &separate)
    })
    .await;

    native.setContentSize(NSSize::new(size.width.min(660.), size.height.max(740.)));
    let (mut agent, many_tab, many) = runtime
        .spawn(async move {
            let (tab, members) = create_note_group(
                &mut agent,
                &url,
                &[
                    "Save",
                    "Delete",
                    "Fix heights",
                    "Collapse it",
                    "Expand it",
                    "Archive",
                ],
                "Review all six controls",
                false,
            )
            .await;
            (agent, tab, members)
        })
        .await
        .unwrap();
    let last = &many[5];
    let page = wait_for(
        cx,
        "the six-member group's markers and wrapped buttons",
        |cx| {
            let first = recording_clip::button_frame(
                &content,
                &NSString::from_str(&format!("{}, open", many[0])),
            )?;
            let last = recording_clip::button_frame(
                &content,
                &NSString::from_str(&format!("{last}, open")),
            )?;
            let page = mounted(cx, window).filter(|page| has_marker_overlay(page))?;
            ((first.origin.y - last.origin.y).abs() > 5.).then_some(page)
        },
    )
    .await;
    assert_eq!(
        javascript(
            &page,
            "document.getElementById('archive').remove(); 'removed'"
        )
        .await,
        "removed"
    );
    wait_for(cx, "the removed member is counted as missing", |_| {
        (has_label(&content, "○ 5 open · ! 1 missing")
            && has_label(&content, &format!("{last}, element missing")))
        .then_some(())
    })
    .await;
    capture_note_state(cx, &native, "note-group-many").await;
    let return_to = previous.clone();
    runtime
        .spawn(async move {
            agent.select_tab(&return_to).await.unwrap();
            agent.close_tab(&many_tab).await.unwrap();
            agent.close_tab(&tab).await.unwrap();
        })
        .await
        .unwrap();
    native.setContentSize(size);
    wait_for(cx, "restore the previous tab and window size", |cx| {
        let active = cx.read_entity(shell, |shell, _| {
            shell.frame().active().map(|tab| tab.tab.clone())
        });
        let width = mounted(cx, window)?.frame().size.width;
        (active.as_ref() == Some(&previous)
            && content.bounds().size == size
            && (width - page_width).abs() < 1.)
            .then_some(())
    })
    .await;
    println!("ok a_group_card_pages_through_separate_notes");
}

async fn link_sent_notes_in_the_panel(
    cx: &mut AsyncApp,
    window: ShellWindow,
    shell: &Entity<Shell>,
    fixtures: &Fixtures,
    socket: PathBuf,
    runtime: &tokio::runtime::Runtime,
) {
    let chrome = window
        .update(cx, |_, window, _| Retained::<NSView>::from(chrome(window)))
        .unwrap();
    let native = chrome.window().unwrap();
    let content = native.contentView().unwrap();
    let size = content.bounds().size;
    let previous_page = mounted(cx, window).unwrap();
    let page_width = previous_page.frame().size.width;
    native.setContentSize(NSSize::new(size.width.max(1000.), size.height.max(740.)));
    let (token, previous) = cx.read_entity(shell, |shell, _| {
        (
            shell.workspace_token().unwrap().to_owned(),
            shell.frame().active().unwrap().tab.clone(),
        )
    });
    let url = fixtures.url("note-group.html");
    let agent_socket = socket.clone();
    let agent_token = token.clone();
    let (mut agent, tab, sent) = runtime
        .spawn(async move {
            let mut agent = Client::connect(&agent_socket, &agent_token).await.unwrap();
            let tab = agent.open_tab(Some(&url)).await.unwrap();
            agent.select_tab(&tab).await.unwrap();
            let snap = agent.snapshot(&tab).await.unwrap();
            for (name, words) in [
                ("Save", "Make Save taller"),
                ("Archive", "Align Archive with Save"),
                ("Save", "Keep the Save label"),
            ] {
                let target = snapshot_ref(&snap, &format!("button \"{name}\""));
                agent
                    .notes()
                    .create_note(&tab, target, snap.revision, words, true)
                    .await
                    .unwrap();
            }
            let sent = agent.notes().send_tab_notes(&tab).await.unwrap();
            (agent, tab, sent)
        })
        .await
        .unwrap();
    let [save, archive, separate]: [_; 3] = sent.try_into().unwrap();
    wait_for(cx, "the linking tab shows three waiting notes", |cx| {
        cx.read_entity(shell, |shell, _| {
            let frame = shell.frame();
            let waiting = frame
                .notes()
                .items()
                .iter()
                .filter(|note| note.tab == tab.0 && note.status == NoteStatus::Open)
                .count();
            (frame.active()?.tab == tab && waiting == 3).then_some(())
        })
    })
    .await;
    let panel_was_hidden = wait_for(cx, "Notes is available on the linking tab", |_| {
        buttons::find_button(&content, true, &|title| {
            title == "Show notes" || title == "Hide notes"
        })
        .map(|_| buttons::find_button(&content, true, &|title| title == "Show notes").is_some())
    })
    .await;
    if panel_was_hidden {
        recording_clip::click_button(cx, window, &chrome, "Show notes").await;
    }
    capture_note_state(cx, &native, "note-link-offer").await;
    recording_clip::click_button_id(cx, window, &chrome, &format!("note-link-{}", archive.note))
        .await;
    recording_clip::click_button(
        cx,
        window,
        &chrome,
        &format!("Link {}, Save button: Keep the Save label", separate.note),
    )
    .await;
    capture_note_state(cx, &native, "note-link-choosing").await;

    if std::env::var_os("CLAST_SHELL_CAPTURE_DIR").is_some() {
        let wide = content.bounds().size;
        // The panel takes up to 42% of the page row inside the sidebar and insets.
        native.setContentSize(NSSize::new(
            SIDEBAR_WIDTH + 2. * PAGE_INSET + 600.,
            wide.height,
        ));
        capture_note_state(cx, &native, "note-link-narrow").await;
        native.setContentSize(wide);
    }
    wait_for_next_frame(cx, window).await;
    let confirm = wait_for(cx, "Link 2 notes takes a click", |_| {
        buttons::find_button(&content, true, &|title| title == "Link 2 notes")
    })
    .await;
    let id = separate.note.clone();
    // Let the service resolve the note before the window can consume the event.
    // Deliver the click against the last drawn chooser to exercise the refusal.
    agent = runtime.block_on(async move {
        tokio::time::timeout(Duration::from_secs(5), agent.notes().resolve_note(&id))
            .await
            .unwrap()
            .unwrap();
        agent
    });
    recording_clip::click_screen_frame(&chrome, confirm);
    let refusal = format!(
        "Note {} is resolved; only notes awaiting an answer can be linked",
        separate.note
    );
    wait_for(cx, "the service refusal stays in the chooser", |_| {
        (has_label(&content, &refusal) && has_label(&content, "1 selected")).then_some(())
    })
    .await;
    capture_note_state(cx, &native, "note-link-refused").await;
    recording_clip::click_button(
        cx,
        window,
        &chrome,
        &format!("Link {}, Save button: Make Save taller", save.note),
    )
    .await;
    recording_clip::click_button_id(cx, window, &chrome, "notes-link-confirm").await;
    let opened = |cx: &mut AsyncApp, id: &str| {
        cx.read_entity(shell, |shell, _| {
            (shell.frame().notes().opened() == Some(id)).then_some(())
        })
    };
    wait_for(cx, "the new group opens on the starting member", |cx| {
        (opened(cx, &archive.note).is_some()
            && has_label(&content, &format!("{}, open", save.note)))
        .then_some(())
    })
    .await;
    let members = [&save, &archive].map(|note| (note.note.clone(), note.request_revision.unwrap()));
    let fix_tab = tab.clone();
    let separate_id = separate.note.clone();
    agent = runtime
        .spawn(async move {
            agent.notes().reopen_note(&separate_id).await.unwrap();
            let snap = agent.snapshot(&fix_tab).await.unwrap();
            agent
                .click(&fix_tab, snapshot_ref(&snap, "button \"Fix heights\""))
                .await
                .unwrap();
            // As the MCP server does for one `note_answer` with both.
            let mut reader = Client::connect(&socket, &token).await.unwrap();
            for (note, request) in &members {
                let notes = reader.notes();
                notes.acknowledge_note_at(note, *request).await.unwrap();
            }
            for (note, request) in &members {
                let text = "The heights match now.";
                let notes = reader.notes();
                notes.answer_note_once(note, *request, text).await.unwrap();
            }
            agent
        })
        .await
        .unwrap();
    wait_for(cx, "both linked members have answers and pictures", |cx| {
        cx.read_entity(shell, |shell, _| {
            let notes = shell.frame().notes();
            [&save, &archive]
                .iter()
                .all(|member| {
                    notes.pinned_capture(&member.note).is_some()
                        && notes.capture(&member.note).is_some()
                        && notes.items().iter().any(|note| {
                            note.note == member.note
                                && note.text == member.text
                                && note
                                    .answer
                                    .as_ref()
                                    .is_some_and(|answer| answer.text == "The heights match now.")
                        })
                })
                .then_some(())
        })
    })
    .await;
    let picture_shown = |id: &str| {
        ["before", "after"].into_iter().all(|kind| {
            buttons::find_button_by(&content, false, true, &|value| {
                value == format!("note-{kind}-{id}")
            })
            .is_some()
        })
    };
    wait_for(cx, "the starting member shows both pictures", |_| {
        picture_shown(&archive.note).then_some(())
    })
    .await;
    capture_note_state(cx, &native, "note-link-card").await;
    recording_clip::click_button_id(cx, window, &chrome, &format!("note-member-{}", save.note))
        .await;
    wait_for(cx, "the Save member shows its own pictures", |cx| {
        (opened(cx, &save.note).is_some()
            && picture_shown(&save.note)
            && !picture_shown(&archive.note))
        .then_some(())
    })
    .await;
    recording_clip::click_button_id(cx, window, &chrome, &format!("note-unlink-{}", save.note))
        .await;
    wait_for(
        cx,
        "unlinking dissolves the group and keeps both answers",
        |cx| {
            cx.read_entity(shell, |shell, _| {
                let notes = shell.frame().notes();
                [&save, &archive, &separate]
                    .iter()
                    .all(|member| {
                        notes.items().iter().any(|note| {
                            note.note == member.note
                                && note.group.is_none()
                                && note.status
                                    == if member.note == separate.note {
                                        NoteStatus::Open
                                    } else {
                                        NoteStatus::Answered
                                    }
                        })
                    })
                    .then_some(())
            })
        },
    )
    .await;
    if panel_was_hidden {
        recording_clip::click_button(cx, window, &chrome, "Hide notes").await;
    }
    let return_to = previous.clone();
    runtime
        .spawn(async move {
            agent.select_tab(&return_to).await.unwrap();
            agent.close_tab(&tab).await.unwrap();
        })
        .await
        .unwrap();
    native.setContentSize(size);
    wait_for(
        cx,
        "the linking fixture closes and the previous tab returns",
        |cx| {
            let active = cx.read_entity(shell, |shell, _| {
                shell.frame().active().map(|tab| tab.tab.clone())
            });
            (active.as_ref() == Some(&previous)
                && content.bounds().size == size
                && mounted(cx, window).as_ref() == Some(&previous_page)
                && (previous_page.frame().size.width - page_width).abs() < 1.)
                .then_some(())
        },
    )
    .await;
    println!("ok link_sent_notes_in_the_panel");
}

async fn note_captures_open_in_the_viewer(
    cx: &mut AsyncApp,
    window: ShellWindow,
    shell: &Entity<Shell>,
    chrome: &NSView,
    native: &NSWindow,
) {
    let width = chrome.bounds().size.width;
    let label = |cx: &mut AsyncApp| cx.read_entity(shell, |shell, cx| shell.note_viewer_label(cx));
    let zoom = |cx: &mut AsyncApp| cx.read_entity(shell, |shell, cx| shell.note_viewer_zoom(cx));
    let plain = NSEventModifierFlags::empty();
    let arrow = NSEventModifierFlags::Function | NSEventModifierFlags::NumericPad;
    let page = mounted(cx, window).unwrap();
    javascript(&page, "window.viewerClicks = 0; document.addEventListener('click', () => window.viewerClicks++); 'ok'").await;

    wait_for_next_frame(cx, window).await;
    recording_clip::click_button(cx, window, chrome, "View Original capture").await;
    let fit = wait_for(cx, "the Original thumbnail to open Before at Fit", |cx| {
        let fit = zoom(cx)?;
        (label(cx) == Some("Before")).then_some(fit)
    })
    .await;
    capture_note_state(cx, native, "note-viewer-before").await;
    wait_for(cx, "WebKit is covered by the viewer", |_| {
        page.isHiddenOrHasHiddenAncestor().then_some(())
    })
    .await;
    click(chrome, width / 2., 300.);
    assert_eq!(javascript(&page, "String(window.viewerClicks)").await, "0");

    click(chrome, width - 210., 26.);
    wait_for(cx, "Actual size button", |cx| {
        (zoom(cx)? == 1.).then_some(())
    })
    .await;
    key(native, "l", 37, NSEventModifierFlags::Command);
    key(native, "+", 69, NSEventModifierFlags::NumericPad);
    let enlarged = wait_for(cx, "+ to zoom in", |cx| {
        let zoom = zoom(cx)?;
        (zoom > 1.).then_some(zoom)
    })
    .await;
    key(native, "-", 78, NSEventModifierFlags::NumericPad);
    wait_for(cx, "- to zoom out", |cx| {
        (zoom(cx)? < enlarged).then_some(())
    })
    .await;
    key(native, "0", 29, plain);
    wait_for(cx, "0 to restore the fit scale", |cx| {
        ((zoom(cx)? - fit).abs() < 0.001).then_some(())
    })
    .await;
    key(native, "+", 69, NSEventModifierFlags::NumericPad);
    wait_for(cx, "zoom beyond the fitted image", |cx| {
        (zoom(cx)? > fit).then_some(())
    })
    .await;
    capture_note_state(cx, native, "note-viewer-zoomed").await;

    key(native, "\u{f703}", 124, arrow);
    wait_for(cx, "Right Arrow to switch to After", |cx| {
        (label(cx) == Some("After") && zoom(cx).is_some()).then_some(())
    })
    .await;
    capture_note_state(cx, native, "note-viewer-after").await;
    key(native, "s", 1, plain);
    wait_for(cx, "both captures appear side by side", |cx| {
        (label(cx) == Some("Side by side") && zoom(cx).is_some()).then_some(())
    })
    .await;
    capture_note_state(cx, native, "note-viewer-side").await;
    let split = |cx: &mut AsyncApp| cx.read_entity(shell, |shell, cx| shell.note_viewer_split(cx));
    key(native, "d", 2, plain);
    wait_for(cx, "aligned captures open at the midpoint", |cx| {
        (split(cx) == Some(0.5)).then_some(())
    })
    .await;
    wait_for_next_frame(cx, window).await;
    let y = chrome.bounds().size.height / 2.;
    drag(chrome, (width / 2., y), (width * 0.35, y));
    wait_for(cx, "drag moves the divider", |cx| {
        ((split(cx)? - 0.35).abs() < 0.01).then_some(())
    })
    .await;
    capture_note_state(cx, native, "note-viewer-divider").await;

    // The grip follows the pointer's height along the line, grows as the
    // pointer approaches and grows again while pressed.
    let line = width * 0.35;
    let grip = |cx: &mut AsyncApp| cx.read_entity(shell, |shell, cx| shell.note_viewer_grip(cx));
    let settle = async |cx: &mut AsyncApp, what: &str, y: f64, scale: f32| {
        // The stage starts below the viewer's 52-point title bar.
        let y = (y - 52.) as f32;
        wait_for(cx, what, |cx| {
            let (at, size) = grip(cx)?;
            ((at - y).abs() < 0.5 && (size - scale).abs() < 0.01).then_some(())
        })
        .await;
    };
    let input = |cx: &mut AsyncApp, event: PlatformInput| {
        window
            .update(cx, |_, window, cx| {
                window.dispatch_event(event, cx);
            })
            .unwrap();
    };
    let at = |x: f64, y: f64| point(px(x as f32), px(y as f32));
    let moved = |x: f64, y: f64, pressed_button| {
        PlatformInput::MouseMove(MouseMoveEvent {
            position: at(x, y),
            pressed_button,
            modifiers: Default::default(),
        })
    };
    input(cx, moved(line + 200., 200., None));
    settle(cx, "the grip follows the pointer at rest size", 200., 1.).await;
    input(cx, moved(line + 4., 260., None));
    settle(cx, "the grip grows under the pointer", 260., 1.15).await;
    capture_note_state(cx, native, "note-viewer-grip-hover").await;
    input(
        cx,
        PlatformInput::MouseDown(MouseDownEvent {
            button: MouseButton::Left,
            position: at(line + 4., 260.),
            modifiers: Default::default(),
            click_count: 1,
            first_mouse: false,
        }),
    );
    settle(cx, "a pressed grip grows again", 260., 1.25).await;
    capture_note_state(cx, native, "note-viewer-grip-pressed").await;
    input(cx, moved(line + 4., 320., Some(MouseButton::Left)));
    settle(cx, "a held grip follows the pointer", 320., 1.25).await;
    input(
        cx,
        PlatformInput::MouseUp(MouseUpEvent {
            button: MouseButton::Left,
            position: at(line + 4., 320.),
            modifiers: Default::default(),
            click_count: 1,
        }),
    );
    input(cx, moved(line + 4., 320., None));
    settle(cx, "a released grip returns to its hover size", 320., 1.15).await;
    assert!(
        (split(cx).unwrap() - 0.35).abs() < 0.01,
        "pressing in place keeps the split"
    );

    let fitted = zoom(cx).unwrap();
    key(native, "+", 69, NSEventModifierFlags::NumericPad);
    wait_for(cx, "both captures zoom around their common center", |cx| {
        (zoom(cx)? > fitted).then_some(())
    })
    .await;
    wait_for_next_frame(cx, window).await;
    drag(chrome, (width / 2., y), (width / 2. + 38., y));
    wait_for_next_frame(cx, window).await;
    assert!((split(cx).unwrap() - 0.35).abs() < 0.01);
    capture_note_state(cx, native, "note-viewer-pan").await;
    key(native, "\u{f729}", 115, arrow);
    wait_for(cx, "Home shows all of After", |cx| {
        (split(cx) == Some(0.)).then_some(())
    })
    .await;
    key(native, "\u{f703}", 124, arrow);
    wait_for(cx, "Right Arrow reveals Before", |cx| {
        (split(cx) == Some(0.05)).then_some(())
    })
    .await;
    key(native, "\u{f72b}", 119, arrow);
    wait_for(cx, "End shows all of Before", |cx| {
        (split(cx) == Some(1.)).then_some(())
    })
    .await;
    key(native, "\u{f702}", 123, arrow);
    wait_for(cx, "Left Arrow reveals After", |cx| {
        (split(cx) == Some(0.95)).then_some(())
    })
    .await;
    key(native, "a", 0, plain);
    wait_for(cx, "return to After", |cx| {
        (label(cx) == Some("After")).then_some(())
    })
    .await;
    key(native, "\u{f702}", 123, arrow);
    wait_for(cx, "Left Arrow to switch back to Before", |cx| {
        (label(cx) == Some("Before")).then_some(())
    })
    .await;
    key(native, "\u{1b}", 53, plain);
    wait_for(cx, "Escape to dismiss the viewer", |cx| {
        label(cx).is_none().then_some(())
    })
    .await;

    wait_for_next_frame(cx, window).await;
    key(native, "\r", 36, plain);
    wait_for(cx, "Enter to reopen the Original thumbnail", |cx| {
        (label(cx) == Some("Before")).then_some(())
    })
    .await;
    wait_for_next_frame(cx, window).await;
    key(native, "\u{1b}", 53, plain);
    wait_for_next_frame(cx, window).await;
    key(native, "\t", 48, plain);
    wait_for_next_frame(cx, window).await;
    key(native, "\r", 36, plain);
    wait_for(cx, "Tab and Enter to open Returned", |cx| {
        (label(cx) == Some("After")).then_some(())
    })
    .await;
    wait_for_next_frame(cx, window).await;
    key(native, "\u{1b}", 53, plain);
    wait_for_next_frame(cx, window).await;
    recording_clip::click_button(cx, window, chrome, "View Returned capture").await;
    wait_for(cx, "the Returned thumbnail to open After", |cx| {
        (label(cx) == Some("After") && zoom(cx).is_some()).then_some(())
    })
    .await;
    key(native, "\u{1b}", 53, plain);
    wait_for(cx, "Escape to dismiss the reopened viewer", |cx| {
        label(cx).is_none().then_some(())
    })
    .await;

    wait_for_next_frame(cx, window).await;
    key(native, "\r", 36, plain);
    wait_for(cx, "Enter to reopen the focused Returned thumbnail", |cx| {
        (label(cx) == Some("After")).then_some(())
    })
    .await;
    wait_for_next_frame(cx, window).await;
    key(native, "\u{1b}", 53, plain);
    wait_for(cx, "Escape to close the keyboard-opened viewer", |cx| {
        label(cx).is_none().then_some(())
    })
    .await;
    wait_for_next_frame(cx, window).await;
    assert!(!page.isHiddenOrHasHiddenAncestor());
    println!("ok note_captures_open_in_the_viewer");
}

async fn note_round_history(
    cx: &mut AsyncApp,
    window: ShellWindow,
    shell: &Entity<Shell>,
    id: &str,
    mut agent: Client,
    runtime: &tokio::runtime::Runtime,
) -> Client {
    let chrome = window
        .update(cx, |_, window, _| Retained::<NSView>::from(chrome(window)))
        .unwrap();
    let native = chrome.window().unwrap();
    let right = chrome.bounds().size.width;
    // Keep the composer in view without scrolling when its input takes focus.
    let size = chrome.bounds().size;
    native.setContentSize(NSSize::new(right, 700.));
    wait_for_next_frame(cx, window).await;
    let select_note = |cx: &mut AsyncApp| {
        cx.read_entity(shell, |shell, _| {
            let notes = shell.frame().notes();
            notes
                .items()
                .iter()
                .find(|note| note.note == id)
                .unwrap()
                .clone()
        })
    };
    let first = select_note(cx);
    let (pin, first_png) = cx.read_entity(shell, |shell, _| {
        let notes = shell.frame().notes();
        (
            notes.pinned_capture(id).unwrap().clone(),
            notes.capture(id).unwrap().clone(),
        )
    });
    assert_eq!(first.round, Some(1));
    assert_eq!(first.text, "Inspect the heading after reload");
    assert_eq!(
        first.answer.as_ref().unwrap().text,
        "Restored the counter heading"
    );
    assert!(first.history.is_empty());

    let reply = "Check the heading color";
    type_note_reply(cx, window, &chrome, reply).await;
    capture_note_state(cx, &native, "note-history-private-reply").await;
    assert_eq!(select_note(cx), first);
    let observed = first.clone();
    agent = runtime
        .spawn(async move {
            assert_eq!(agent.notes().list_notes(false).await.unwrap(), [observed]);
            agent
        })
        .await
        .unwrap();

    reply_picks_again(cx, window, shell, id, &chrome).await;

    recording_clip::click_button(cx, window, &chrome, "Send").await;
    let pending = wait_for(cx, "sending the reply opens round two", |cx| {
        let note = select_note(cx);
        (note.round == Some(2) && note.status == NoteStatus::Open && note.text == reply)
            .then_some(note)
    })
    .await;
    assert_eq!(pending.pick, None);
    assert!(pending.answer.is_none());
    assert_eq!(pending.history.len(), 1);
    assert_eq!(pending.history[0].round, 1);
    assert_eq!(pending.history[0].text, first.text);
    assert_eq!(pending.history[0].answer, first.answer);
    assert!(pending.history[0].screenshot);
    assert!(pending.request_revision > first.request_revision);
    capture_note_state(cx, &native, "note-history-waiting").await;

    let page = mounted(cx, window).unwrap();
    javascript(
        &page,
        "document.querySelector('h1').style.color = 'purple'; 'ok'",
    )
    .await;
    // Only the person is told that no agent has it.
    let mut request = pending.clone();
    assert!(std::mem::take(&mut request.unreached));
    agent = runtime
        .spawn(async move {
            let current = agent.notes().list_notes(false).await.unwrap();
            assert_eq!(current, std::slice::from_ref(&request));
            let revision = request.request_revision.unwrap();
            agent
                .notes()
                .acknowledge_note_at(&request.note, revision)
                .await
                .unwrap();
            agent
                .notes()
                .answer_note_at(&request.note, revision, "Confirmed the purple heading")
                .await
                .unwrap();
            agent
        })
        .await
        .unwrap();
    let (answered, second_png) = wait_for(cx, "the second round answer and its capture", |cx| {
        let note = select_note(cx);
        let answer = note.answer.as_ref()?;
        let png = cx.read_entity(shell, |shell, _| shell.frame().notes().capture(id).cloned())?;
        (note.status == NoteStatus::Answered && answer.text == "Confirmed the purple heading")
            .then_some((note, png))
    })
    .await;
    assert_ne!(second_png, first_png);
    capture_note_state(cx, &native, "note-history-answered").await;

    let new_text = "Check the counter button separately";
    type_note_reply(cx, window, &chrome, new_text).await;
    capture_note_state(cx, &native, "note-history-new-note-option").await;
    recording_clip::click_button(cx, window, &chrome, "New note").await;
    wait_for(
        cx,
        "New note saves the reply as a linked private note",
        |cx| {
            cx.read_entity(shell, |shell, _| {
                let notes = shell.frame().notes();
                let draft = notes.items().iter().find(|note| note.text == new_text)?;
                (draft.status == NoteStatus::Draft
                    && draft.linked_to.as_deref() == Some(id)
                    && notes.pinned_capture(&draft.note) == Some(&pin))
                .then_some(())
            })
        },
    )
    .await;
    assert_eq!(select_note(cx), answered);
    capture_note_state(cx, &native, "note-history-linked-draft").await;
    agent = runtime
        .spawn(async move {
            assert_eq!(agent.notes().list_notes(false).await.unwrap(), [answered]);
            agent
        })
        .await
        .unwrap();

    recording_clip::click_button(cx, window, &chrome, "Resolve").await;
    wait_for(cx, "the second round resolves", |cx| {
        (select_note(cx).status == NoteStatus::Resolved).then_some(())
    })
    .await;
    recording_clip::click_button(cx, window, &chrome, "Reopen").await;
    let reopened = wait_for(
        cx,
        "reopening starts round three with the current request",
        |cx| {
            let note = select_note(cx);
            (note.round == Some(3) && note.status == NoteStatus::Open).then_some(note)
        },
    )
    .await;
    assert_eq!(reopened.text, reply);
    assert_eq!(reopened.history.len(), 2);
    assert_eq!(reopened.history[0], pending.history[0]);
    assert_eq!(reopened.history[1].round, 2);
    assert_eq!(reopened.history[1].text, reply);
    assert_eq!(
        reopened.history[1].answer.as_ref().unwrap().text,
        "Confirmed the purple heading"
    );
    assert_eq!(reopened.answer, reopened.history[1].answer);

    capture_note_state(cx, &native, "note-history-reopened").await;
    recording_clip::click_button(cx, window, &chrome, "Show history").await;
    capture_note_state(cx, &native, "note-history-before-load").await;
    for (round, png) in [(1, first_png), (2, second_png)] {
        recording_clip::click_button(cx, window, &chrome, "Load capture").await;
        wait_for(cx, "the archive loaded with its original bytes", |cx| {
            cx.read_entity(shell, |shell, _| {
                (shell.frame().notes().archived_capture(id, round) == Some(&png)).then_some(())
            })
        })
        .await;
        capture_note_state(cx, &native, &format!("note-history-round-{round}-loaded")).await;
        recording_clip::click_button_id(cx, window, &chrome, &format!("note-round-{id}-{round}"))
            .await;
        // The first answer predates the resize. The second keeps the same
        // heading but has a different viewport, even when its PNG fits.
        let initial = if round == 1 { "After" } else { "Side by side" };
        wait_for(cx, "the archived pair uses its own framing", |cx| {
            cx.read_entity(shell, |shell, cx| {
                (shell.note_viewer_label(cx) == Some(initial)
                    && shell.note_viewer_zoom(cx).is_some())
                .then_some(())
            })
        })
        .await;
        key(&native, "d", 2, NSEventModifierFlags::empty());
        wait_for_next_frame(cx, window).await;
        let comparison = if round == 1 {
            "Divider"
        } else {
            "Side by side"
        };
        wait_for(cx, "only the aligned archive enables Divider", |cx| {
            cx.read_entity(shell, |shell, cx| {
                (shell.note_viewer_label(cx) == Some(comparison)
                    && shell.note_viewer_zoom(cx).is_some())
                .then_some(())
            })
        })
        .await;
        capture_note_state(
            cx,
            &native,
            &format!("note-history-round-{round}-comparison"),
        )
        .await;
        key(&native, "a", 0, NSEventModifierFlags::empty());
        wait_for(cx, "the archived image opens in the viewer", |cx| {
            cx.read_entity(shell, |shell, cx| {
                (shell.note_viewer_label(cx) == Some("After")
                    && shell.note_viewer_zoom(cx).is_some())
                .then_some(())
            })
        })
        .await;
        capture_note_state(cx, &native, &format!("note-history-round-{round}-image")).await;
        key(&native, "\u{1b}", 53, NSEventModifierFlags::empty());
        wait_for(cx, "Escape closes the archived image", |cx| {
            cx.read_entity(shell, |shell, cx| {
                shell.note_viewer_label(cx).is_none().then_some(())
            })
        })
        .await;
    }
    capture_note_state(cx, &native, "note-history-expanded").await;
    recording_clip::click_button(cx, window, &chrome, "Hide history").await;
    native.setContentSize(size);
    wait_for_next_frame(cx, window).await;
    println!("ok note_round_history");
    agent
}

/// #357: the reply shows a menu that was open at the pick, until the person
/// removes the pick.
async fn reply_picks_again(
    cx: &mut AsyncApp,
    window: ShellWindow,
    shell: &Entity<Shell>,
    id: &str,
    chrome: &NSView,
) {
    let native = chrome.window().unwrap();
    let page = mounted(cx, window).unwrap();
    javascript(
        &page,
        "(() => { const menu = document.createElement('div'); menu.id = 'menu'; \
         menu.setAttribute('role', 'menu'); menu.tabIndex = -1; menu.textContent = 'Archive'; \
         menu.style = 'position:fixed;left:20px;top:300px;width:200px;height:80px;background:#207b7b'; \
         menu.addEventListener('focusout', () => { menu.hidden = true; }); \
         document.body.append(menu); return 'ok'; })()",
    )
    .await;
    let repick = |cx: &mut AsyncApp| {
        cx.read_entity(shell, |shell, _| shell.frame().notes().repick(id).cloned())
    };
    let shortcut = NSEventModifierFlags::Command | NSEventModifierFlags::Option;
    native.makeFirstResponder(Some(&page));
    javascript(&page, "document.querySelector('#menu').focus(); 'ok'").await;

    // Escape ends the pick alone: the reply and its words stay.
    key(&native, "p", 35, shortcut);
    wait_for(cx, "the shortcut picks again", |cx| {
        repick(cx).filter(|repick| repick.picking)
    })
    .await;
    capture_note_state(cx, &native, "note-pick-again-picking").await;
    key(&native, "\u{1b}", 53, NSEventModifierFlags::empty());
    wait_for(cx, "Escape ends the second pick", |cx| {
        repick(cx).filter(|repick| !repick.picking)
    })
    .await;
    wait_for(cx, "the reply gets the keys back", |_| {
        (!page_has_focus(&page)).then_some(())
    })
    .await;

    native.makeFirstResponder(Some(&page));
    javascript(
        &page,
        "document.querySelector('#menu').hidden = false; document.querySelector('#menu').focus(); 'ok'",
    )
    .await;
    key(&native, "p", 35, shortcut);
    wait_for(cx, "the pick over an open menu", |cx| {
        repick(cx).filter(|repick| repick.picking)
    })
    .await;
    let hidden = "String(document.querySelector('#menu').hidden)";
    assert_eq!(javascript(&page, hidden).await, "false");
    click(&page, 100., 340.);
    let picked = wait_for(cx, "the picture of the menu", |cx| repick(cx)?.picked).await;
    assert!(picked.element.text.contains("Archive"), "{picked:?}");
    let png = cx.read_entity(shell, |shell, _| {
        let notes = shell.frame().notes();
        notes.picked_capture(id, picked.pick).unwrap().clone()
    });
    let side = |at: usize| u32::from_be_bytes(png[at..at + 4].try_into().unwrap());
    assert_eq!(side(16) * 80, side(20) * 200, "the whole menu");
    wait_for(cx, "the reply gets the keys back", |_| {
        (!page_has_focus(&page)).then_some(())
    })
    .await;
    capture_note_state(cx, &native, "note-pick-again-picked").await;
    javascript(&page, "document.querySelector('#menu').remove(); 'ok'").await;
    recording_clip::click_button(cx, window, chrome, "Remove pick").await;
    wait_for(cx, "the reply without its pick", |cx| {
        repick(cx).is_none().then_some(())
    })
    .await;
    println!("ok a_reply_picks_an_open_menu");
}

async fn type_note_reply(cx: &mut AsyncApp, window: ShellWindow, chrome: &NSView, text: &str) {
    recording_clip::click_button(cx, window, chrome, "Reply").await;
    wait_for_next_frame(cx, window).await;
    let mut clipboard = Clipboard::save();
    clipboard.write(text);
    key(
        &chrome.window().unwrap(),
        "v",
        9,
        NSEventModifierFlags::Command,
    );
}

async fn edit_note_text(cx: &mut AsyncApp, window: ShellWindow, chrome: &NSView, text: &str) {
    click_toolbar(cx, window, chrome, (chrome.bounds().size.width - 45., 147.)).await;
    cx.background_executor()
        .timer(Duration::from_millis(100))
        .await;
    let native = chrome.window().unwrap();
    let mut clipboard = Clipboard::save();
    clipboard.write(text);
    key(&native, "a", 0, NSEventModifierFlags::Command);
    key(&native, "v", 9, NSEventModifierFlags::Command);
}

async fn capture_note_state(cx: &mut AsyncApp, native: &NSWindow, name: &str) {
    if std::env::var_os("CLAST_SHELL_CAPTURE_DIR").is_some() {
        cx.background_executor()
            .timer(Duration::from_millis(300))
            .await;
        capture(native, name);
    }
}

fn has_marker_overlay(page: &WKWebView) -> bool {
    AnyClass::get(c"ClastNoteMarkerOverlay").is_some_and(|overlay| {
        page.subviews()
            .to_vec()
            .iter()
            .any(|view| view.isKindOfClass(overlay))
    })
}

/// Save the window to `$CLAST_SHELL_CAPTURE_DIR/<name>.png` for PR evidence.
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

async fn sidebar_collapses_to_a_rail(
    cx: &mut AsyncApp,
    window: ShellWindow,
    shell: &Entity<Shell>,
) {
    let chrome = window
        .update(cx, |_, window, _| Retained::<NSView>::from(chrome(window)))
        .unwrap();
    let native = chrome.window().unwrap();
    let page = mounted(cx, window).unwrap();
    let expanded = page.frame().size.width;
    capture(&native, "sidebar-expanded");

    click(&chrome, 224., TOOLBAR_Y);
    // The rail frees 148 points; the open Notes panel takes part of them.
    wait_for(cx, "the sidebar button collapses it to a rail", |_| {
        (page.frame().size.width > expanded + 40.).then_some(())
    })
    .await;
    if std::env::var_os("CLAST_SHELL_CAPTURE_DIR").is_some() {
        // WebKit repaints the wider page a few frames after its frame changes.
        cx.background_executor()
            .timer(Duration::from_millis(500))
            .await;
    }
    capture(&native, "sidebar-collapsed");

    key(
        &native,
        "s",
        1,
        NSEventModifierFlags::Control | NSEventModifierFlags::Command,
    );
    // Check the shell's state, then the page width it settles to; the
    // resize lands a few frames after the toggle.
    wait_for(cx, "⌃⌘S expands the sidebar again", |cx| {
        let collapsed = cx.update(|cx| shell.read(cx).sidebar_is_collapsed());
        (!collapsed && (page.frame().size.width - expanded).abs() < 1.).then_some(())
    })
    .await;
    println!("ok sidebar_collapses_from_its_button_and_shortcut");

    drag(&chrome, (SIDEBAR_WIDTH, 200.), (SIDEBAR_WIDTH + 60., 200.));
    wait_for(cx, "dragging the sidebar edge narrows the page", |_| {
        (page.frame().size.width < expanded - 30.).then_some(())
    })
    .await;
    if std::env::var_os("CLAST_SHELL_CAPTURE_DIR").is_some() {
        cx.background_executor()
            .timer(Duration::from_millis(500))
            .await;
    }
    capture(&native, "sidebar-resized");
    drag(&chrome, (SIDEBAR_WIDTH + 60., 200.), (SIDEBAR_WIDTH, 200.));
    wait_for(cx, "dragging it back restores the page", |_| {
        ((page.frame().size.width - expanded).abs() < 1.).then_some(())
    })
    .await;
    println!("ok sidebar_edge_drag_resizes_it");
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

fn toggle_activity(chrome: &NSView) {
    click(
        chrome,
        chrome.bounds().size.width - ACTIVITY_FROM_RIGHT,
        TOOLBAR_Y,
    );
}

fn tab_control(chrome: &NSView) {
    click(
        chrome,
        chrome.bounds().size.width - CONTROL_FROM_RIGHT,
        TOOLBAR_Y,
    );
}

/// #823: an agent's claim on a tab's notes shows a badge naming it, in the
/// sidebar and the rail, until it releases them.
/// A sign-in on the window's tab asks to save the login (#102); Not now
/// drops the offer without touching the Keychain.
async fn a_sign_in_offers_to_save_the_login(
    cx: &mut AsyncApp,
    window: ShellWindow,
    shell: &Entity<Shell>,
    fixtures: &Fixtures,
    socket: PathBuf,
    runtime: &tokio::runtime::Runtime,
) {
    let token = cx.read_entity(shell, |shell, _| {
        shell.workspace_token().unwrap().to_owned()
    });
    let url = fixtures.url("sign-in");
    let opening = url.clone();
    let (agent, tab) = runtime
        .spawn(async move {
            let url = opening;
            let mut agent = Client::connect(socket, &token).await.unwrap();
            let tab = agent.open_tab(Some(&url)).await.unwrap();
            agent.select_tab(&tab).await.unwrap();
            (agent, tab)
        })
        .await
        .unwrap();
    wait_for(cx, "the sign-in page to show", |cx| {
        cx.read_entity(shell, |shell, _| {
            let active = shell.frame().active()?;
            (active.tab == tab && active.title == "Sign in").then_some(())
        })
    })
    .await;
    // The checks keep their logins out of the person's Keychain items.
    let store = LoginStore::marked(&format!(
        "clast-browser check {} sign-in",
        std::process::id()
    ));
    shell.update(cx, |shell, _| shell.use_login_store(store.clone()));
    // #149: a password only an agent typed offers nothing.
    let target = tab.clone();
    let mut agent = runtime
        .spawn(async move {
            let mut agent = agent;
            let snapshot = agent.snapshot(&target).await.unwrap();
            let email = snapshot_ref(&snapshot, "textbox \"Email\"").to_owned();
            let password = snapshot_ref(&snapshot, "textbox \"Password\"").to_owned();
            agent
                .fill(&target, &email, "ada@example.com")
                .await
                .unwrap();
            agent.fill(&target, &password, "agent-typed").await.unwrap();
            agent
                .press(&target, Some(&password), "Enter")
                .await
                .unwrap();
            agent
        })
        .await
        .unwrap();
    let signed_in = format!("{}?signed-in", url);
    wait_for(cx, "the agent's sign-in to finish", |cx| {
        cx.read_entity(shell, |shell, _| {
            (shell.frame().active()?.url == signed_in).then_some(())
        })
    })
    .await;
    cx.background_executor()
        .timer(Duration::from_millis(500))
        .await;
    assert_eq!(
        cx.read_entity(shell, |shell, _| shell.save_offer()),
        None,
        "an agent's password offers nothing"
    );

    let sign_in_url = Some(url.clone());
    agent = person_signs_in(
        cx,
        window,
        runtime,
        (agent, &tab),
        sign_in_url.clone(),
        "hunter2",
    )
    .await;
    let question = wait_for(cx, "the offer to save the login", |cx| {
        cx.read_entity(shell, |shell, _| shell.save_offer())
    })
    .await;
    assert_eq!(
        question,
        format!(
            "Save the password on {} for ada@example.com?",
            fixtures.base
        )
    );
    let native = window
        .update(cx, |_, window, _| {
            Retained::<NSView>::from(chrome(window)).window().unwrap()
        })
        .unwrap();
    cx.background_executor()
        .timer(Duration::from_millis(300))
        .await;
    capture(&native, "save-login-offer");

    shell.update(cx, |shell, cx| shell.decline_save_offer(cx));
    assert_eq!(cx.read_entity(shell, |shell, _| shell.save_offer()), None);

    // #149: Not now asks again at the next sign-in; Never for this site
    // keeps it from asking until the site is removed in Settings.
    agent = person_signs_in(
        cx,
        window,
        runtime,
        (agent, &tab),
        sign_in_url.clone(),
        "hunter2",
    )
    .await;
    wait_for(cx, "the offer after Not now", |cx| {
        cx.read_entity(shell, |shell, _| shell.save_offer())
    })
    .await;
    shell.update(cx, |shell, cx| shell.never_save_offer(cx));
    assert_eq!(cx.read_entity(shell, |shell, _| shell.save_offer()), None);
    let site = Site::parse(&fixtures.base).unwrap();
    assert!(store.never_saves(&site).unwrap());

    agent = person_signs_in(
        cx,
        window,
        runtime,
        (agent, &tab),
        sign_in_url.clone(),
        "hunter2",
    )
    .await;
    wait_for(cx, "the sign-in to finish", |cx| {
        cx.read_entity(shell, |shell, _| {
            (shell.frame().active()?.url == signed_in).then_some(())
        })
    })
    .await;
    cx.background_executor()
        .timer(Duration::from_millis(500))
        .await;
    assert_eq!(
        cx.read_entity(shell, |shell, _| shell.save_offer()),
        None,
        "a never-saved site offers nothing"
    );

    store.allow_saving(&site).unwrap();
    agent = person_signs_in(
        cx,
        window,
        runtime,
        (agent, &tab),
        sign_in_url.clone(),
        "hunter2",
    )
    .await;
    wait_for(cx, "the offer once the site is removed", |cx| {
        cx.read_entity(shell, |shell, _| shell.save_offer())
    })
    .await;
    shell.update(cx, |shell, cx| shell.decline_save_offer(cx));
    assert_eq!(store.list().unwrap(), Vec::new(), "nothing was saved");
    assert_eq!(store.never_sites().unwrap(), Vec::new());
    shell.update(cx, |shell, _| shell.use_login_store(LoginStore::shell()));

    let closing = tab.clone();
    runtime
        .spawn(async move { agent.close_tab(&closing).await.unwrap() })
        .await
        .unwrap();
    wait_for(cx, "the sign-in tab to close", |cx| {
        cx.read_entity(shell, |shell, _| {
            shell
                .frame()
                .tabs()
                .iter()
                .all(|t| t.tab != tab)
                .then_some(())
        })
    })
    .await;
    println!("ok a_sign_in_offers_to_save_the_login");
}

/// #149: a sign-in that keeps its address offers to save once its form is
/// gone; a rejected password that renders the form anew offers nothing.
async fn a_sign_in_that_keeps_its_address_offers_once_the_form_goes(
    cx: &mut AsyncApp,
    window: ShellWindow,
    shell: &Entity<Shell>,
    fixtures: &Fixtures,
    socket: PathBuf,
    runtime: &tokio::runtime::Runtime,
) {
    let token = cx.read_entity(shell, |shell, _| {
        shell.workspace_token().unwrap().to_owned()
    });
    let store = LoginStore::marked(&format!(
        "clast-browser check {} sign-in in place",
        std::process::id()
    ));
    // The fill offer tells us when the shell received each form update.
    let saved = Login {
        site: Site::parse(&fixtures.base).unwrap(),
        username: "other@example.com".into(),
    };
    store.save(&saved, "fixture password").unwrap();
    shell.update(cx, |shell, _| shell.use_login_store(store.clone()));
    let url = fixtures.url("sign-in-in-place");
    let opening = url.clone();
    let (agent, tab, revision) = runtime
        .spawn(async move {
            let mut agent = Client::connect(socket, &token).await.unwrap();
            let tab = agent.open_tab(Some(&opening)).await.unwrap();
            agent.select_tab(&tab).await.unwrap();
            let revision = agent.tab_info(&tab).await.unwrap().revision;
            (agent, tab, revision)
        })
        .await
        .unwrap();
    wait_for(cx, "the in-place sign-in page to show", |cx| {
        cx.read_entity(shell, |shell, _| {
            let active = shell.frame().active()?;
            (active.tab == tab && active.title == "Sign in here").then_some(())
        })
    })
    .await;
    let page = mounted(cx, window).unwrap();
    let fill_visible = |want| {
        move |cx: &mut AsyncApp| {
            cx.read_entity(shell, |shell, _| {
                (shell.fill_offer().is_some() == want).then_some(())
            })
        }
    };
    wait_for(cx, "the original form's fill offer", fill_visible(true)).await;
    let agent = person_signs_in(cx, window, runtime, (agent, &tab), None, "wrong").await;
    wait_for(cx, "the form to go while checking", fill_visible(false)).await;
    let text = javascript(&page, "finishSignIn()").await;
    assert!(text.contains("Wrong password"), "{text}");
    wait_for(cx, "the restored form's fill offer", fill_visible(true)).await;
    assert_eq!(
        cx.read_entity(shell, |shell, _| shell.save_offer()),
        None,
        "a rejected password offers nothing, also after a pause without a form"
    );
    let agent = person_signs_in(cx, window, runtime, (agent, &tab), None, "hunter2").await;
    wait_for(
        cx,
        "the successful attempt's form to go",
        fill_visible(false),
    )
    .await;
    let text = javascript(&page, "finishSignIn()").await;
    assert!(text.contains("Welcome"), "{text}");
    let question = wait_for(cx, "the offer once the form is gone", |cx| {
        cx.read_entity(shell, |shell, _| shell.save_offer())
    })
    .await;
    assert!(question.contains("for ada@example.com"), "{question}");
    assert_eq!(
        cx.read_entity(shell, |shell, _| shell
            .frame()
            .active()
            .unwrap()
            .url
            .clone()),
        url,
        "the address never changed"
    );
    shell.update(cx, |shell, cx| shell.decline_save_offer(cx));
    store.delete(&saved).unwrap();
    assert_eq!(store.list().unwrap(), Vec::new());
    shell.update(cx, |shell, _| shell.use_login_store(LoginStore::shell()));
    let closing = tab.clone();
    runtime
        .spawn(async move {
            let mut agent = agent;
            let after = agent.tab_info(&closing).await.unwrap();
            assert_eq!(after.revision, revision, "the document never changed");
            agent.close_tab(&closing).await.unwrap();
        })
        .await
        .unwrap();
    wait_for(cx, "the in-place sign-in tab to close", |cx| {
        cx.read_entity(shell, |shell, _| {
            shell
                .frame()
                .tabs()
                .iter()
                .all(|t| t.tab != tab)
                .then_some(())
        })
    })
    .await;
    println!("ok a_sign_in_that_keeps_its_address_offers_once_the_form_goes");
}

struct FixtureKey;

impl KeySource for FixtureKey {
    fn password(&self, _: Browser) -> Result<Vec<u8>, String> {
        Ok(b"fixture-safe-storage-password".to_vec())
    }
}

/// Imports a Chrome profile holding grace's login at `origin` into `store`;
/// answers how many logins the import wrote.
fn import_chrome_login(store: &LoginStore, origin: &str) -> usize {
    let profile = tempfile::tempdir().unwrap();
    let db = rusqlite::Connection::open(profile.path().join("Login Data")).unwrap();
    // `imported-grace`, v10 under FixtureKey.
    db.execute_batch(
        "CREATE TABLE logins(origin_url VARCHAR NOT NULL, action_url VARCHAR,
           username_element VARCHAR, username_value VARCHAR, password_element VARCHAR,
           password_value BLOB, signon_realm VARCHAR NOT NULL, date_created INTEGER NOT NULL,
           blacklisted_by_user INTEGER NOT NULL, date_password_modified INTEGER NOT NULL DEFAULT 0);",
    )
    .unwrap();
    db.execute(
        "INSERT INTO logins VALUES (?1, ?1, 'email', 'grace@example.com', 'password',
           x'763130d4d3985f0a67c4c08689ec9237e2a87b', ?1, 13300000000000000, 0,
           13300000000000000)",
        [origin],
    )
    .unwrap();
    let read = logins(Browser::Chrome, profile.path(), &FixtureKey, None).unwrap();
    store.import(&ImportPlan::new(read.items).logins).imported
}

/// A login form on a site with saved logins offers them (#102). The person
/// picks one and the app fills it into the page; Not now drops the offer.
async fn a_login_form_offers_saved_logins(
    cx: &mut AsyncApp,
    window: ShellWindow,
    shell: &Entity<Shell>,
    fixtures: &Fixtures,
    socket: PathBuf,
    runtime: &tokio::runtime::Runtime,
) {
    let store = LoginStore::marked(&format!("clast-browser check {} fill", std::process::id()));
    let site = Site::parse(&fixtures.base).unwrap();
    let ada = Login {
        site: site.clone(),
        username: "ada@example.com".into(),
    };
    store.save(&ada, "saved-ada").unwrap();
    // More logins than the bar has buttons for (#158): the bar keeps its
    // width and lists the rest under More…, which the capture shows.
    let more = [
        "margaret.hamilton.apollo.guidance@example.com",
        "radia@example.com",
        "zuse@example.com",
    ];
    for username in more {
        let login = Login {
            site: site.clone(),
            username: username.into(),
        };
        store.save(&login, "saved-more").unwrap();
    }
    // Grace's login comes from a Chrome profile's import (#103) and fills
    // like one saved here.
    assert_eq!(import_chrome_login(&store, &fixtures.url("sign-in")), 1);
    shell.update(cx, |shell, _| shell.use_login_store(store.clone()));

    let token = cx.read_entity(shell, |shell, _| {
        shell.workspace_token().unwrap().to_owned()
    });
    let url = fixtures.url("sign-in");
    let (mut agent, tab) = runtime
        .spawn(async move {
            let mut agent = Client::connect(socket, &token).await.unwrap();
            let tab = agent.open_tab(Some(&url)).await.unwrap();
            agent.select_tab(&tab).await.unwrap();
            (agent, tab)
        })
        .await
        .unwrap();
    let offer = wait_for(cx, "the offer to fill a saved login", |cx| {
        cx.read_entity(shell, |shell, _| shell.fill_offer())
    })
    .await;
    assert_eq!(
        offer,
        (
            format!("{} · Fill a saved login:", fixtures.base),
            ["ada@example.com", "grace@example.com"]
                .into_iter()
                .chain(more)
                .map(str::to_owned)
                .collect::<Vec<_>>(),
        )
    );
    let native = window
        .update(cx, |_, window, _| {
            Retained::<NSView>::from(chrome(window)).window().unwrap()
        })
        .unwrap();
    cx.background_executor()
        .timer(Duration::from_millis(300))
        .await;
    capture(&native, "fill-login-offer");

    shell.update(cx, |shell, cx| {
        shell.answer_fill(Some("grace@example.com"), cx);
    });
    assert_eq!(cx.read_entity(shell, |shell, _| shell.fill_offer()), None);
    let page = wait_for(cx, "the sign-in page to mount", |cx| mounted(cx, window)).await;
    let values = "[document.querySelector('[type=email]').value, \
                  document.querySelector('[type=password]').value].join(' ')";
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        let filled = javascript(&page, values).await;
        if filled == "grace@example.com imported-grace" {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "the form was not filled: {filled}"
        );
        cx.background_executor()
            .timer(Duration::from_millis(50))
            .await;
    }
    cx.background_executor()
        .timer(Duration::from_millis(300))
        .await;
    capture(&native, "fill-login-filled");

    // Showing the form again offers again, and a form that goes away takes
    // its offer along. The page reports changes 250 ms after they settle.
    let toggle = |hidden: bool| {
        format!(
            "document.querySelector('[type=password]').value = ''; \
             login.hidden = {hidden}; 'ok'"
        )
    };
    let settle = Duration::from_millis(600);
    javascript(&page, &toggle(true)).await;
    cx.background_executor().timer(settle).await;
    javascript(&page, &toggle(false)).await;
    wait_for(cx, "the offer to show again", |cx| {
        cx.read_entity(shell, |shell, _| shell.fill_offer())
    })
    .await;
    // A login past the first two fills from the More… menu (#158).
    let view = window
        .update(cx, |_, window, _| Retained::<NSView>::from(chrome(window)))
        .unwrap();
    // The menu is native, so it shows over the page; typing picks the
    // first login by its title.
    let items = type_into_next_menu(&native, &[("m", 46)], more[0]);
    let width = view.bounds().size.width;
    click_toolbar(cx, window, &view, (width - FILL_MORE.0, FILL_MORE.1)).await;
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        let filled = javascript(&page, values).await;
        if filled == format!("{} saved-more", more[0]) {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "the More… pick did not fill the form: {filled}"
        );
        cx.background_executor()
            .timer(Duration::from_millis(50))
            .await;
    }
    assert_eq!(*items.borrow(), more, "the menu lists the logins past two");
    javascript(&page, &toggle(true)).await;
    wait_for(cx, "the offer to go with its form", |cx| {
        cx.read_entity(shell, |shell, _| shell.fill_offer().is_none().then_some(()))
    })
    .await;
    cx.background_executor().timer(settle).await;
    javascript(&page, &toggle(false)).await;
    wait_for(cx, "the offer to come back", |cx| {
        cx.read_entity(shell, |shell, _| shell.fill_offer())
    })
    .await;
    // Not now drops the offer and fills nothing.
    shell.update(cx, |shell, cx| shell.answer_fill(None, cx));
    assert_eq!(cx.read_entity(shell, |shell, _| shell.fill_offer()), None);
    assert_eq!(
        javascript(&page, "document.querySelector('[type=password]').value").await,
        ""
    );

    for login in store.list().unwrap() {
        store.delete(&login).unwrap();
    }
    shell.update(cx, |shell, _| shell.use_login_store(LoginStore::shell()));
    let closing = tab.clone();
    runtime
        .spawn(async move { agent.close_tab(&closing).await.unwrap() })
        .await
        .unwrap();
    wait_for(cx, "the sign-in tab to close", |cx| {
        cx.read_entity(shell, |shell, _| {
            shell
                .frame()
                .tabs()
                .iter()
                .all(|t| t.tab != tab)
                .then_some(())
        })
    })
    .await;
    println!("ok a_login_form_offers_saved_logins");
}

async fn claimed_notes_show_their_holder(
    cx: &mut AsyncApp,
    window: ShellWindow,
    shell: &Entity<Shell>,
    socket: PathBuf,
    runtime: &tokio::runtime::Runtime,
) {
    let chrome = window
        .update(cx, |_, window, _| Retained::<NSView>::from(chrome(window)))
        .unwrap();
    let native = chrome.window().unwrap();
    let (token, tab) = cx.read_entity(shell, |shell, _| {
        (
            shell.workspace_token().unwrap().to_owned(),
            shell.frame().active().unwrap().tab.clone(),
        )
    });
    let claimed = tab.clone();
    let mut claims = runtime
        .spawn(async move {
            let agent = Client::connect(socket, &token).await.unwrap();
            let mut claims = clast_browser_sdk::NoteClaims::open(agent, "native test agent")
                .await
                .unwrap();
            claims.claim(&claimed).await.unwrap();
            claims
        })
        .await
        .unwrap();
    let holder = |want: Option<&'static str>| {
        let tab = tab.clone();
        move |cx: &mut AsyncApp| {
            cx.read_entity(shell, |shell, _| {
                let frame = shell.frame();
                let open = frame.tabs().iter().any(|row| row.tab == tab);
                (open && frame.notes().holder(&tab) == want).then_some(())
            })
        }
    };
    wait_for(
        cx,
        "the claimed tab to show its holder",
        holder(Some("native test agent")),
    )
    .await;

    if std::env::var_os("CLAST_SHELL_CAPTURE_DIR").is_some() {
        cx.background_executor()
            .timer(Duration::from_millis(100))
            .await;
        capture(&native, "sidebar-claimed-expanded");
        click(&chrome, 224., TOOLBAR_Y);
        wait_for(cx, "the claimed tab to move to the rail", |cx| {
            cx.read_entity(shell, |shell, _| shell.sidebar_is_collapsed().then_some(()))
        })
        .await;
        cx.background_executor()
            .timer(Duration::from_millis(500))
            .await;
        capture(&native, "sidebar-claimed-collapsed");
        click(&chrome, 100., TOOLBAR_Y);
        wait_for(cx, "the sidebar to expand", |cx| {
            cx.read_entity(shell, |shell, _| {
                (!shell.sidebar_is_collapsed()).then_some(())
            })
        })
        .await;
    }

    let released = tab.clone();
    runtime
        .spawn(async move {
            claims.release(&released).await.unwrap();
            claims
        })
        .await
        .unwrap();
    wait_for(cx, "the released tab to drop its badge", holder(None)).await;
    println!("ok claimed_notes_show_their_holder");
}

/// The agent cursor's overlay, above the page's slot in the chrome.
fn cursor_overlay(chrome: &NSView) -> Option<Retained<NSView>> {
    let overlay = AnyClass::get(c"ClastAgentCursorOverlay")?;
    chrome
        .subviews()
        .to_vec()
        .into_iter()
        .find(|view| view.isKindOfClass(overlay))
}

async fn navigate_to_committed_document(agent: &mut Client, tab: &Tab, url: &str) {
    let before = agent.tab_info(tab).await.unwrap().revision;
    agent.navigate(tab, url).await.unwrap();
    // The host clears the cursor before publishing a new revision.
    tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            let info = agent.tab_info(tab).await.unwrap();
            if info.revision > before && info.url == url {
                break;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
    })
    .await
    .unwrap_or_else(|_| panic!("timed out waiting for {url} to commit"));
}

/// #818: the agent cursor follows the agent's pointer over the page and
/// shows its press, is no part of a screenshot, lets a person's click
/// through to the page, and goes on takeover, navigation and unmount.
async fn agent_cursor_follows_the_agents_pointer(
    cx: &mut AsyncApp,
    window: ShellWindow,
    shell: &Entity<Shell>,
    fixtures: &Fixtures,
    socket: PathBuf,
    runtime: &tokio::runtime::Runtime,
) {
    let chrome = window
        .update(cx, |_, window, _| Retained::<NSView>::from(chrome(window)))
        .unwrap();
    let native = chrome.window().unwrap();
    let (token, tab, other) = cx.read_entity(shell, |shell, _| {
        let frame = shell.frame();
        let active = frame.active().unwrap().tab.clone();
        let other = frame.tabs().iter().find(|row| row.tab != active).unwrap();
        (
            shell.workspace_token().unwrap().to_owned(),
            active,
            other.tab.clone(),
        )
    });
    let pad = fixtures.url("pad");
    // The fixture's daemon keeps its socket in the state directory.
    let settings = socket
        .parent()
        .unwrap()
        .join(clast_browser_shell::AGENT_CURSOR_FILE);
    let shown = |cx: &mut AsyncApp| cx.read_entity(shell, |shell, _| shell.agent_cursor());
    assert_eq!(shown(cx), None, "no pointer input yet");

    // The active tab's frame can update before AppKit mounts its view.
    // Select waits for the mount that the host requires to show the cursor.
    let (url, target) = (pad.clone(), tab.clone());
    let (mut agent, pad_ref) = runtime
        .spawn(async move {
            let mut agent = Client::connect(socket, &token).await.unwrap();
            navigate_to_committed_document(&mut agent, &target, &url).await;
            agent.select_tab(&target).await.unwrap();

            // A drag in steps: down, a move, and the release further below.
            let snapshot = agent.snapshot(&target).await.unwrap();
            let pad = snapshot_ref(&snapshot, "button \"Pad\"").to_owned();
            let down = Gesture::Down { x: 40., y: 50. };
            agent
                .pointer(&target, &pad, down, Origin::Border, Unit::Px)
                .await
                .unwrap();
            (agent, pad)
        })
        .await
        .unwrap();
    let pressed_at = |at: [f64; 2]| AgentCursorState {
        tab: tab.clone(),
        at,
        pressed: true,
    };
    assert_eq!(
        shown(cx),
        Some(pressed_at([40., 50.])),
        "pressed where it went down"
    );
    let page = mounted(cx, window).unwrap();
    // SAFETY: the mounted view belongs to this AppKit thread.
    let slot = unsafe { page.superview() }.unwrap();
    let overlay = wait_for(cx, "the overlay to draw the cursor", |_| {
        cursor_overlay(&chrome).filter(|overlay| !overlay.isHidden())
    })
    .await;
    assert_eq!(overlay.frame(), slot.frame(), "it covers the page's slot");
    let order = chrome.subviews().to_vec();
    let index = |view: &NSView| order.iter().position(|sibling| &**sibling == view).unwrap();
    assert!(
        index(&overlay) > index(&slot),
        "above the page, as its sibling"
    );

    let (target, r) = (tab.clone(), pad_ref.clone());
    let (mut agent, shot) = runtime
        .spawn(async move {
            let step = Gesture::Move { x: 200., y: 150. };
            agent
                .pointer(&target, &r, step, Origin::Border, Unit::Px)
                .await
                .unwrap();
            // Taken with the cursor over the pad, the button still down.
            let shot = agent
                .screenshot_of(&target, Area::Element(r))
                .await
                .unwrap();
            (agent, shot)
        })
        .await
        .unwrap();
    assert_eq!(
        shown(cx),
        Some(pressed_at([200., 150.])),
        "it moved, still pressed"
    );
    let mut decoder = png::Decoder::new(std::io::Cursor::new(&shot.png));
    decoder.set_transformations(png::Transformations::normalize_to_color8());
    let mut reader = decoder.read_info().unwrap();
    let mut pixels = vec![0; reader.output_buffer_size().unwrap()];
    let info = reader.next_frame(&mut pixels).unwrap();
    let channels = info.color_type.samples();
    assert!(info.width >= 240 && channels >= 3, "{info:?}");
    // One flat green, whatever the display's colour space makes of it.
    let pad_colour = pixels[..3].to_vec();
    assert!(pad_colour[1] > pad_colour[0] && pad_colour[1] > pad_colour[2]);
    let off = pixels[..info.buffer_size()]
        .chunks(channels)
        .filter(|pixel| {
            pad_colour
                .iter()
                .zip(*pixel)
                .any(|(a, b)| a.abs_diff(*b) > 3)
        })
        .count();
    assert_eq!(off, 0, "the pad's screenshot is the pad alone");
    if std::env::var_os("CLAST_SHELL_CAPTURE_DIR").is_some() {
        // Let the glide arrive.
        cx.background_executor()
            .timer(Duration::from_millis(600))
            .await;
        capture(&native, "agent-cursor-pressed");
    }
    println!("ok agent_cursor_shows_a_drag_and_stays_out_of_screenshots");

    let (target, r) = (tab.clone(), pad_ref.clone());
    agent = runtime
        .spawn(async move {
            let up = Gesture::Up { x: 200., y: 150. };
            agent
                .pointer(&target, &r, up, Origin::Border, Unit::Px)
                .await
                .unwrap();
            agent
        })
        .await
        .unwrap();
    let resting = AgentCursorState {
        tab: tab.clone(),
        at: [200., 150.],
        pressed: false,
    };
    assert_eq!(shown(cx), Some(resting.clone()), "released where it was");
    if std::env::var_os("CLAST_SHELL_CAPTURE_DIR").is_some() {
        cx.background_executor()
            .timer(Duration::from_millis(1500))
            .await;
        capture(&native, "agent-cursor-resting");
        // The settings file is read again while the cursor shows.
        let restyled = r##"{ "colour": { "tint": "#ff6a3d", "colour": 1 },
            "visibility": { "size_px": 44 } }"##;
        std::fs::write(&settings, restyled).unwrap();
        cx.background_executor()
            .timer(Duration::from_millis(1500))
            .await;
        capture(&native, "agent-cursor-restyled");
        std::fs::remove_file(&settings).unwrap();
    }

    // A person clicks the spot under the cursor's body: the page gets it.
    let hits = "document.querySelector('#hits').textContent";
    let before: u32 = javascript(&page, hits).await.parse().unwrap();
    assert!(!overlay.isHidden());
    click(&page, 206., 160.);
    let mut after = before;
    for _ in 0..200 {
        after = javascript(&page, hits).await.parse().unwrap();
        if after != before {
            break;
        }
        cx.background_executor()
            .timer(Duration::from_millis(25))
            .await;
    }
    assert_eq!(
        after,
        before + 1,
        "a click under the overlay reaches the page"
    );
    assert_eq!(
        shown(cx),
        Some(resting.clone()),
        "and leaves the agent's cursor"
    );
    println!("ok agent_cursor_overlay_lets_clicks_through");

    // The page leaves the window, as when its tab moves to another one: its
    // cursor does not stay behind, and is drawn again when the page is back.
    page.removeFromSuperview();
    wait_for(cx, "the overlay to hide without its page", |_| {
        overlay.isHidden().then_some(())
    })
    .await;
    slot.addSubview(&page);
    wait_for(cx, "the overlay to show with its page", |_| {
        (!overlay.isHidden()).then_some(())
    })
    .await;
    assert_eq!(shown(cx), Some(resting), "the pointer itself never left");
    println!("ok agent_cursor_goes_and_comes_with_its_page");

    // Takeover: the person's tab shows no agent pointer.
    tab_control(&chrome);
    wait_for_lease(cx, shell, &tab, true).await;
    wait_for(cx, "the cursor to go on takeover", |cx| {
        shown(cx).is_none().then_some(())
    })
    .await;
    wait_for(cx, "the overlay to hide", |_| {
        overlay.isHidden().then_some(())
    })
    .await;
    tab_control(&chrome);
    wait_for_lease(cx, shell, &tab, false).await;

    // Navigation: the cursor belongs to the document it acted in.
    let hover = |mut agent: Client, target: Tab| async move {
        let snapshot = agent.snapshot(&target).await.unwrap();
        let pad = snapshot_ref(&snapshot, "button \"Pad\"").to_owned();
        let hover = Gesture::Hover { x: 100., y: 100. };
        agent
            .pointer(&target, &pad, hover, Origin::Border, Unit::Px)
            .await
            .unwrap();
        agent
    };
    let hovering = Some(AgentCursorState {
        tab: tab.clone(),
        at: [100., 100.],
        pressed: false,
    });
    agent = runtime.spawn(hover(agent, tab.clone())).await.unwrap();
    assert_eq!(shown(cx), hovering);
    let (target, url) = (tab.clone(), fixtures.url("b"));
    agent = runtime
        .spawn(async move {
            navigate_to_committed_document(&mut agent, &target, &url).await;
            agent
        })
        .await
        .unwrap();
    assert_eq!(shown(cx), None, "the cursor goes on navigation");

    // Unmount: another tab takes the window.
    let target = tab.clone();
    agent = runtime
        .spawn(async move {
            navigate_to_committed_document(&mut agent, &target, &pad).await;
            agent.select_tab(&target).await.unwrap();
            hover(agent, target).await
        })
        .await
        .unwrap();
    assert_eq!(shown(cx), hovering);
    let (first, second) = (tab.clone(), other);
    let agent = runtime
        .spawn(async move {
            agent.select_tab(&second).await.unwrap();
            agent
        })
        .await
        .unwrap();
    assert_eq!(shown(cx), None, "the cursor goes with its page's view");
    runtime
        .spawn(async move {
            let mut agent = agent;
            agent.select_tab(&first).await.unwrap();
        })
        .await
        .unwrap();
    wait_for(cx, "the first tab to come back", |cx| {
        (mounted(cx, window).as_ref() == Some(&page)).then_some(())
    })
    .await;
    assert_eq!(shown(cx), None, "and does not come back with it");
    println!("ok agent_cursor_clears_on_takeover_navigation_and_unmount");
}

async fn webkit_snapshot(view: &WKWebView, rect: NSRect) -> Vec<u8> {
    let (tx, rx) = oneshot::channel();
    let tx = std::cell::Cell::new(Some(tx));
    let callback = RcBlock::new(move |image: *mut NSImage, _: *mut NSError| {
        // SAFETY: WebKit lends the image for this main-thread callback.
        let bytes = unsafe { image.as_ref() }
            .and_then(NSImage::TIFFRepresentation)
            .map(|data| data.to_vec());
        if let Some(tx) = tx.take() {
            let _ = tx.send(bytes);
        }
    });
    // SAFETY: These are main-thread objects. WebKit copies the callback.
    unsafe {
        let config = WKSnapshotConfiguration::new(MainThreadMarker::new().unwrap());
        config.setRect(rect);
        view.takeSnapshotWithConfiguration_completionHandler(Some(&config), &callback);
    }
    rx.await.unwrap().expect("WebKit snapshot image")
}

async fn ref_actions_show_the_agent_cursor(
    cx: &mut AsyncApp,
    window: ShellWindow,
    shell: &Entity<Shell>,
    fixtures: &Fixtures,
    socket: PathBuf,
    runtime: &tokio::runtime::Runtime,
) {
    let chrome = window
        .update(cx, |_, window, _| Retained::<NSView>::from(chrome(window)))
        .unwrap();
    let native = chrome.window().unwrap();
    let (token, tab) = cx.read_entity(shell, |shell, _| {
        (
            shell.workspace_token().unwrap().to_owned(),
            shell.frame().active().unwrap().tab.clone(),
        )
    });
    let settings = socket.parent().unwrap().to_owned();
    let (mut agent, mut reader) = runtime
        .spawn(async move {
            (
                Client::connect(&socket, &token).await.unwrap(),
                Client::connect(&socket, &token).await.unwrap(),
            )
        })
        .await
        .unwrap();
    let (target, url) = (tab.clone(), fixtures.url("ref-cursor"));
    let (returned, snapshot) = runtime
        .spawn(async move {
            agent.navigate(&target, &url).await.unwrap();
            let snapshot = agent.snapshot(&target).await.unwrap();
            (agent, snapshot)
        })
        .await
        .unwrap();
    agent = returned;
    let page = mounted(cx, window).unwrap();
    let shown = |cx: &mut AsyncApp| cx.read_entity(shell, |shell, _| shell.agent_cursor());
    assert_eq!(shown(cx), None);

    let click = snapshot_ref(&snapshot, "button \"Activate\"");
    let element_bounds = NSRect::new(NSPoint::new(24., 24.), NSSize::new(200., 40.));
    let native_shots = || async {
        tokio::join!(
            webkit_snapshot(&page, page.bounds()),
            webkit_snapshot(&page, element_bounds),
        )
    };
    let native_before = native_shots().await;
    let target = tab.clone();
    let element = Area::Element(click.to_owned());
    let screenshots = move |mut reader: Client| {
        let (target, element) = (target.clone(), element.clone());
        async move {
            let viewport = reader.screenshot(&target).await.unwrap();
            let element = reader.screenshot_of(&target, element).await.unwrap();
            (reader, [viewport.png, element.png])
        }
    };
    let (returned, before) = runtime.spawn(screenshots(reader)).await.unwrap();
    reader = returned;
    let actions = [
        ("click", click, 44.),
        (
            "type",
            snapshot_ref(&snapshot, "textbox \"Type here\""),
            100.,
        ),
        (
            "fill",
            snapshot_ref(&snapshot, "textbox \"Fill here\""),
            156.,
        ),
        (
            "press",
            snapshot_ref(&snapshot, "textbox \"Press here\""),
            212.,
        ),
        (
            "select",
            snapshot_ref(&snapshot, "combobox \"Choose here\""),
            268.,
        ),
    ];
    let run = |mut agent: Client, action, reference: &str| {
        let (target, reference) = (tab.clone(), reference.to_owned());
        runtime.spawn(async move {
            let start = Instant::now();
            match action {
                "click" => agent.click(&target, &reference).await.unwrap(),
                "type" => agent.type_text(&target, &reference, "typed").await.unwrap(),
                "fill" => {
                    agent.fill(&target, &reference, "filled").await.unwrap();
                }
                "press" => agent.press(&target, Some(&reference), "a").await.unwrap(),
                "select" => {
                    agent
                        .select_option(&target, &reference, "Second")
                        .await
                        .unwrap();
                }
                _ => unreachable!(),
            }
            (agent, start.elapsed())
        })
    };
    for (action, reference, y) in actions {
        let running = run(agent, action, reference);
        let expected = AgentCursorState {
            tab: tab.clone(),
            at: [124., y],
            pressed: false,
        };
        wait_for(cx, action, |cx| {
            (shown(cx).as_ref() == Some(&expected)).then_some(())
        })
        .await;
        if action == "click" {
            assert!(
                !running.is_finished(),
                "the click is still waiting for the cursor"
            );
            // The runner serializes same-tab SDK calls. Capture directly
            // from WebKit during the aim, then check the SDK path as well.
            let during = native_shots().await;
            assert!(
                during == native_before,
                "the WebKit snapshots include only the page"
            );
            let capture = runtime.spawn(screenshots(reader));
            let (returned, after) = capture.await.unwrap();
            reader = returned;
            assert_eq!(shown(cx).as_ref(), Some(&expected));
            for (before, after) in before.iter().zip(after) {
                assert!(before == &after, "web screenshots include only the page");
            }
        }
        let (returned, elapsed) = running.await.unwrap();
        agent = returned;
        assert!(
            elapsed >= Duration::from_millis(140),
            "{action}: {elapsed:?}"
        );
        wait_for(cx, "the ref cursor overlay to draw", |_| {
            cursor_overlay(&chrome).filter(|overlay| !overlay.isHidden())
        })
        .await;
        capture(&native, &format!("ref-cursor-{action}"));
    }
    assert_eq!(
        javascript(&page, "[activate.dataset.clicked, typed.value, filled.value, pressed.value, selected.value].join(',')").await,
        "1,typed,filled,a,Second",
    );

    let switch = |value| {
        clast_browser_sdk::settings::set(&settings, "view.cursor_ref_actions", value).unwrap();
    };
    switch("off");
    for (action, reference, _) in actions {
        let (returned, elapsed) = run(agent, action, reference).await.unwrap();
        agent = returned;
        assert!(
            elapsed < Duration::from_millis(140),
            "off {action}: {elapsed:?}"
        );
        assert_eq!(shown(cx), None, "off {action} leaves no ref cursor");
    }
    wait_for(cx, "the disabled ref cursor to hide", |_| {
        cursor_overlay(&chrome).filter(|overlay| overlay.isHidden())
    })
    .await;
    if std::env::var_os("CLAST_SHELL_CAPTURE_DIR").is_some() {
        // Let AppKit present the hidden overlay before capturing the window.
        cx.background_executor()
            .timer(Duration::from_millis(150))
            .await;
        capture(&native, "ref-cursor-off");
    }

    switch("on");
    run(agent, "click", click).await.unwrap();
    assert_eq!(
        shown(cx),
        Some(AgentCursorState {
            tab,
            at: [124., 44.],
            pressed: false
        })
    );
    println!("ok ref_actions_show_the_agent_cursor_with_live_settings_and_clean_screenshots");

    // The action log lists them, newest first, each with its outcome.
    let activity = |cx: &mut AsyncApp| cx.read_entity(shell, |shell, _| shell.agent_activity());
    toggle_activity(&chrome);
    let actions = wait_for(cx, "the action log to open", |cx| activity(cx)).await;
    let latest = actions.first().unwrap();
    assert_eq!(latest.action, "Click");
    assert!(latest.failure.is_none());
    if std::env::var_os("CLAST_SHELL_CAPTURE_DIR").is_some() {
        cx.background_executor()
            .timer(Duration::from_millis(150))
            .await;
        capture(&native, "activity-log");
    }
    toggle_activity(&chrome);
    wait_for(cx, "the action log to close", |cx| {
        activity(cx).is_none().then_some(())
    })
    .await;
    println!("ok the_action_log_lists_the_agents_actions_with_outcomes");
}

async fn wait_for_lease(cx: &mut AsyncApp, shell: &Entity<Shell>, tab: &Tab, held: bool) {
    let action = if held { "take control of" } else { "hand back" };
    wait_for(cx, &format!("the shell to {action} {}", tab.0), |cx| {
        cx.read_entity(shell, |shell, _| {
            shell
                .frame()
                .tabs()
                .iter()
                .any(|row| row.tab == *tab && row.held_by_you == held)
                .then_some(())
        })
    })
    .await;
}

/// Signs in on `tab` as a person would with an agent's help (#149): the
/// agent opens `url` (when given) and fills the email, the person types
/// `password` with native text input, and the agent presses Enter. A
/// password only an agent typed is never offered.
async fn person_signs_in(
    cx: &mut AsyncApp,
    window: ShellWindow,
    runtime: &tokio::runtime::Runtime,
    (agent, tab): (Client, &Tab),
    url: Option<String>,
    password: &str,
) -> Client {
    let target = tab.clone();
    let (agent, field) = runtime
        .spawn(async move {
            let mut agent = agent;
            if let Some(url) = url {
                agent.navigate(&target, &url).await.unwrap();
            }
            let snapshot = agent.snapshot(&target).await.unwrap();
            let email = snapshot_ref(&snapshot, "textbox \"Email\"").to_owned();
            let field = snapshot_ref(&snapshot, "textbox \"Password\"").to_owned();
            agent
                .fill(&target, &email, "ada@example.com")
                .await
                .unwrap();
            (agent, field)
        })
        .await
        .unwrap();
    let page = wait_for(cx, "the sign-in page's view", |cx| mounted(cx, window)).await;
    javascript(
        &page,
        "(() => { const typed = document.querySelector('[type=password]'); \
         typed.focus(); typed.select(); return 'ok'; })()",
    )
    .await;
    let text = NSString::from_str(password);
    // SAFETY: WKWebView implements NSTextInputClient on the main thread;
    // NSNotFound as the location means the current selection.
    unsafe {
        let selection = objc2_foundation::NSRange::new(isize::MAX as usize, 0);
        let _: () = objc2::msg_send![&*page, insertText: &*text, replacementRange: selection];
    }
    let target = tab.clone();
    runtime
        .spawn(async move {
            let mut agent = agent;
            agent.press(&target, Some(&field), "Enter").await.unwrap();
            agent
        })
        .await
        .unwrap()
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

async fn takeover_and_hand_back(
    cx: &mut AsyncApp,
    window: ShellWindow,
    shell: &Entity<Shell>,
    (mut agent, tab): (Client, Tab),
    fixtures: &Fixtures,
    runtime: &tokio::runtime::Runtime,
) -> Client {
    let chrome = window
        .update(cx, |_, window, _| Retained::<NSView>::from(chrome(window)))
        .unwrap();
    let native = chrome.window().unwrap();
    tab_control(&chrome);
    wait_for_lease(cx, shell, &tab, true).await;

    if std::env::var_os("CLAST_SHELL_CAPTURE_DIR").is_some() {
        cx.background_executor()
            .timer(Duration::from_millis(100))
            .await;
        capture(&native, "sidebar-held-expanded");
        click(&chrome, 224., TOOLBAR_Y);
        wait_for(cx, "the held tab to move to the rail", |cx| {
            cx.read_entity(shell, |shell, _| shell.sidebar_is_collapsed().then_some(()))
        })
        .await;
        cx.background_executor()
            .timer(Duration::from_millis(500))
            .await;
        capture(&native, "sidebar-held-collapsed");
        click(&chrome, 100., TOOLBAR_Y);
        wait_for(cx, "the sidebar to expand", |cx| {
            cx.read_entity(shell, |shell, _| {
                (!shell.sidebar_is_collapsed()).then_some(())
            })
        })
        .await;
    }

    // The shell can still use its address bar and stop a load while it holds the tab.
    let held = fixtures.held.clone();
    enter_address(&native, &fixtures.url("held"));
    runtime
        .spawn(async move {
            tokio::time::timeout(Duration::from_secs(10), held.notified())
                .await
                .unwrap();
        })
        .await
        .unwrap();
    wait_for(cx, "the held tab to show Stop", |cx| {
        cx.read_entity(shell, |shell, _| {
            shell.frame().active().unwrap().loading.then_some(())
        })
    })
    .await;
    click_toolbar(cx, window, &chrome, RELOAD).await;
    wait_for(cx, "the held load to stop", |cx| {
        cx.read_entity(shell, |shell, _| {
            let tab = shell.frame().active().unwrap();
            (!tab.loading && tab.held_by_you && tab.navigation_error.is_none()).then_some(())
        })
    })
    .await;
    let url = fixtures.url("counter-after-stop.html");
    enter_address(&native, &url);
    wait_for(cx, "the held tab's new document to load", |cx| {
        cx.read_entity(shell, |shell, _| {
            let tab = shell.frame().active()?;
            (tab.url == url && !tab.loading).then_some(())
        })
    })
    .await;

    let (mut agent, tab, old_ref) = runtime
        .spawn(async move {
            let snapshot = agent.snapshot(&tab).await.unwrap();
            assert_eq!(snapshot.url, url);
            assert!(!agent.screenshot(&tab).await.unwrap().png.is_empty());
            let button = snapshot_ref(&snapshot, "button \"Add one\"");
            let field = snapshot_ref(&snapshot, "textbox \"Draft\"");
            for result in [
                agent.click(&tab, button).await,
                agent.type_text(&tab, field, "blocked").await,
                agent.navigate(&tab, "about:blank").await,
            ] {
                assert_eq!(
                    result.unwrap_err().code(),
                    Some(ErrorCode::UnderHumanControl)
                );
            }
            (agent, tab, button.to_owned())
        })
        .await
        .unwrap();
    tab_control(&chrome);
    wait_for_lease(cx, shell, &tab, false).await;
    runtime
        .spawn(async move {
            assert_eq!(
                agent.click(&tab, &old_ref).await.unwrap_err().code(),
                Some(ErrorCode::StaleRef)
            );
            let snapshot = agent.snapshot(&tab).await.unwrap();
            let button = snapshot_ref(&snapshot, "button \"Add one\"");
            agent.click(&tab, button).await.unwrap();
            println!("ok shell_takeover_blocks_agent_mutations_until_hand_back");
            agent
        })
        .await
        .unwrap()
}

/// Opens the menu of the sidebar's tab row `index`.
fn right_click_row(cx: &mut AsyncApp, window: ShellWindow, index: u32) {
    // A synthetic AppKit right mouse event still reports button number zero.
    window
        .update(cx, |_, window, cx| {
            let position = point(px(25.), px(tab_row(index) as f32));
            window.dispatch_event(
                PlatformInput::MouseDown(MouseDownEvent {
                    button: MouseButton::Right,
                    position,
                    modifiers: Default::default(),
                    click_count: 1,
                    first_mouse: false,
                }),
                cx,
            );
            window.dispatch_event(
                PlatformInput::MouseUp(MouseUpEvent {
                    button: MouseButton::Right,
                    position,
                    modifiers: Default::default(),
                    click_count: 1,
                }),
                cx,
            );
        })
        .unwrap();
}

/// #603: Stop Sharing takes the pointer of the shared tab's agent out of the
/// tab its page opened, and leaves another agent's, there and in a tab of
/// its own.
async fn stop_sharing_takes_only_that_agents_pointer(
    cx: &mut AsyncApp,
    window: ShellWindow,
    shell: &Entity<Shell>,
    fixtures: &Fixtures,
    socket: PathBuf,
    runtime: &tokio::runtime::Runtime,
) {
    let chrome = window
        .update(cx, |_, window, _| Retained::<NSView>::from(chrome(window)))
        .unwrap();
    let native = chrome.window().unwrap();
    let shown = |cx: &mut AsyncApp| cx.read_entity(shell, |shell, _| shell.agent_cursor());
    let at = |tab: &Tab, x: f64| {
        Some(AgentCursorState {
            tab: tab.clone(),
            at: [x, 100.],
            pressed: false,
        })
    };
    async fn hover(agent: &mut Client, tab: &Tab, x: f64) {
        let snapshot = agent.snapshot(tab).await.unwrap();
        let pad = snapshot_ref(&snapshot, "button \"Pad\"").to_owned();
        let hover = Gesture::Hover { x, y: 100. };
        let hovered = agent.pointer(tab, &pad, hover, Origin::Border, Unit::Px);
        hovered.await.unwrap();
    }
    let (token, before) = cx.read_entity(shell, |shell, _| {
        (
            shell.workspace_token().unwrap().to_owned(),
            shell.frame().active().unwrap().tab.clone(),
        )
    });
    let (path, urls) = (
        socket.clone(),
        ["opens-pad", "pad"].map(|p| fixtures.url(p)),
    );
    let (mut other, root, own) = runtime
        .spawn(async move {
            let mut other = Client::connect(path, &token).await.unwrap();
            let root = other.open_tab(Some(&urls[0])).await.unwrap();
            let own = other.open_tab(Some(&urls[1])).await.unwrap();
            (other, root, own)
        })
        .await
        .unwrap();
    let row = wait_for(cx, "the shared tab's row", |cx| {
        cx.read_entity(shell, |shell, _| {
            let mut rows = shell.frame().tabs().iter();
            rows.position(|row| row.tab == root)
        })
    })
    .await;
    let row = u32::try_from(row).unwrap();

    let mut opened = vec![root.clone(), own.clone()];
    for another in ["in the opened tab", "in its own tab", "nowhere"] {
        let mut clipboard = Clipboard::save();
        clipboard.write("");
        type_into_next_menu(&native, &[("c", 8)], "Copy for Agent");
        right_click_row(cx, window, row);
        let text = wait_for(cx, "the copied code", |_| clipboard.copied_code()).await;
        drop(clipboard);
        let line = text.lines().next().unwrap();
        let code = line.strip_prefix("/clast-browser claim ").unwrap();
        let (code, path, shared) = (code.to_owned(), socket.clone(), root.clone());
        let known = opened.clone();
        let (child, back) = runtime
            .spawn(async move {
                let mut agent = Client::claim_tab(&path, &code).await.unwrap();
                let snapshot = agent.snapshot(&shared).await.unwrap();
                let link = snapshot_ref(&snapshot, "link \"Open a pad\"").to_owned();
                agent.click(&shared, &link).await.unwrap();
                let child = tokio::time::timeout(Duration::from_secs(20), async {
                    loop {
                        let tabs = agent.list_tabs().await.unwrap();
                        for entry in tabs {
                            if entry.url.ends_with("/pad") && !known.contains(&entry.tab) {
                                return entry.tab;
                            }
                        }
                        tokio::time::sleep(Duration::from_millis(50)).await;
                    }
                });
                let child = child.await.expect("the link opens a tab");
                other.select_tab(&child).await.unwrap();
                hover(&mut agent, &child, 40.).await;
                (child, other)
            })
            .await
            .unwrap();
        other = back;
        opened.push(child.clone());
        assert_eq!(shown(cx), at(&child, 40.));
        let kept = match another {
            "in the opened tab" => Some(child),
            "in its own tab" => Some(own.clone()),
            _ => None,
        };
        if let Some(tab) = kept.clone() {
            other = runtime
                .spawn(async move {
                    other.select_tab(&tab).await.unwrap();
                    hover(&mut other, &tab, 90.).await;
                    other
                })
                .await
                .unwrap();
        }
        let has_agent = |cx: &mut AsyncApp| {
            cx.read_entity(shell, |shell, _| {
                let mut rows = shell.frame().tabs().iter();
                rows.any(|row| row.tab == root && row.agent.is_some())
            })
        };
        wait_for(cx, "the shared tab's agent", |cx| {
            has_agent(cx).then_some(())
        })
        .await;
        type_into_next_menu(&native, &[("s", 1)], "Stop Sharing");
        right_click_row(cx, window, row);
        wait_for(cx, "the shared tab to lose its agent", |cx| {
            (!has_agent(cx)).then_some(())
        })
        .await;
        // The service tells the app of the grant's end before the row's
        // change, and the app takes its calls in order: this one came later.
        let tab = root.clone();
        other = runtime
            .spawn(async move {
                other.snapshot(&tab).await.unwrap();
                other
            })
            .await
            .unwrap();
        let kept = kept.and_then(|tab| at(&tab, 90.));
        assert_eq!(shown(cx), kept, "the other agent acted {another}");
    }
    runtime
        .spawn(async move {
            other.select_tab(&before).await.unwrap();
            for tab in opened {
                other.close_tab(&tab).await.unwrap();
            }
        })
        .await
        .unwrap();
    println!("ok stop_sharing_takes_only_that_agents_pointer");
}

async fn closing_window_releases_leases(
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
    let (token, active, other) = cx.read_entity(&shell, |shell, _| {
        let frame = shell.frame();
        let active = frame.active().unwrap().tab.clone();
        (
            shell.workspace_token().unwrap().to_owned(),
            active.clone(),
            frame
                .tabs()
                .iter()
                .find(|tab| tab.tab != active)
                .unwrap()
                .tab
                .clone(),
        )
    });
    let mut events = runtime
        .spawn(async move {
            Client::connect(socket, &token)
                .await
                .unwrap()
                .subscribe()
                .await
                .unwrap()
        })
        .await
        .unwrap();
    tab_control(&chrome);
    wait_for_lease(cx, &shell, &active, true).await;
    // The row's menu is native: typing picks its item by title.
    let items = type_into_next_menu(&native, &[("t", 17)], "Take control");
    right_click_row(cx, window, 0);
    wait_for_lease(cx, &shell, &other, true).await;
    assert_eq!(items.take(), ["Take control", "Copy for Agent"]);

    drop(shell);
    native.performClose(None);
    runtime
        .spawn(async move {
            tokio::time::timeout(Duration::from_secs(10), async {
                let mut held = [active.0, other.0]
                    .into_iter()
                    .collect::<std::collections::HashSet<_>>();
                while let Some(event) = events.next().await.unwrap() {
                    if let Event::HandedBack {
                        tab,
                        disconnected: true,
                    } = event
                    {
                        held.remove(&tab);
                        if held.is_empty() {
                            return;
                        }
                    }
                }
                panic!("the event stream ended before the shell released {held:?}");
            })
            .await
            .expect("closing the window releases both shell leases");
        })
        .await
        .unwrap();
    println!("ok closing_the_shell_releases_its_leases");
}

/// #813: an agent's `select_tab` mounts its tab without moving the
/// person's focus. Input alone (#189) never does.
async fn agent_selects_tabs(
    cx: &mut AsyncApp,
    window: ShellWindow,
    shell: &Entity<Shell>,
    agent: Client,
    shown: &WKWebView,
    hidden: &WKWebView,
    runtime: &tokio::runtime::Runtime,
) -> Client {
    let (first, second) = cx.read_entity(shell, |shell, _| {
        let tabs = shell.frame().tabs();
        (tabs[0].tab.clone(), tabs[1].tab.clone())
    });
    let native = shown.window().unwrap();
    let focus = native.firstResponder();
    let target = second.clone();
    let agent = runtime
        .spawn(async move {
            let mut agent = agent;
            agent.press(&target, None, "x").await.unwrap();
            agent
        })
        .await
        .unwrap();
    assert_eq!(mounted(cx, window).as_deref(), Some(shown));
    assert_ne!(hidden.window().as_deref(), Some(&*native));

    let target = second.clone();
    let agent = runtime
        .spawn(async move {
            let mut agent = agent;
            agent.select_tab(&target).await.unwrap();
            agent
        })
        .await
        .unwrap();
    // The call answers once the view is in the window.
    assert_eq!(mounted(cx, window).as_deref(), Some(hidden));
    wait_for(cx, "the shell to show the agent's tab", |cx| {
        cx.read_entity(shell, |shell, _| {
            (shell.frame().active().map(|tab| &tab.tab) == Some(&second)).then_some(())
        })
    })
    .await;
    assert_eq!(native.firstResponder(), focus, "focus stays where it was");

    let agent = runtime
        .spawn(async move {
            let mut agent = agent;
            agent.select_tab(&first).await.unwrap();
            agent
        })
        .await
        .unwrap();
    assert_eq!(mounted(cx, window).as_deref(), Some(shown));
    println!("ok select_tab_mounts_a_tab_and_input_does_not");
    agent
}

/// A page that counts the clicks and trusted drags that reach it, from zero
/// after a reload.
const WORKBENCH: &str = "data:text/html,<title>Bench</title><input aria-label=Name>\
    <button>Add</button><div role=button aria-label=Board style='width:200px;height:100px'></div>\
    <p id=log></p><script>\
    const n={clicks:0,drags:0};let down=false;\
    const draw=()=>{log.textContent=`clicks ${n.clicks} drags ${n.drags}`};\
    const board=document.querySelector('[role=button]');\
    document.querySelector('button').onclick=()=>{n.clicks++;draw()};\
    board.onmousedown=e=>{down=e.isTrusted};\
    board.onmousemove=e=>{if(down&&e.buttons==1)board.moved=true};\
    board.onmouseup=()=>{if(down&&board.moved)n.drags++;down=board.moved=false;draw()};\
    </script>";

/// #189: two agents click, type and drag in two background tabs of one
/// window at once, with no `select_tab`. The person's tab, key window and
/// focus stay, and a tab shown afterwards is the same live page.
async fn agents_work_in_background_tabs_at_once(
    cx: &mut AsyncApp,
    window: ShellWindow,
    shell: &Entity<Shell>,
    socket: PathBuf,
    shown: &WKWebView,
    runtime: &tokio::runtime::Runtime,
) {
    const ROUNDS: usize = 8;
    let (token, first) = cx.read_entity(shell, |shell, _| {
        (
            shell.workspace_token().unwrap().to_owned(),
            shell.frame().active().unwrap().tab.clone(),
        )
    });
    let native = shown.window().unwrap();
    let app = NSApplication::sharedApplication(MainThreadMarker::new().unwrap());
    let (focus, key) = (native.firstResponder(), app.keyWindow());
    let work = |name: &'static str| {
        let (socket, token) = (socket.clone(), token.clone());
        runtime.spawn(async move {
            let mut agent = Client::connect(&socket, &token).await.unwrap();
            let tab = agent.open_tab(Some(WORKBENCH)).await.unwrap();
            let snapshot = agent.snapshot(&tab).await.unwrap();
            let field = snapshot_ref(&snapshot, "textbox \"Name\"").to_owned();
            let add = snapshot_ref(&snapshot, "button \"Add\"").to_owned();
            let board = snapshot_ref(&snapshot, "button \"Board\"").to_owned();
            for _ in 0..ROUNDS {
                agent.click(&tab, &add).await.unwrap();
                agent.type_text(&tab, &field, name).await.unwrap();
                let path = vec![[20., 20.], [120., 60.]];
                agent
                    .pointer(
                        &tab,
                        &board,
                        Gesture::Drag { path },
                        Origin::Border,
                        Unit::Px,
                    )
                    .await
                    .unwrap();
            }
            let text = agent.snapshot(&tab).await.unwrap().content.text;
            assert!(
                text.contains(&format!("clicks {ROUNDS} drags {ROUNDS}")),
                "{text}"
            );
            assert!(text.contains(&name.repeat(ROUNDS)), "{text}");
            (agent, tab)
        })
    };
    let (ada, bo) = (work("ada"), work("bo"));
    while !(ada.is_finished() && bo.is_finished()) {
        assert_eq!(mounted(cx, window).as_deref(), Some(shown));
        assert_eq!(native.firstResponder(), focus);
        assert_eq!(app.keyWindow(), key);
        cx.read_entity(shell, |shell, _| {
            assert_eq!(shell.frame().active().unwrap().tab, first);
            assert_eq!(shell.agent_cursor(), None, "no cursor over another tab");
        });
        cx.background_executor()
            .timer(Duration::from_millis(5))
            .await;
    }
    let (mut agent, ada) = ada.await.unwrap();
    let (_, bo) = bo.await.unwrap();

    let target = ada.clone();
    let mut agent = runtime
        .spawn(async move {
            agent.select_tab(&target).await.unwrap();
            agent
        })
        .await
        .unwrap();
    let page = mounted(cx, window).expect("the agent's tab is shown");
    assert_ne!(&*page, shown);
    assert_eq!(
        page.frame().size,
        shown.frame().size,
        "the page area's size"
    );
    assert_eq!(
        javascript(&page, "log.textContent").await,
        format!("clicks {ROUNDS} drags {ROUNDS}"),
        "the live page, not a reload"
    );
    runtime
        .spawn(async move {
            agent.select_tab(&first).await.unwrap();
            agent.close_tab(&ada).await.unwrap();
            agent.close_tab(&bo).await.unwrap();
        })
        .await
        .unwrap();
    wait_for(cx, "the person's tab to come back alone", |cx| {
        let tabs = cx.read_entity(shell, |shell, _| shell.frame().tabs().len());
        (tabs == 2 && mounted(cx, window).as_deref() == Some(shown)).then_some(())
    })
    .await;
    println!("ok agents_work_in_background_tabs_at_once");
}

async fn check_shell_page(
    cx: &mut AsyncApp,
    window: ShellWindow,
    shell: Entity<Shell>,
    socket: PathBuf,
    fixtures: Fixtures,
    runtime: &tokio::runtime::Runtime,
) {
    let native = window
        .update(cx, |_, window, _| chrome(window).window().unwrap())
        .unwrap();
    let focus_tests = crate::native_focus::focus_tests_enabled();
    if focus_tests {
        let app = NSApplication::sharedApplication(MainThreadMarker::new().unwrap());
        wait_for(cx, "shell window to become key", |_| {
            (app.isActive() && native.isKeyWindow()).then_some(())
        })
        .await;
    } else {
        // An occluded GPUI window does not draw the frame that mounts WebKit.
        // The active app can raise its own windows over this inactive one at
        // any time during the run, so keep it above normal windows (#160).
        native.setLevel(NSFloatingWindowLevel);
        native.orderFrontRegardless();
        assert!(!native.isKeyWindow());
    }
    wait_for(cx, "default shell to connect to a hosted workspace", |cx| {
        cx.read_entity(&shell, |shell, _| shell.workspace_token().map(|_| ()))
    })
    .await;
    first_tab::open_first_tab(cx, &shell, window).await;
    let page = wait_for(cx, "the first tab to mount a WKWebView", |cx| {
        mounted(cx, window)
    })
    .await;
    if std::env::var_os("CLAST_TEST_ELEMENT_RECORDING_ONLY").is_some() {
        recording_clip::check(cx, window, &shell, &fixtures, &socket, runtime).await;
        return;
    }
    if std::env::var_os("CLAST_TEST_NOTE_PICKER_ONLY").is_some() {
        native_picker_queues_a_note_and_draws_its_marker(cx, window, &shell, &fixtures).await;
        return;
    }
    if std::env::var_os("CLAST_TEST_NOTE_LINK_ONLY").is_some() {
        link_sent_notes_in_the_panel(cx, window, &shell, &fixtures, socket, runtime).await;
        return;
    }
    let (token, tab) = cx.update(|cx| {
        let shell = shell.read(cx);
        (
            shell.workspace_token().unwrap().to_owned(),
            shell.frame().active().unwrap().tab.clone(),
        )
    });
    let traffic_socket = socket.clone();
    let traffic_token = token.clone();
    let (mut traffic_agent, traffic_tab) = runtime
        .spawn(async move {
            let mut agent = Client::connect(&traffic_socket, &traffic_token)
                .await
                .unwrap();
            let tab = traffic_evidence::request_tab(&mut agent).await;
            (agent, tab)
        })
        .await
        .unwrap();
    wait_for(cx, "the request fixture to be mounted", |cx| {
        let page = mounted(cx, window)?;
        // SAFETY: the retained view belongs to this AppKit thread.
        (unsafe { page.title() }.as_deref() == Some(&NSString::from_str("Sent"))).then_some(())
    })
    .await;
    let first = tab.clone();
    let mut traffic_agent = runtime
        .spawn(async move {
            traffic_evidence::check(&mut traffic_agent, &traffic_tab).await;
            traffic_agent.close_tab(&traffic_tab).await.unwrap();
            traffic_agent
        })
        .await
        .unwrap();
    wait_for(cx, "the original view to be mounted again", |cx| {
        (mounted(cx, window).as_ref() == Some(&page)).then_some(())
    })
    .await;
    // Closing the fixture selects the remaining tab before WebKit has
    // mounted it. An explicit agent selection requires that live view.
    runtime
        .spawn(async move { traffic_agent.select_tab(&first).await.unwrap() })
        .await
        .unwrap();
    check_join_prompt(cx, window, &page, &socket, &tab, runtime).await;
    ref_actions_show_the_agent_cursor(cx, window, &shell, &fixtures, socket.clone(), runtime).await;
    let original = tab.clone();
    let agent_socket = socket.clone();
    let url = fixtures.url("counter.html");
    let mut agent = runtime
        .spawn(async move {
            let mut agent = Client::connect(agent_socket, &token).await.unwrap();
            let tabs = agent.list_tabs().await.unwrap();
            assert_eq!(tabs.len(), 1, "launch opens exactly one tab");
            assert_eq!(tabs[0].tab, tab);
            agent.navigate(&tab, &url).await.unwrap();
            agent
        })
        .await
        .unwrap();
    wait_for(cx, "agent navigation to reach the mounted page", |_| {
        // SAFETY: The mounted view is retained on the AppKit thread.
        (unsafe { page.title() }.as_deref() == Some(&NSString::from_str("Counter"))).then_some(())
    })
    .await;
    wait_for(
        cx,
        "shell chrome to settle after the hosted navigation",
        |cx| {
            cx.read_entity(&shell, |shell, _| {
                shell
                    .frame()
                    .active()
                    .and_then(|tab| (tab.title == "Counter" && !tab.loading).then_some(()))
            })
        },
    )
    .await;
    assert_eq!(
        javascript(&page, "document.querySelector('h1').textContent").await,
        "Count: 0"
    );
    agent = takeover_and_hand_back(
        cx,
        window,
        &shell,
        (agent, original.clone()),
        &fixtures,
        runtime,
    )
    .await;
    assert_eq!(
        javascript(&page, "document.querySelector('h1').textContent").await,
        "Count: 1"
    );
    assert_eq!(mounted(cx, window).as_ref(), Some(&page));
    println!("ok agent_click_updates_the_default_shells_mounted_view");

    let native_window = page.window().unwrap();
    let original_size = page.frame().size;
    let original_scale = native_window.backingScaleFactor();
    if let Some(screen) = NSScreen::screens(MainThreadMarker::new().unwrap())
        .to_vec()
        .into_iter()
        .find(|screen| screen.backingScaleFactor() > original_scale)
    {
        let display = screen.visibleFrame();
        let mut frame = native_window.frame();
        frame.origin.x = display.origin.x + (display.size.width - frame.size.width) / 2.;
        frame.origin.y = display.origin.y + (display.size.height - frame.size.height) / 2.;
        native_window.setFrame_display(frame, true);
        let expected_scale = screen.backingScaleFactor();
        wait_for(cx, "AppKit and GPUI to pick up the HiDPI display", |cx| {
            let layout_scale = window
                .update(cx, |_, window, _| f64::from(window.scale_factor()))
                .unwrap();
            (native_window.backingScaleFactor() == expected_scale && layout_scale == expected_scale)
                .then_some(())
        })
        .await;
        assert_eq!(page.frame().size, original_size);
        println!(
            "ok moving_to_hidpi_preserves_page_points ({original_scale}x to {expected_scale}x)"
        );
    }
    native_window.setContentSize(NSSize::new(740., 520.));
    assert_ne!(
        page.frame().size,
        original_size,
        "the native view resizes before the next GPUI frame"
    );
    // SAFETY: WebKit is still mounted in its AppKit parent on this thread.
    let parent = unsafe { page.superview() }.unwrap();
    assert_eq!(page.frame(), parent.bounds());
    // The page card is inset from the sidebar and the window edges.
    assert_eq!(
        parent.frame().size.width,
        740. - SIDEBAR_WIDTH - 2. * PAGE_INSET
    );
    assert!((parent.frame().origin.y - PAGE_INSET).abs() < 1. && parent.frame().size.height < 520.);
    let scale = native_window.backingScaleFactor();
    assert!(
        (page.convertRectToBacking(page.bounds()).size.width / page.bounds().size.width - scale)
            .abs()
            < 0.01
    );

    key(
        &native_window,
        "L",
        37,
        NSEventModifierFlags::Command | NSEventModifierFlags::Shift,
    );
    wait_for(cx, "WebKit to receive focus from the address bar", |_| {
        let responder = native_window.firstResponder()?.downcast::<NSView>().ok()?;
        responder.isDescendantOf(&page).then_some(())
    })
    .await;
    assert_eq!(
        javascript(
            &page,
            "document.querySelector('#draft').focus(); document.activeElement.id"
        )
        .await,
        "draft"
    );
    key(&native_window, "x", 7, NSEventModifierFlags::empty());
    assert_eq!(
        javascript(&page, "document.querySelector('#draft').value").await,
        "x"
    );
    key(&native_window, "l", 37, NSEventModifierFlags::Command);
    // GPUI applies the focus change on a later turn of the run loop.
    wait_for(cx, "⌘L to focus the address bar", |cx| {
        window
            .update(cx, |_, window, cx| {
                shell.read(cx).address_has_focus(window, cx).then_some(())
            })
            .unwrap()
    })
    .await;
    assert!(
        window
            .update(cx, |_, window, cx| {
                shell.read(cx).address_has_focus(window, cx)
            })
            .unwrap()
    );
    assert_eq!(
        native_window
            .firstResponder()
            .unwrap()
            .downcast::<NSView>()
            .as_deref()
            .ok(),
        window
            .update(cx, |_, window, _| Some(Retained::from(chrome(window))))
            .unwrap()
            .as_deref(),
    );
    println!("ok native_focus_keyboard_resize_and_backing_scale ({scale}x)");
    if focus_tests {
        page_click_routes_edit_shortcuts(cx, window, &shell, &page).await;
        page_editing_keys_reach_the_field(cx, &page).await;
    } else {
        // Keep the tab persistence check independent of the Edit-menu scenario.
        javascript(&page, "document.querySelector('#draft').value = 'ac'").await;
        println!("skipped page_click_routes_edit_shortcuts (set CLAST_NATIVE_FOCUS_TESTS=1)");
        println!("skipped page_editing_keys_reach_the_field (set CLAST_NATIVE_FOCUS_TESTS=1)");
    }
    the_page_has_the_keys_again_after_the_server_form(cx, &page).await;

    let chrome = window
        .update(cx, |_, window, _| Retained::from(chrome(window)))
        .unwrap();
    let inspect = |window: &NSWindow| {
        key(
            window,
            "i",
            34,
            NSEventModifierFlags::Command | NSEventModifierFlags::Option,
        )
    };
    assert!(docked_inspector(&page).is_none());
    // WebKit persists a detach, including its own fallback while opening;
    // Developer Tools must dock anyway.
    // SAFETY: NSUserDefaults is thread-safe; both arguments are valid.
    unsafe {
        let defaults: Retained<AnyObject> =
            objc2::msg_send![objc2::class!(NSUserDefaults), standardUserDefaults];
        let key =
            NSString::from_str("__WebInspectorPageGroupLevel1__.WebKit2InspectorStartsAttached");
        let _: () = objc2::msg_send![&*defaults, setBool: false, forKey: &*key];
    }
    if focus_tests {
        inspect(&native_window);
    } else {
        choose_view_menu_item(cx, window, "Developer Tools").await;
    }
    wait_for_docked_inspector(cx, &page).await;
    assert!(
        !inspectable(&page),
        "the docked inspector needs no Safari access"
    );
    key(&native_window, "t", 17, NSEventModifierFlags::Command);
    wait_for(cx, "Home before opening the second page", |cx| {
        cx.read_entity(&shell, |shell, _| shell.home_visible().then_some(()))
    })
    .await;
    enter_address(&native_window, &fixtures.url("b"));
    let second = wait_for(cx, "second tab to replace the mounted view", |cx| {
        mounted(cx, window).filter(|mounted| mounted != &page)
    })
    .await;
    assert!(
        docked_inspector(&second).is_none(),
        "the inspector closes with its tab's view and is per tab"
    );
    click(&chrome, 70., tab_row(0));
    wait_for(cx, "first tab to remount the original view", |cx| {
        (mounted(cx, window).as_ref() == Some(&page)).then_some(())
    })
    .await;
    wait_for_docked_inspector(cx, &page).await;
    choose_view_menu_item(cx, window, "Developer Tools").await;
    assert!(
        docked_inspector(&page).is_none(),
        "Developer Tools closes it"
    );
    println!("ok developer_tools_dock_per_tab_and_close");

    assert!(!inspectable(&page));
    assert_eq!(
        view_menu_item("Allow Safari Inspection").state(),
        NSControlStateValueOff
    );
    choose_view_menu_item(cx, window, "Allow Safari Inspection").await;
    assert!(
        inspectable(&page),
        "the menu makes the active tab inspectable"
    );
    assert_eq!(
        view_menu_item("Allow Safari Inspection").state(),
        NSControlStateValueOn
    );
    click(&chrome, 70., tab_row(1));
    wait_for(cx, "second tab to replace the mounted view", |cx| {
        (mounted(cx, window).as_ref() == Some(&second)).then_some(())
    })
    .await;
    // SAFETY: Both retained views belong to this AppKit thread.
    assert!(unsafe { page.superview() }.is_none());
    assert!(!inspectable(&page), "an unmounted view is not inspectable");
    assert!(!inspectable(&second), "the setting is per tab");
    assert_eq!(
        view_menu_item("Allow Safari Inspection").state(),
        NSControlStateValueOff
    );
    click(&chrome, 70., tab_row(0));
    wait_for(cx, "first tab to remount the original view", |cx| {
        (mounted(cx, window).as_ref() == Some(&page)).then_some(())
    })
    .await;
    assert!(inspectable(&page), "the tab's setting survives a switch");
    assert_eq!(
        view_menu_item("Allow Safari Inspection").state(),
        NSControlStateValueOn
    );
    choose_view_menu_item(cx, window, "Allow Safari Inspection").await;
    assert!(!inspectable(&page), "Allow Safari Inspection turns it off");
    assert_eq!(
        view_menu_item("Allow Safari Inspection").state(),
        NSControlStateValueOff
    );
    println!("ok inspection_is_per_tab_and_can_be_turned_off");
    assert!(
        !page_has_focus(&page),
        "selecting a tab in the strip keeps focus in chrome"
    );
    assert!(unsafe { second.superview() }.is_none());
    assert_eq!(
        javascript(&page, "document.querySelector('#draft').value").await,
        "ac"
    );
    assert_eq!(
        javascript(&page, "document.querySelector('h1').textContent").await,
        "Count: 1"
    );
    println!("ok switching_tabs_preserves_the_live_document");
    let mut agent = agent_selects_tabs(cx, window, &shell, agent, &page, &second, runtime).await;
    agents_work_in_background_tabs_at_once(cx, window, &shell, socket.clone(), &page, runtime)
        .await;

    key(
        &native_window,
        "L",
        37,
        NSEventModifierFlags::Command | NSEventModifierFlags::Shift,
    );
    assert!(page_has_focus(&page));
    // The active row always shows its close button.
    click(&chrome, 179., tab_row(0));
    wait_for(cx, "close to mount the neighboring tab", |cx| {
        (mounted(cx, window).as_ref() == Some(&second)).then_some(())
    })
    .await;
    assert!(unsafe { page.superview() }.is_none());
    assert!(
        page_has_focus(&second),
        "closing the focused tab transfers page focus"
    );
    let (tabs, agent) = runtime
        .spawn(async move { (agent.list_tabs().await.unwrap(), agent) })
        .await
        .unwrap();
    assert_eq!(tabs.len(), 1);
    assert_ne!(tabs[0].tab, original);
    println!("ok closing_a_tab_detaches_its_view");

    let tab = tabs[0].tab.clone();
    choose_view_menu_item(cx, window, "Allow Safari Inspection").await;
    assert!(inspectable(&second));
    let sleep = cx.update(|cx| runtime.spawn(shell.read(cx).sleep_tab(&tab).unwrap()));
    sleep.await.unwrap().unwrap();
    assert!(unsafe { second.superview() }.is_none());
    assert_eq!(
        view_menu_item("Allow Safari Inspection").state(),
        NSControlStateValueOn
    );
    let wake = |mut agent: Client, tab: Tab| async move {
        // The shell's sleep returns before the service reads the view's
        // asleep event. A call that beats it reaches a view that is gone
        // and answers host_unavailable (see `AppKitHost::sleep`), so wake
        // only once the service counts the tab unloaded.
        let slept = async {
            while agent.usage().await.unwrap().unloaded_tabs == 0 {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        };
        tokio::time::timeout(Duration::from_secs(5), slept)
            .await
            .expect("the service records the sleep");
        agent.snapshot(&tab).await.unwrap();
        agent
    };
    let agent = runtime.spawn(wake(agent, tab.clone())).await.unwrap();
    let rebuilt = wait_for(cx, "woken tab to mount a rebuilt view", |cx| {
        mounted(cx, window).filter(|view| view != &second)
    })
    .await;
    wait_for(cx, "woken page to regain native focus", |_| {
        page_has_focus(&rebuilt).then_some(())
    })
    .await;
    assert!(inspectable(&rebuilt), "a woken tab keeps its inspection");
    println!("ok ready_event_remounts_a_woken_tab");

    if focus_tests {
        inspect(&native_window);
    } else {
        choose_view_menu_item(cx, window, "Developer Tools").await;
    }
    wait_for_docked_inspector(cx, &rebuilt).await;
    let sleep = cx.update(|cx| runtime.spawn(shell.read(cx).sleep_tab(&tab).unwrap()));
    sleep.await.unwrap().unwrap();
    let agent = runtime.spawn(wake(agent, tab.clone())).await.unwrap();
    let rebuilt = wait_for(cx, "woken tab to mount another rebuilt view", |cx| {
        mounted(cx, window).filter(|view| view != &rebuilt)
    })
    .await;
    wait_for_docked_inspector(cx, &rebuilt).await;
    println!("ok developer_tools_reopen_on_a_woken_tab");

    // Close it the way the inspector's own close button does.
    // SAFETY: `_inspector` and `close` exist where the inspector docked.
    unsafe {
        let inspector: Retained<AnyObject> = objc2::msg_send![&*rebuilt, _inspector];
        let _: () = objc2::msg_send![&*inspector, close];
    }
    assert!(docked_inspector(&rebuilt).is_none());
    window.update(cx, |_, window, _| window.refresh()).unwrap();
    cx.background_executor()
        .timer(Duration::from_millis(200))
        .await;
    let sleep = cx.update(|cx| runtime.spawn(shell.read(cx).sleep_tab(&tab).unwrap()));
    sleep.await.unwrap().unwrap();
    let agent = runtime.spawn(wake(agent, tab.clone())).await.unwrap();
    let rebuilt = wait_for(cx, "woken tab to mount a third rebuilt view", |cx| {
        mounted(cx, window).filter(|view| view != &rebuilt)
    })
    .await;
    // Opening takes about a second; give a wrongly reopened one time to dock.
    cx.background_executor().timer(Duration::from_secs(3)).await;
    assert!(
        docked_inspector(&rebuilt).is_none(),
        "developer tools the person closed stay closed after sleep"
    );
    drop(agent);
    println!("ok closed_developer_tools_stay_closed_after_sleep");

    key(&native_window, "l", 37, NSEventModifierFlags::Command);
    assert!(
        window
            .update(cx, |_, window, cx| shell
                .read(cx)
                .address_has_focus(window, cx))
            .unwrap()
    );
    let slot = unsafe { rebuilt.superview() }.unwrap();
    key(&native_window, "w", 13, NSEventModifierFlags::Command);
    wait_for(cx, "last tab to detach", |cx| {
        mounted(cx, window).is_none().then_some(())
    })
    .await;
    assert!(unsafe { rebuilt.superview() }.is_none());
    assert!(
        !slot
            .subviews()
            .to_vec()
            .iter()
            .any(|view| is_inspector(view)),
        "closing a tab closes its docked inspector"
    );
    println!("ok closing_the_last_tab_detaches_its_view");
    if focus_tests {
        wait_for(cx, "inspection commands to disable without tabs", |_| {
            ["Developer Tools", "Allow Safari Inspection"]
                .into_iter()
                .all(|title| !view_menu_item(title).isEnabled())
                .then_some(())
        })
        .await;
        println!("ok inspection_menu_items_need_a_tab");
    } else {
        println!("skipped inspection_menu_items_need_a_tab (set CLAST_NATIVE_FOCUS_TESTS=1)");
    }
    hosted_toolbar_controls_the_mounted_page(
        cx,
        window,
        &shell,
        &fixtures,
        socket.clone(),
        runtime,
    )
    .await;
    native_picker_queues_a_note_and_draws_its_marker(cx, window, &shell, &fixtures).await;
    notes_follow_the_active_tab(cx, window, &shell, &fixtures, socket.clone(), runtime).await;
    a_new_agent_gets_the_tabs_notes_with_the_code(cx, window, &shell, socket.clone(), runtime)
        .await;
    a_group_card_pages_through_separate_notes(
        cx,
        window,
        &shell,
        &fixtures,
        socket.clone(),
        runtime,
    )
    .await;
    link_sent_notes_in_the_panel(cx, window, &shell, &fixtures, socket.clone(), runtime).await;
    sidebar_collapses_to_a_rail(cx, window, &shell).await;
    a_sign_in_offers_to_save_the_login(cx, window, &shell, &fixtures, socket.clone(), runtime)
        .await;
    a_sign_in_that_keeps_its_address_offers_once_the_form_goes(
        cx,
        window,
        &shell,
        &fixtures,
        socket.clone(),
        runtime,
    )
    .await;
    a_login_form_offers_saved_logins(cx, window, &shell, &fixtures, socket.clone(), runtime).await;
    if std::env::var_os("CLAST_SHELL_CAPTURE_DIR").is_some() {
        claimed_notes_show_their_holder(cx, window, &shell, socket.clone(), runtime).await;
    }
    agent_cursor_follows_the_agents_pointer(cx, window, &shell, &fixtures, socket.clone(), runtime)
        .await;
    stop_sharing_takes_only_that_agents_pointer(
        cx,
        window,
        &shell,
        &fixtures,
        socket.clone(),
        runtime,
    )
    .await;
    recording_clip::check(cx, window, &shell, &fixtures, &socket, runtime).await;
    closing_window_releases_leases(cx, window, shell, socket, runtime).await;
}

async fn check_join_prompt(
    cx: &mut AsyncApp,
    window: ShellWindow,
    page: &WKWebView,
    socket: &std::path::Path,
    tab: &Tab,
    runtime: &tokio::runtime::Runtime,
) {
    let socket = socket.to_owned();
    let focus_tests = crate::native_focus::focus_tests_enabled();
    let pending = runtime.spawn(async move {
        let mut pairing = Client::pair(&socket).await.unwrap();
        let workspace = tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                let discovery = pairing.list_joinable().await.unwrap();
                assert!(discovery.host_connected);
                assert_eq!(discovery.workspaces.len(), 1);
                let workspace = discovery.workspaces.into_iter().next().unwrap();
                if !focus_tests || workspace.focused_unix_ms.is_some() {
                    break workspace;
                }
                tokio::time::sleep(Duration::from_millis(25)).await;
            }
        })
        .await
        .expect("the shell reports that its window is focused");
        assert_eq!(workspace.title, "Clast Browser");
        let grant = pairing
            .request_join(&workspace.workspace, "Example MCP agent")
            .await
            .unwrap();
        Client::connect(&socket, &grant.token)
            .await
            .unwrap()
            .list_tabs()
            .await
            .unwrap()
    });
    let height = page.frame().size.height;
    let banner_height = wait_for(cx, "join prompt to appear above the page", |_| {
        let difference = height - page.frame().size.height;
        (difference > 0.).then_some(difference)
    })
    .await;
    let chrome = window
        .update(cx, |_, window, _| Retained::<NSView>::from(chrome(window)))
        .unwrap();
    capture(&chrome.window().unwrap(), "join-prompt");
    click(
        &chrome,
        chrome.bounds().size.width - 40.,
        2. * TOOLBAR_Y + banner_height / 2.,
    );
    wait_for(cx, "join prompt to clear after Allow", |_| {
        (page.frame().size.height == height).then_some(())
    })
    .await;
    let tabs = pending.await.unwrap();
    assert_eq!(tabs.len(), 1);
    assert_eq!(&tabs[0].tab, tab);
    println!("ok allowing_a_join_grants_access_to_the_visible_workspace");
}

pub(crate) fn shell_mounts_the_default_workspace() {
    let focus_tests = crate::native_focus::focus_tests_enabled();
    // The form for a server asks this first. The real one could start
    // Tailscale's app.
    let programs = tempfile::tempdir().unwrap();
    std::os::unix::fs::symlink("/usr/bin/false", programs.path().join("tailscale")).unwrap();
    let path = std::env::var("PATH").unwrap_or_default();
    // SAFETY: no other thread runs yet.
    unsafe { std::env::set_var("PATH", format!("{}:{path}", programs.path().display())) };
    let activation_watch = (!focus_tests).then(crate::native_focus::ActivationWatch::start);
    let runtime = tokio::runtime::Runtime::new().unwrap();
    // `check_join_prompt` clicks Allow, so joins ask (#953).
    let prompt = "[sessions]\nauto_allow_join = \"off\"\n";
    let (daemon, endpoint) = runtime.block_on(crate::daemon::start_with_settings(Some(prompt)));
    let fixtures = runtime.block_on(serve_fixtures());
    assert!(endpoint.token.is_none());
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
                        check_shell_page(cx, window, shell, socket, fixtures, &runtime).await;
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
