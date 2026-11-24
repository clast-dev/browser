//! WebKit's own Web Inspector for a view, docked in the view's superview:
//! the private `_WKInspector` that wry/Tauri also use (`WKWebViewPrivate.h`,
//! `_WKInspector.h`). Every call checks its selectors, so a WebKit without
//! them reports the inspector as unavailable instead of crashing.

use std::time::Duration;

use dispatch2::{DispatchQueue, DispatchTime, MainThreadBound};
use objc2::rc::Retained;
use objc2::runtime::{NSObject, NSObjectProtocol};
use objc2::{MainThreadMarker, Message, msg_send, sel};
use objc2_web_kit::WKWebView;

/// The view's inspector, or `None` when this WebKit lacks a selector we use.
fn inspector(view: &WKWebView) -> Option<Retained<NSObject>> {
    if !view.respondsToSelector(sel!(_inspector)) {
        return None;
    }
    // SAFETY: the view responds to `_inspector`, which returns an object.
    let inspector: Option<Retained<NSObject>> = unsafe { msg_send![view, _inspector] };
    inspector.filter(|inspector| {
        [sel!(show), sel!(close), sel!(isConnected), sel!(isVisible)]
            .into_iter()
            .all(|selector| inspector.respondsToSelector(selector))
    })
}

/// Show the inspector. It appears asynchronously, docked at the bottom of
/// the view's superview by default. Returns `false` when unavailable.
pub fn show(view: &WKWebView) -> bool {
    let Some(inspector) = inspector(view) else {
        return false;
    };
    if !enable_developer_extras(view) {
        return false;
    }
    // SAFETY: `inspector` checked that it responds to `show`.
    unsafe { msg_send![&*inspector, show] }
    dock_when_visible(view, ATTACH_ATTEMPTS);
    true
}

/// About five seconds of checks; the frontend usually appears within one.
const ATTACH_ATTEMPTS: u32 = 50;

/// WebKit remembers a detached inspector and opens the next one detached
/// too, and it detaches by itself when the windows disagree while opening
/// (rdar://88358696). `attach` only works once the frontend is visible, so
/// dock it then. Stops once it is docked, closed, or out of attempts, so a
/// person who detaches it later keeps their choice.
fn dock_when_visible(view: &WKWebView, attempts: u32) {
    let Some(mtm) = MainThreadMarker::new() else {
        return;
    };
    let view = MainThreadBound::new(view.retain(), mtm);
    let check = move || {
        let mtm = MainThreadMarker::new().expect("the main queue runs on the AppKit thread");
        let view = view.into_inner(mtm);
        if !is_open(&view) || is_docked(&view) {
            return;
        }
        if is_visible(&view) {
            if let Some(inspector) = inspector(&view)
                && inspector.respondsToSelector(sel!(attach))
            {
                // SAFETY: the inspector responds to `attach`.
                unsafe { msg_send![&*inspector, attach] }
            }
        } else if attempts > 1 {
            dock_when_visible(&view, attempts - 1);
        }
    };
    if let Ok(when) = DispatchTime::try_from(Duration::from_millis(100)) {
        let _ = DispatchQueue::main().after(when, check);
    }
}

/// Close the inspector, which also undocks it from the superview. WebKit
/// ignores this when no inspector is open.
pub fn close(view: &WKWebView) {
    if let Some(inspector) = inspector(view) {
        // SAFETY: `inspector` checked that it responds to `close`.
        unsafe { msg_send![&*inspector, close] }
    }
}

/// Whether the inspector is open or opening, docked or in its own window.
/// `show` connects it at once; `close`, or its own close button, disconnects.
pub fn is_open(view: &WKWebView) -> bool {
    // SAFETY: `inspector` checked that it responds to `isConnected`.
    inspector(view).is_some_and(|inspector| unsafe { msg_send![&*inspector, isConnected] })
}

/// Whether the inspector's frontend has appeared. Showing takes about a
/// second after `show`.
fn is_visible(view: &WKWebView) -> bool {
    // SAFETY: `inspector` checked that it responds to `isVisible`.
    inspector(view).is_some_and(|inspector| unsafe { msg_send![&*inspector, isVisible] })
}

/// Whether the inspector is docked beside the view, so WebKit owns the
/// view's frame. WebKit adds its `WKInspectorWKWebView` (renamed by
/// key-value observing) to the view's superview; a detached inspector lives
/// in its own window instead.
pub fn is_docked(view: &WKWebView) -> bool {
    // SAFETY: AppKit owns the superview on the main thread.
    let Some(parent) = (unsafe { view.superview() }) else {
        return false;
    };
    is_visible(view)
        && parent.subviews().to_vec().iter().any(|sibling| {
            sibling
                .class()
                .name()
                .to_bytes()
                .windows(b"WKInspector".len())
                .any(|part| part == b"WKInspector")
        })
}

/// WebKit ignores `show` until the view's preferences allow developer
/// extras. The preferences object is shared with the live view.
fn enable_developer_extras(view: &WKWebView) -> bool {
    // SAFETY: every WKWebView has a configuration with preferences.
    let preferences: Retained<NSObject> = unsafe {
        let configuration: Retained<NSObject> = msg_send![view, configuration];
        msg_send![&*configuration, preferences]
    };
    if !preferences.respondsToSelector(sel!(_setDeveloperExtrasEnabled:)) {
        return false;
    }
    // SAFETY: the preferences respond to this BOOL setter.
    unsafe { msg_send![&*preferences, _setDeveloperExtrasEnabled: true] }
    true
}
