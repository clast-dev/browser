//! Native key and text input for `press` and `fill`. The events go straight
//! to the tab's view, never through the window server, so the page sees
//! trusted input while the person's frontmost app, key window and cursor
//! stay as they are. The view needs no focus and its app no activation.

use clast_browser_engine::{ALT, CONTROL, Chord, META, Result, SHIFT};
use objc2::rc::Retained;
use objc2::runtime::AnyObject;
use objc2::{MainThreadOnly as _, msg_send};
use std::cell::{OnceCell, RefCell};
use std::ptr::{self, NonNull};

use block2::RcBlock;
use objc2_app_kit::{NSCursor, NSEvent, NSEventMask, NSEventModifierFlags, NSEventType};
use objc2_foundation::{NSPoint, NSProcessInfo, NSRange, NSString};
use objc2_web_kit::{
    WKContentWorld, WKUserScript, WKUserScriptInjectionTime, WKWebView, WKWebViewConfiguration,
};

use crate::page::{engine as page_error, evaluate_script};

/// `(DOM code, macOS virtual key code, characters, extra flags)` for keys
/// whose characters are not the text they type.
const NAMED: &[(&str, u16, &str, bool)] = &[
    ("Enter", 36, "\r", false),
    ("Tab", 48, "\t", false),
    ("Backspace", 51, "\u{7f}", false),
    ("Delete", 117, "\u{f728}", true),
    ("Escape", 53, "\u{1b}", false),
    ("Space", 49, " ", false),
    ("ArrowLeft", 123, "\u{f702}", true),
    ("ArrowUp", 126, "\u{f700}", true),
    ("ArrowRight", 124, "\u{f703}", true),
    ("ArrowDown", 125, "\u{f701}", true),
    ("Home", 115, "\u{f729}", true),
    ("End", 119, "\u{f72b}", true),
    ("PageUp", 116, "\u{f72c}", true),
    ("PageDown", 121, "\u{f72d}", true),
];

/// ANSI virtual key codes of `a`…`z`, then `0`…`9`.
const LETTERS: [u16; 26] = [
    0, 11, 8, 2, 14, 3, 5, 4, 34, 38, 40, 37, 46, 45, 31, 35, 12, 15, 1, 17, 32, 9, 13, 7, 16, 6,
];
const DIGITS: [u16; 10] = [29, 18, 19, 20, 21, 23, 22, 26, 28, 25];

/// The fields of the `NSEvent` a chord sends.
#[derive(Debug, PartialEq)]
pub(crate) struct NativeKey {
    pub code: u16,
    pub characters: String,
    pub unmodified: String,
    pub flags: NSEventModifierFlags,
}

pub(crate) fn native(chord: &Chord) -> NativeKey {
    let modifiers = chord.modifiers(true);
    let mut flags = NSEventModifierFlags::empty();
    for (bit, flag) in [
        (ALT, NSEventModifierFlags::Option),
        (CONTROL, NSEventModifierFlags::Control),
        (META, NSEventModifierFlags::Command),
        (SHIFT, NSEventModifierFlags::Shift),
    ] {
        if modifiers & bit != 0 {
            flags |= flag;
        }
    }
    let key = &chord.key;
    if let Some(&(_, code, characters, function)) = NAMED.iter().find(|n| n.0 == key.code.as_str())
    {
        if function {
            flags |= NSEventModifierFlags::Function;
        }
        if code >= 123 {
            flags |= NSEventModifierFlags::NumericPad;
        }
        // AppKit spells Shift+Tab as back-tab.
        let characters = if code == 48 && modifiers & SHIFT != 0 {
            "\u{19}"
        } else {
            characters
        };
        return NativeKey {
            code,
            characters: characters.to_owned(),
            unmodified: characters.to_owned(),
            flags,
        };
    }
    let c = key.key.chars().next().unwrap_or_default();
    let lower = c.to_ascii_lowercase();
    let code = if lower.is_ascii_lowercase() {
        LETTERS[usize::from(lower as u8 - b'a')]
    } else {
        DIGITS[usize::from(c as u8 - b'0')]
    };
    let unmodified = key.key.clone();
    // Control turns a letter into its control character, which AppKit's
    // key bindings read (Control+A moves to the line's start).
    let characters = if modifiers & CONTROL != 0 && lower.is_ascii_lowercase() {
        char::from(lower as u8 & 0x1f).to_string()
    } else {
        unmodified.clone()
    };
    NativeKey {
        code,
        characters,
        unmodified,
        flags,
    }
}

/// `Mod+A` on macOS: a menu shortcut, which the view never sees as one.
fn selects_all(chord: &Chord) -> bool {
    chord.modifiers(true) == META && chord.key.code == "KeyA"
}

/// Keeps the latest trusted keydown, so that its `defaultPrevented` can be
/// read once the page has handled it. Installed at document start, its
/// window capture listener runs before any of the page's, so a page that
/// stops the event cannot hide it.
const LISTEN: &str = "(() => { const s = (globalThis.__clastKeys ??= {}); \
    if (!s.listening) { s.listening = true; addEventListener('keydown', (e) => { \
    if (e.isTrusted) s.down = e; }, true); } return 'listening'; })()";
/// Forgets the previous keydown before a press.
const ARM: &str = "(() => { const s = globalThis.__clastKeys; if (!s) return 'unarmed'; \
    s.down = null; return 'armed'; })()";
/// A keydown the listener never saw (no listener in this document) is left
/// to the page.
const PREVENTED: &str = "String(globalThis.__clastKeys?.down?.defaultPrevented ?? true)";

/// Adds the keydown listener to every main-frame document of views made
/// with `config`, in the native client's isolated world.
pub(crate) fn install(config: &WKWebViewConfiguration) {
    let mtm = config.mtm();
    // SAFETY: the configuration is being built on the AppKit thread.
    unsafe {
        let script = WKUserScript::initWithSource_injectionTime_forMainFrameOnly_inContentWorld(
            WKUserScript::alloc(mtm),
            &NSString::from_str(LISTEN),
            WKUserScriptInjectionTime::AtDocumentStart,
            true,
            &WKContentWorld::defaultClientWorld(mtm),
        );
        config.userContentController().addUserScript(&script);
    }
}

/// A round trip through the page's process. WebKit sends a view's key
/// events and scripts to it in order, so its answer follows the events.
const SETTLE: &str = "'settled'";

/// Presses `chord` in the view's focused element. `ready` runs right
/// before the keydown, after the arming script: an error sends no key.
pub(crate) fn press(
    view: Retained<WKWebView>,
    chord: Chord,
    ready: impl FnOnce(&WKWebView) -> Result<()> + 'static,
    done: impl FnOnce(Result<()>) + 'static,
) {
    let select_all = selects_all(&chord);
    let key = native(&chord);
    let arm = if select_all { ARM } else { SETTLE };
    evaluate_script(&view.clone(), arm, move |armed| {
        if let Err(e) = armed.and_then(|_| ready(&view)) {
            done(Err(e));
            return;
        }
        // A keydown handler's dialog ends the call; the select-all below
        // would then come after the answer, as input nobody waits for.
        let dialogs = crate::dialog::opened_count(&view);
        let down_event = match send(&view, &key, NSEventType::KeyDown) {
            Ok(event) => event,
            Err(e) => {
                done(Err(e));
                return;
            }
        };
        let after_down = if select_all { PREVENTED } else { SETTLE };
        evaluate_script(&view.clone(), after_down, move |down| {
            // An unhandled ⌘A selects all, as the Edit menu would, before
            // the key comes up. WebKit runs the command before the keyup.
            if select_all
                && down.as_deref().is_ok_and(|p| p == "false")
                && crate::dialog::opened_count(&view) == dialogs
            {
                // SAFETY: WKWebView implements `selectAll:`, on the main
                // thread, and takes a nil sender.
                unsafe {
                    let _: () = msg_send![&*view, selectAll: None::<&AnyObject>];
                }
            }
            // The key comes up even when the page failed to answer.
            let up = send(&view, &key, NSEventType::KeyUp);
            // WebKit's answer to each key event, and so any re-send, comes
            // before this script's.
            evaluate_script(&view.clone(), SETTLE, move |settled| {
                let mut events = vec![down_event];
                events.extend(up.as_ref().ok().cloned());
                finish(&events);
                done(down.and(up.map(|_| ())).and(settled).map(|_| ()));
            });
        });
    });
}

/// Inserts `text` at the view's selection, as typing or a paste does.
pub(crate) fn insert_text(
    view: Retained<WKWebView>,
    text: &str,
    done: impl FnOnce(Result<()>) + 'static,
) {
    let text = NSString::from_str(text);
    // `NSNotFound` as the location means the current selection.
    let selection = NSRange::new(isize::MAX as usize, 0);
    // SAFETY: WKWebView implements NSTextInputClient on the main thread.
    unsafe {
        let _: () = msg_send![&*view, insertText: &*text, replacementRange: selection];
    }
    evaluate_script(&view.clone(), SETTLE, move |r| done(r.map(|_| ())));
}

/// Deletes the view's selection with the native editing command, so the
/// page gets the same cancelable `beforeinput` as a person's Backspace.
pub(crate) fn delete_selection(view: Retained<WKWebView>, done: impl FnOnce(Result<()>) + 'static) {
    // SAFETY: WKWebView implements the standard `deleteBackward:` action on
    // the main thread and takes a nil sender.
    unsafe {
        let _: () = msg_send![&*view, deleteBackward: None::<&AnyObject>];
    }
    evaluate_script(&view.clone(), SETTLE, move |r| done(r.map(|_| ())));
}

thread_local! {
    /// Key events this module made whose press is still running.
    static SENT: RefCell<Vec<Retained<NSEvent>>> = const { RefCell::new(Vec::new()) };
    static MONITOR: OnceCell<Option<Retained<AnyObject>>> = const { OnceCell::new() };
}

/// WebKit re-sends a keydown the page did not handle through
/// `[NSApp sendEvent:]`, where it would reach the host app's menus (⌘W, ⌘Q)
/// and the person's key window. A local monitor sees every event sent that
/// way and drops the ones this module made.
fn drop_resends() {
    MONITOR.with(|monitor| {
        monitor.get_or_init(|| {
            let block = RcBlock::new(|event: NonNull<NSEvent>| -> *mut NSEvent {
                let ours =
                    SENT.with_borrow(|sent| sent.iter().any(|e| ptr::eq(&**e, event.as_ptr())));
                if ours {
                    ptr::null_mut()
                } else {
                    event.as_ptr()
                }
            });
            let mask = NSEventMask::KeyDown | NSEventMask::KeyUp;
            // SAFETY: on the main thread; the block returns the event it was
            // given or null, and AppKit copies it.
            unsafe { NSEvent::addLocalMonitorForEventsMatchingMask_handler(mask, &block) }
        });
    });
}

/// Ends a press: its events are no longer in flight, and the cursor WebKit
/// hid for a handled keydown shows again.
fn finish(events: &[Retained<NSEvent>]) {
    SENT.with_borrow_mut(|sent| sent.retain(|e| !events.iter().any(|f| ptr::eq(&**e, &**f))));
    NSCursor::setHiddenUntilMouseMoves(false);
}

fn send(view: &WKWebView, key: &NativeKey, kind: NSEventType) -> Result<Retained<NSEvent>> {
    let window = view.window().map_or(0, |w| w.windowNumber());
    let characters = NSString::from_str(&key.characters);
    let unmodified = NSString::from_str(&key.unmodified);
    let event = NSEvent::keyEventWithType_location_modifierFlags_timestamp_windowNumber_context_characters_charactersIgnoringModifiers_isARepeat_keyCode(
        kind,
        NSPoint::ZERO,
        key.flags,
        NSProcessInfo::processInfo().systemUptime(),
        window,
        None,
        &characters,
        &unmodified,
        false,
        key.code,
    )
    .ok_or_else(|| page_error("AppKit made no key event"))?;
    drop_resends();
    SENT.with_borrow_mut(|sent| sent.push(event.clone()));
    if kind == NSEventType::KeyUp {
        view.keyUp(&event);
    // ⌘ shortcuts reach a view as key equivalents first; WebKit hands the
    // page those it does not perform back as ordinary key presses.
    } else if !(key.flags.contains(NSEventModifierFlags::Command)
        && view.performKeyEquivalent(&event))
    {
        view.keyDown(&event);
    }
    Ok(event)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn key(chord: &str) -> NativeKey {
        native(&chord.parse().unwrap())
    }

    #[test]
    fn chords_become_appkit_key_events() {
        let enter = key("Enter");
        assert_eq!((enter.code, enter.characters.as_str()), (36, "\r"));
        assert!(enter.flags.is_empty());
        let delete = key("Delete");
        assert_eq!((delete.code, delete.characters.as_str()), (117, "\u{f728}"));
        assert_eq!(delete.flags, NSEventModifierFlags::Function);
        let left = key("Shift+ArrowLeft");
        assert_eq!(
            left.flags,
            NSEventModifierFlags::Shift
                | NSEventModifierFlags::Function
                | NSEventModifierFlags::NumericPad
        );
        let all = key("Mod+A");
        assert_eq!(
            (all.code, all.characters.as_str(), all.unmodified.as_str()),
            (0, "a", "a")
        );
        assert_eq!(all.flags, NSEventModifierFlags::Command);
        let line_start = key("Control+A");
        assert_eq!(line_start.characters, "\u{1}");
        assert_eq!(key("Shift+Z").unmodified, "Z");
        assert_eq!(key("Shift+Tab").characters, "\u{19}");
        assert_eq!(key("7").code, 26);
    }

    #[test]
    fn only_mod_a_selects_all() {
        assert!(selects_all(&"Mod+A".parse().unwrap()));
        assert!(selects_all(&"Meta+a".parse().unwrap()));
        assert!(!selects_all(&"Mod+Shift+A".parse().unwrap()));
        assert!(!selects_all(&"Control+A".parse().unwrap()));
    }
}
