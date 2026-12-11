//! Driving a native menu from a window test: a menu tracks the mouse in a
//! loop of its own, so the test's tasks wait until it closes, and the
//! person's keys come from AppKit's notification that it opened.

use std::cell::{Cell, RefCell};
use std::ptr::NonNull;
use std::rc::Rc;
use std::time::{Duration, Instant};

use block2::RcBlock;
use objc2::MainThreadMarker;
use objc2_app_kit::{
    NSApplication, NSControlStateValueOn, NSEvent, NSEventModifierFlags,
    NSEventTrackingRunLoopMode, NSEventType, NSMenu, NSMenuDidBeginTrackingNotification, NSWindow,
};
use objc2_foundation::{
    NSNotification, NSNotificationCenter, NSPoint, NSRunLoop, NSString, NSTimer,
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
        let confirm = RcBlock::new(move |timer: NonNull<NSTimer>| {
            let highlighted = menu.highlightedItem().map(|item| item.title().to_string());
            if highlighted.as_deref() == Some(pick) {
                println!("the menu highlights {pick}: Return");
                post_key(number, "\r", 36);
            } else if Instant::now() < deadline {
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
