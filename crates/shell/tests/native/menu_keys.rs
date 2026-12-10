//! Driving a native menu from a window test: a menu tracks the mouse in a
//! loop of its own, so the test's tasks wait until it closes, and the
//! person's keys come from AppKit's notification that it opened.

use std::cell::{Cell, RefCell};
use std::ptr::NonNull;
use std::rc::Rc;

use block2::RcBlock;
use objc2::MainThreadMarker;
use objc2_app_kit::{
    NSApplication, NSControlStateValueOn, NSEvent, NSEventModifierFlags, NSEventType, NSMenu,
    NSMenuDidBeginTrackingNotification, NSWindow,
};
use objc2_foundation::{NSNotification, NSNotificationCenter, NSPoint, NSString};

/// Once, when the next menu starts tracking: records its items (checked,
/// disabled and indented ones marked) and queues `keys` on the app's event
/// queue, where the menu reads them as typed.
pub fn type_into_next_menu(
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
