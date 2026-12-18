//! A mouse's back and forward buttons, through the app's event dispatch:
//! never the window server, so nothing else sees them.

use std::ffi::c_void;

use objc2::encode::{Encoding, RefEncode};
use objc2::{ClassType as _, MainThreadMarker, msg_send, rc::Retained};
use objc2_app_kit::{NSApplication, NSEvent, NSEventModifierFlags, NSEventType, NSView};
use objc2_foundation::NSPoint;

pub const BACK: i64 = 3;
pub const FORWARD: i64 = 4;

/// An opaque Core Graphics event.
#[repr(C)]
struct CGEvent {
    _private: [u8; 0],
}

// SAFETY: `CGEventRef`, as AppKit declares `CGEvent` and `eventWithCGEvent:`.
unsafe impl RefEncode for CGEvent {
    const ENCODING_REF: Encoding = Encoding::Pointer(&Encoding::Struct("__CGEvent", &[]));
}

#[link(name = "CoreGraphics", kind = "framework")]
unsafe extern "C" {
    fn CGEventCreateCopy(event: *const CGEvent) -> *mut CGEvent;
    fn CGEventSetIntegerValueField(event: *mut CGEvent, field: u32, value: i64);
}

#[link(name = "CoreFoundation", kind = "framework")]
unsafe extern "C" {
    fn CFRelease(object: *const c_void);
}

/// Presses and releases mouse button `button` in the middle of `view`.
pub fn press(view: &NSView, button: i64) {
    let window = view.window().unwrap();
    let bounds = view.bounds();
    let middle = NSPoint::new(
        bounds.origin.x + bounds.size.width / 2.0,
        bounds.origin.y + bounds.size.height / 2.0,
    );
    let point = view.convertPoint_toView(middle, None);
    let app = NSApplication::sharedApplication(MainThreadMarker::new().unwrap());
    for kind in [NSEventType::OtherMouseDown, NSEventType::OtherMouseUp] {
        let event = NSEvent::mouseEventWithType_location_modifierFlags_timestamp_windowNumber_context_eventNumber_clickCount_pressure(
            kind, point, NSEventModifierFlags::empty(), 0., window.windowNumber(), None, 1, 1, 1.,
        )
        .unwrap();
        app.sendEvent(&with_button(&event, button));
    }
}

/// `event` from mouse button `button`, which AppKit's constructor cannot say.
fn with_button(event: &NSEvent, button: i64) -> Retained<NSEvent> {
    const BUTTON_NUMBER: u32 = 3;
    // SAFETY: the copy is ours to change and release; NSEvent retains what
    // it wraps.
    let event = unsafe {
        let original: *mut CGEvent = msg_send![event, CGEvent];
        let copy = CGEventCreateCopy(original);
        CGEventSetIntegerValueField(copy, BUTTON_NUMBER, button);
        let event: *mut NSEvent = msg_send![NSEvent::class(), eventWithCGEvent: copy];
        let event = Retained::retain(event);
        CFRelease(copy.cast());
        event
    }
    .expect("AppKit wraps the event");
    assert_eq!(event.buttonNumber(), button as isize);
    event
}
