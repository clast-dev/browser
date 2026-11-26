//! `press` and `fill` send native input to a view in a window that is not
//! key, in an app that is not active: the page sees trusted events, and the
//! person's frontmost app, key window and cursor stay as they were.

use std::sync::Arc;
use std::time::Instant;

use clast_browser_engine::{Chord, Context, Engine, EngineError, TabId};
use clast_browser_engine_webkit::{WebKitContext, WebKitEngine};
use objc2::MainThreadMarker;
use objc2::MainThreadOnly;
use objc2_app_kit::{
    NSApplication, NSApplicationActivationPolicy, NSEvent, NSEventModifierFlags, NSEventType,
    NSMenu, NSMenuItem, NSView, NSWorkspace,
};
use objc2_foundation::{NSPoint, NSRect, NSRunLoop, NSSize, NSString};
use tokio::runtime::Runtime;

use super::picker::eval;
use super::{fixture_url, run_on_worker, test_window, wait_for_occlusion};

#[link(name = "CoreGraphics", kind = "framework")]
unsafe extern "C" {
    fn CGEventSourceSecondsSinceLastEventType(state: i32, event_type: u32) -> f64;
}

/// Seconds since the window server last saw any of `event_types`, from
/// hardware or from another process posting events (a person, or another
/// test driving this desktop). Events sent to a view never reach it.
pub(super) fn since_input(event_types: &[u32]) -> f64 {
    const COMBINED_SESSION_STATE: i32 = 0;
    event_types
        .iter()
        // SAFETY: a pure query of the window server's event counters.
        .map(|&t| unsafe { CGEventSourceSecondsSinceLastEventType(COMBINED_SESSION_STATE, t) })
        .fold(f64::INFINITY, f64::min)
}
pub(super) const ANY_INPUT: &[u32] = &[!0];
/// Mouse moved, and left, right and other mouse dragged.
pub(super) const POINTER_MOVES: &[u32] = &[5, 6, 7, 27];

/// What the person sees: their frontmost app, this app's key window and
/// activation, and where the cursor is.
#[derive(Debug, PartialEq)]
pub(super) struct Desktop {
    pub(super) frontmost: Option<i32>,
    pub(super) active: bool,
    pub(super) key_window: bool,
    pub(super) cursor: (f64, f64),
}

pub(super) fn desktop(mtm: MainThreadMarker) -> Desktop {
    let app = NSApplication::sharedApplication(mtm);
    let cursor = NSEvent::mouseLocation();
    Desktop {
        frontmost: NSWorkspace::sharedWorkspace()
            .frontmostApplication()
            .map(|a| a.processIdentifier()),
        active: app.isActive(),
        key_window: app.keyWindow().is_some(),
        cursor: (cursor.x, cursor.y),
    }
}

/// The engine's sources name nothing that moves the cursor, activates an
/// app or sends input through the window server.
pub(super) fn assert_no_desktop_input_apis() {
    const FORBIDDEN: &[&str] = &[
        "CGWarpMouseCursorPosition",
        "CGDisplayMoveCursorToPoint",
        "CGEventPost",
        "CGEventTapPostEvent",
        "CGAssociateMouseAndMouseCursorPosition",
        "postEvent",
        "activate",
        "NSRunningApplication",
        "makeKeyAndOrderFront",
        "makeKeyWindow",
    ];
    // This engine, and the view crate that hosts its views in the shell.
    let crate_dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR"));
    let mut dirs = vec![crate_dir.join("src"), crate_dir.join("../view/src")];
    while let Some(dir) = dirs.pop() {
        for entry in std::fs::read_dir(&dir).unwrap() {
            let path = entry.unwrap().path();
            if path.is_dir() {
                dirs.push(path);
                continue;
            }
            let text = std::fs::read_to_string(&path).unwrap();
            for name in FORBIDDEN {
                assert!(!text.contains(name), "{} uses {name}", path.display());
            }
        }
    }
}

fn chord(key: &str) -> Chord {
    key.parse().unwrap()
}

fn line_ref<'a>(text: &'a str, needle: &str) -> &'a str {
    let line = text
        .lines()
        .find(|line| line.contains(needle))
        .unwrap_or_else(|| panic!("snapshot has no {needle}: {text}"));
    super::ref_of(line)
}

struct Refs {
    name: String,
    notes: String,
    story: String,
    agree: String,
    code: String,
}

async fn refs(context: &WebKitContext, tab: &TabId) -> Refs {
    let text = context.snapshot(tab).await.unwrap().text;
    Refs {
        name: line_ref(&text, "textbox \"Name\"").to_owned(),
        notes: line_ref(&text, "textbox \"Notes\"").to_owned(),
        story: line_ref(&text, "textbox \"Story\"").to_owned(),
        agree: line_ref(&text, "checkbox \"Agree\"").to_owned(),
        code: line_ref(&text, "textbox \"Code\"").to_owned(),
    }
}

pub(super) fn exercise_keys(mtm: MainThreadMarker, runtime: &Runtime, run_loop: &NSRunLoop) {
    let own = std::process::id().cast_signed();
    let started = Instant::now();
    let before = desktop(mtm);
    assert!(!before.active, "the fixture starts inactive: {before:?}");
    assert_ne!(before.frontmost, Some(own));

    let engine = WebKitEngine::new(mtm);
    let (context, tab, other) = run_on_worker(runtime, run_loop, async move {
        let context = engine.create_context().await.unwrap();
        // As the shell's host does: input needs the view in a window.
        context.require_window_for_input();
        let tab = context
            .open_tab(Some(&fixture_url("editing.html")))
            .await
            .unwrap();
        let other = context
            .open_tab(Some(&fixture_url("counter.html")))
            .await
            .unwrap();
        (Arc::new(context), tab, other)
    });
    let view = context.view(mtm, &tab).unwrap();
    let frame = NSRect::new(NSPoint::ZERO, NSSize::new(480.0, 320.0));
    let window = test_window(mtm, frame);
    let parent = NSView::initWithFrame(NSView::alloc(mtm), frame);
    window.setContentView(Some(&parent));
    view.setFrame(frame);
    parent.addSubview(&view);
    window.center();
    window.orderFrontRegardless();
    wait_for_occlusion(run_loop, &window, false);
    assert!(!window.isKeyWindow());

    let keys = "keys.textContent";
    let shared = context.clone();
    let tab_id = tab.clone();
    run_on_worker(runtime, run_loop, async move {
        let refs = refs(&shared, &tab_id).await;
        shared
            .press(&tab_id, Some(&refs.notes), &chord("End"))
            .await
            .unwrap();
    });
    assert_eq!(
        eval(run_loop, &view, "document.activeElement.ariaLabel"),
        "Notes"
    );
    // A caret, so that only ⌘A can select the whole value.
    eval(
        run_loop,
        &view,
        "who.focus(); who.setSelectionRange(2, 2); \
         who.onkeyup = () => { who.dataset.up ??= who.selectionEnd - who.selectionStart; }; ''",
    );
    let shared = context.clone();
    let tab_id = tab.clone();
    run_on_worker(runtime, run_loop, async move {
        shared.press(&tab_id, None, &chord("Mod+A")).await.unwrap();
    });
    assert_eq!(eval(run_loop, &view, keys), "trusted a");
    let shared = context.clone();
    let tab_id = tab.clone();
    run_on_worker(runtime, run_loop, async move {
        // ⌘A then Delete empties the field; Delete alone would leave text.
        shared.press(&tab_id, None, &chord("Delete")).await.unwrap();
    });
    assert_eq!(eval(run_loop, &view, "who.value"), "");
    // ⌘A selected everything before its keyup, as a person's would.
    assert_eq!(eval(run_loop, &view, "who.dataset.up"), "10");
    assert_eq!(eval(run_loop, &view, keys), "trusted Delete");

    let record =
        "who.oninput = (e) => { who.dataset.input = `${e.isTrusted} ${e.inputType}`; }; ''";
    eval(run_loop, &view, record);
    let shared = context.clone();
    let tab_id = tab.clone();
    run_on_worker(runtime, run_loop, async move {
        let (context, tab) = (shared, tab_id);
        let refs = refs(&context, &tab).await;
        assert_eq!(context.fill(&tab, &refs.name, "x").await.unwrap(), "x");
    });
    assert_eq!(
        eval(run_loop, &view, "who.dataset.input"),
        "true insertText"
    );

    let shared = context.clone();
    let tab_id = tab.clone();
    run_on_worker(runtime, run_loop, async move {
        let (context, tab) = (shared, tab_id);
        let refs = refs(&context, &tab).await;
        let value = context.fill(&tab, &refs.code, "abc").await.unwrap();
        assert_eq!(value, "ABC", "fill reads the page's value back");
        assert_eq!(
            context.fill(&tab, &refs.notes, "new notes").await.unwrap(),
            "new notes"
        );
        assert_eq!(
            context.fill(&tab, &refs.story, "new story").await.unwrap(),
            "new story"
        );
        assert_eq!(context.fill(&tab, &refs.story, "").await.unwrap(), "");
        assert!(matches!(
            context.fill(&tab, &refs.agree, "x").await,
            Err(EngineError::NotInteractable(..))
        ));
        assert_eq!(context.fill(&tab, &refs.name, "").await.unwrap(), "");
    });
    // fill sends text, not key presses.
    assert_eq!(eval(run_loop, &view, keys), "trusted Delete");

    // A page that refuses edits in `beforeinput` keeps its value, whether
    // fill inserts text or clears the field.
    // A newline the editor holds as text reads back as one.
    let guard = "const notes = document.querySelector('textarea'); \
        notes.addEventListener('beforeinput', (e) => e.preventDefault()); notes.value = 'kept'; \
        const story = document.querySelector('[role=textbox]'); story.style.whiteSpace = 'pre'; \
        story.textContent = '\\n'; story.addEventListener('beforeinput', (e) => e.preventDefault()); ''";
    eval(run_loop, &view, guard);
    let shared = context.clone();
    let tab_id = tab.clone();
    run_on_worker(runtime, run_loop, async move {
        let refs = refs(&shared, &tab_id).await;
        assert_eq!(
            shared.fill(&tab_id, &refs.notes, "x").await.unwrap(),
            "kept"
        );
        assert_eq!(shared.fill(&tab_id, &refs.notes, "").await.unwrap(), "kept");
        assert_eq!(shared.fill(&tab_id, &refs.story, "x").await.unwrap(), "\n");
    });
    // So do blank lines made of line breaks alone.
    let blank = "(() => { const story = document.querySelector('[role=textbox]'); \
        story.style.whiteSpace = ''; story.innerHTML = '<br><br>'; return story.innerText; })()";
    let lines = eval(run_loop, &view, blank);
    assert!(!lines.is_empty());
    let shared = context.clone();
    let tab_id = tab.clone();
    run_on_worker(runtime, run_loop, async move {
        let refs = refs(&shared, &tab_id).await;
        assert_eq!(shared.fill(&tab_id, &refs.story, "x").await.unwrap(), lines);
    });

    // The person switches to another tab and back: the view leaves the
    // window and returns.
    let away = context.view(mtm, &other).unwrap();
    let typed =
        "`${who.value}|${keys.textContent}|${document.querySelector('[type=checkbox]').checked}`";
    let page_before = eval(run_loop, &view, typed);
    view.removeFromSuperview();
    away.setFrame(frame);
    parent.addSubview(&away);
    let shared = context.clone();
    let tab_id = tab.clone();
    run_on_worker(runtime, run_loop, async move {
        // Reads work on a detached view; input changes nothing (#813).
        let refs = refs(&shared, &tab_id).await;
        assert!(!shared.in_window(&tab_id).await.unwrap());
        let detached = |result: Result<(), EngineError>| {
            assert!(
                matches!(result, Err(EngineError::ViewNotMounted(_))),
                "{result:?}"
            );
        };
        detached(shared.press(&tab_id, None, &chord("x")).await);
        detached(shared.press(&tab_id, Some(&refs.name), &chord("x")).await);
        detached(shared.fill(&tab_id, &refs.name, "nope").await.map(drop));
        detached(shared.paste(&tab_id, Some(&refs.name), "nope").await);
        detached(shared.paste(&tab_id, None, "nope").await);
        detached(
            shared
                .select_option(&tab_id, &refs.name, "nope")
                .await
                .map(drop),
        );
        detached(shared.type_text(&tab_id, &refs.name, "nope").await);
        detached(shared.click(&tab_id, &refs.agree).await);
    });
    away.removeFromSuperview();
    parent.addSubview(&view);
    assert_eq!(view.window().as_deref(), Some(&*window));
    assert_eq!(eval(run_loop, &view, typed), page_before);

    let shared = context.clone();
    let tab_id = tab.clone();
    run_on_worker(runtime, run_loop, async move {
        let (context, tab) = (shared, tab_id);
        let refs = refs(&context, &tab).await;
        assert_eq!(
            context.fill(&tab, &refs.name, "Grac").await.unwrap(),
            "Grac"
        );
        context.press(&tab, None, &chord("e")).await.unwrap();
        context.press(&tab, None, &chord("Enter")).await.unwrap();
    });
    assert_eq!(eval(run_loop, &view, "out.textContent"), "Submitted Grace");
    assert_eq!(eval(run_loop, &view, keys), "trusted Enter");
    assert_eq!(eval(run_loop, &view, "document.activeElement.id"), "who");

    // A page that handles ⌘A itself keeps its own selection.
    eval(
        run_loop,
        &view,
        "who.setSelectionRange(1, 1); who.onkeydown = (e) => e.metaKey && e.preventDefault(); ''",
    );
    let shared = context.clone();
    let tab_id = tab.clone();
    run_on_worker(runtime, run_loop, async move {
        shared.press(&tab_id, None, &chord("Mod+A")).await.unwrap();
    });
    assert_eq!(
        eval(
            run_loop,
            &view,
            "`${who.selectionStart}-${who.selectionEnd}`"
        ),
        "1-1"
    );
    // So does one that stops the keydown before any other listener sees it.
    let shared = context.clone();
    let tab_id = tab.clone();
    run_on_worker(runtime, run_loop, async move {
        let shortcut = fixture_url("shortcut.html");
        shared.navigate(&tab_id, &shortcut).await.unwrap();
        shared.press(&tab_id, None, &chord("Mod+A")).await.unwrap();
    });
    let selection = "`${field.selectionStart}-${field.selectionEnd}`";
    assert_eq!(eval(run_loop, &view, selection), "2-2");
    // One that only stops the keydown still gets the shortcut's default.
    let shared = context.clone();
    let tab_id = tab.clone();
    run_on_worker(runtime, run_loop, async move {
        let shortcut = format!("{}?stop", fixture_url("shortcut.html"));
        shared.navigate(&tab_id, &shortcut).await.unwrap();
        shared.press(&tab_id, None, &chord("Mod+A")).await.unwrap();
    });
    assert_eq!(eval(run_loop, &view, selection), "0-4");
    paste_matches_the_chromium_engine(runtime, run_loop, &context, &tab, &view);

    let after = desktop(mtm);
    assert!(!after.active && !after.key_window, "{after:?}");
    assert!(!window.isKeyWindow());
    assert_ne!(after.frontmost, Some(own));
    // Someone else may use this desktop meanwhile; only then may the
    // frontmost app or cursor differ.
    let elapsed = started.elapsed().as_secs_f64();
    if since_input(ANY_INPUT) > elapsed {
        assert_eq!(after.frontmost, before.frontmost);
    } else if after.frontmost != before.frontmost {
        println!(
            "note: the frontmost app changed {:?} -> {:?} while someone used the desktop",
            before.frontmost, after.frontmost
        );
    }
    // Another process can also warp the cursor, which leaves no event to
    // attribute. The engine cannot: it holds no API that moves the cursor
    // or posts window-server events.
    if since_input(POINTER_MOVES) > elapsed && after.cursor != before.cursor {
        println!(
            "note: the cursor moved {:?} -> {:?} without a pointer event (another process warped it)",
            before.cursor, after.cursor
        );
    }
    assert_no_desktop_input_apis();
    let shared = context.clone();
    let tab_id = tab.clone();
    run_on_worker(runtime, run_loop, async move {
        // A page with no key handlers, so WebKit re-sends every keydown.
        let counter = fixture_url("counter.html");
        shared.navigate(&tab_id, &counter).await.unwrap();
    });
    if crate::native_focus::focus_tests_enabled() {
        unhandled_shortcuts_never_reach_the_apps_menu(mtm, runtime, run_loop, &context, &tab);
    } else {
        println!(
            "skipped unhandled_shortcuts_never_reach_the_apps_menu (set CLAST_NATIVE_FOCUS_TESTS=1)"
        );
    }
    window.close();
    println!("press_and_fill_send_trusted_input_without_focus passed");
}

/// The service acceptance test `paste_sends_a_paste_event_and_inserts_what_the_page_did_not_handle`,
/// on this engine: a synthetic `paste` event, then trusted native text
/// unless the page handled it.
fn paste_matches_the_chromium_engine(
    runtime: &Runtime,
    run_loop: &NSRunLoop,
    context: &Arc<WebKitContext>,
    tab: &TabId,
    view: &objc2_web_kit::WKWebView,
) {
    let (shared, tab_id) = (context.clone(), tab.clone());
    run_on_worker(runtime, run_loop, async move {
        let controls = fixture_url("controls.html");
        shared.navigate(&tab_id, &controls).await.unwrap();
        let text = shared.snapshot(&tab_id).await.unwrap().text;
        let note = line_ref(&text, "textbox \"Note\"").to_owned();
        shared.paste(&tab_id, Some(&note), "hello").await.unwrap();
        // Without a ref, into the element that has focus.
        shared.paste(&tab_id, None, " world").await.unwrap();
        // Nothing to insert, but the page still hears the event.
        shared.paste(&tab_id, None, "").await.unwrap();
        // A page that handles the paste itself gets the payload, and
        // nothing more is inserted.
        let rich = line_ref(&text, "textbox \"Rich\"").to_owned();
        shared.paste(&tab_id, Some(&rich), "data").await.unwrap();
        assert!(matches!(
            shared.paste(&tab_id, Some("e999999"), "x").await,
            Err(EngineError::UnknownRef(_))
        ));
    });
    // The event reaches the focused input inside an open shadow root. This
    // engine's snapshot gives that input no ref, so focus it by script.
    let inner = "document.querySelector('shadow-field').shadowRoot.querySelector('input')";
    eval(run_loop, view, &format!("{inner}.focus(); ''"));
    let (shared, tab_id) = (context.clone(), tab.clone());
    run_on_worker(runtime, run_loop, async move {
        shared.paste(&tab_id, None, "deep").await.unwrap();
    });
    assert_eq!(eval(run_loop, view, "note.value"), "hello world");
    assert_eq!(
        eval(run_loop, view, "log.textContent"),
        " synthetic paste hello insertText synthetic paste  world insertText synthetic paste  inner deep"
    );
    assert_eq!(eval(run_loop, view, "rich.textContent"), "handled data");
    assert_eq!(eval(run_loop, view, &format!("{inner}.value")), "");

    // A select hidden after its ref was issued takes no focus, so nothing
    // is chosen: Chromium's DOM.focus refuses it the same way.
    let (shared, tab_id) = (context.clone(), tab.clone());
    let size = run_on_worker(runtime, run_loop, async move {
        let text = shared.snapshot(&tab_id).await.unwrap().text;
        line_ref(&text, "\"Size\"").to_owned()
    });
    eval(
        run_loop,
        view,
        "size.value = 's'; size.style.display = 'none'; ''",
    );
    let (shared, tab_id) = (context.clone(), tab.clone());
    let hidden = run_on_worker(runtime, run_loop, async move {
        shared.select_option(&tab_id, &size, "m").await
    });
    assert!(
        matches!(hidden, Err(EngineError::NotInteractable(..))),
        "{hidden:?}"
    );
    assert_eq!(eval(run_loop, view, "size.value"), "s");
    println!("paste_matches_the_chromium_engine passed");
}

/// WebKit re-sends a keydown the page did not handle through
/// `[NSApp sendEvent:]`. In the shell, the active app, that would run its
/// menu shortcuts (⌘W closes a tab, ⌘Q quits). Menu shortcuts work only in
/// an active app, so this part activates the fixture briefly.
fn unhandled_shortcuts_never_reach_the_apps_menu(
    mtm: MainThreadMarker,
    runtime: &Runtime,
    run_loop: &NSRunLoop,
    context: &Arc<WebKitContext>,
    tab: &TabId,
) {
    let app = NSApplication::sharedApplication(mtm);
    let item = |title: &str, key: &str| {
        // SAFETY: a plain menu item on the AppKit thread, aimed at the app.
        let item = unsafe {
            NSMenuItem::initWithTitle_action_keyEquivalent(
                NSMenuItem::alloc(mtm),
                &NSString::from_str(title),
                Some(objc2::sel!(hide:)),
                &NSString::from_str(key),
            )
        };
        // SAFETY: the app outlives the menu.
        unsafe { item.setTarget(Some(&app)) };
        item
    };
    let menu = NSMenu::new(mtm);
    menu.addItem(&item("Hide", "h"));
    let top = NSMenuItem::new(mtm);
    top.setSubmenu(Some(&menu));
    let main = NSMenu::new(mtm);
    main.addItem(&top);
    app.setMainMenu(Some(&main));

    // A test binary starts without a Dock presence and cannot activate.
    let policy = app.activationPolicy();
    app.setActivationPolicy(NSApplicationActivationPolicy::Regular);
    let restore = || {
        app.setMainMenu(None);
        app.deactivate();
        app.setActivationPolicy(policy);
    };
    let activate = || {
        #[allow(deprecated)]
        app.activateIgnoringOtherApps(true);
        let deadline = Instant::now() + std::time::Duration::from_secs(3);
        while !app.isActive() && Instant::now() < deadline {
            super::pump(run_loop);
        }
        app.isActive()
    };
    let settle = || {
        for _ in 0..30 {
            super::pump(run_loop);
        }
    };
    if !activate() {
        restore();
        panic!("the fixture could not become active for the menu shortcut check");
    }
    // The same ⌘H sent through the app hides it: the menu is live.
    let command_h = NSEvent::keyEventWithType_location_modifierFlags_timestamp_windowNumber_context_characters_charactersIgnoringModifiers_isARepeat_keyCode(
        NSEventType::KeyDown,
        NSPoint::ZERO,
        NSEventModifierFlags::Command,
        0.,
        0,
        None,
        &NSString::from_str("h"),
        &NSString::from_str("h"),
        false,
        4,
    )
    .unwrap();
    app.sendEvent(&command_h);
    settle();
    let live = app.isHidden();
    app.unhide(None);
    if !live || !activate() {
        restore();
        panic!("the fixture could not verify that the menu handles ⌘H");
    }
    let shared = context.clone();
    let tab_id = tab.clone();
    run_on_worker(runtime, run_loop, async move {
        shared.press(&tab_id, None, &chord("Mod+H")).await.unwrap();
    });
    settle();
    let hidden = app.isHidden();
    app.unhide(None);
    restore();
    assert!(
        !hidden,
        "an agent's unhandled ⌘H ran the app's Hide menu item"
    );
    println!("unhandled_shortcuts_never_reach_the_apps_menu passed");
}
