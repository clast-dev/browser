//! Driving a native menu from a window test: a menu tracks the mouse in a
//! loop of its own, so the test's tasks wait until it closes, and the
//! person's keys come from AppKit's notification that it opened.

use std::cell::{Cell, RefCell};
use std::path::PathBuf;
use std::ptr::NonNull;
use std::rc::Rc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use block2::RcBlock;
use objc2::MainThreadMarker;
use objc2_app_kit::{
    NSApplication, NSControlStateValueOn, NSEvent, NSEventModifierFlags,
    NSEventTrackingRunLoopMode, NSEventType, NSMenu, NSMenuDidBeginTrackingNotification, NSScreen,
    NSWindow,
};
use objc2_foundation::{
    NSNotification, NSNotificationCenter, NSPoint, NSRect, NSRunLoop, NSString, NSTimer,
};

/// A key down on the app's event queue, where an open menu reads it.
fn post_key(window: isize, text: &str, code: u16) {
    let chars = NSString::from_str(text);
    let event = NSEvent::keyEventWithType_location_modifierFlags_timestamp_windowNumber_context_characters_charactersIgnoringModifiers_isARepeat_keyCode(
        NSEventType::KeyDown,
        NSPoint::ZERO,
        NSEventModifierFlags::empty(),
        0.,
        window,
        None,
        &chars,
        &chars,
        false,
        code,
    )
    .unwrap();
    NSApplication::sharedApplication(MainThreadMarker::new().unwrap())
        .postEvent_atStart(&event, false);
}

/// With `CLAST_SHELL_CAPTURE_DIR` set, the screen where the window is: an
/// open menu is a window of its own, which a window capture leaves out.
fn capture(window: NSRect, pick: &str) {
    static TAKEN: AtomicUsize = AtomicUsize::new(1);
    let Some(dir) = std::env::var_os("CLAST_SHELL_CAPTURE_DIR") else {
        return;
    };
    let taken = TAKEN.fetch_add(1, Ordering::Relaxed);
    // AppKit measures from the bottom of the first screen, screencapture
    // from its top.
    let screens = NSScreen::screens(MainThreadMarker::new().unwrap());
    let height = screens.firstObject().unwrap().frame().size.height;
    let top = height - window.origin.y - window.size.height;
    let region = format!(
        "{},{top},{},{}",
        window.origin.x, window.size.width, window.size.height
    );
    let status = std::process::Command::new("screencapture")
        .args(["-x", "-R", &region])
        .arg(PathBuf::from(dir).join(format!("menu-{taken}-{pick}.png")))
        .status()
        .unwrap();
    assert!(status.success(), "screencapture of the menu: {status}");
}

/// Once, when the next menu starts tracking: records its items (checked,
/// disabled and indented ones marked), types `keys` into it, and presses
/// Return once it highlights `pick`. A Return typed along with the keys can
/// confirm the item the menu opened on. A menu that does not highlight
/// `pick` within 10 s is closed.
pub fn type_into_next_menu(
    window: &NSWindow,
    keys: &'static [(&'static str, u16)],
    pick: &'static str,
) -> Rc<RefCell<Vec<String>>> {
    let (items, seen) = (Rc::new(RefCell::new(Vec::new())), Rc::new(Cell::new(false)));
    let (shown, number) = (items.clone(), window.windowNumber());
    let frame = window.frame();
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
        for (text, code) in keys {
            post_key(number, text, *code);
        }
        let deadline = Instant::now() + Duration::from_secs(10);
        // AppKit can drop a key posted as the menu opens: press Down again.
        let down = keys.last().filter(|(text, _)| *text == "\u{f701}");
        let again = Cell::new(Instant::now() + Duration::from_secs(1));
        let confirm = RcBlock::new(move |timer: NonNull<NSTimer>| {
            let highlighted = menu.highlightedItem().map(|item| item.title().to_string());
            if highlighted.as_deref() == Some(pick) {
                println!("the menu highlights {pick}: Return");
                capture(frame, pick);
                post_key(number, "\r", 36);
            } else if Instant::now() < deadline {
                if let Some((text, code)) = down
                    && Instant::now() >= again.get()
                {
                    post_key(number, text, *code);
                    again.set(Instant::now() + Duration::from_secs(1));
                }
                return;
            } else {
                eprintln!("the menu highlighted {highlighted:?}, never {pick}");
                menu.cancelTracking();
            }
            // SAFETY: AppKit lends the timer for the call.
            unsafe { timer.as_ref() }.invalidate();
        });
        // SAFETY: the timer fires on the main thread, where the menu stays,
        // and only while a menu tracks.
        unsafe {
            let timer = NSTimer::timerWithTimeInterval_repeats_block(0.01, true, &confirm);
            NSRunLoop::currentRunLoop().addTimer_forMode(&timer, NSEventTrackingRunLoopMode);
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
