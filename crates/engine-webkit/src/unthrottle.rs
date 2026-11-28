//! Keeps pages nobody sees at full speed.
//!
//! WebKit marks a page visually idle when its view is hidden, covered, or
//! when WindowServer reports that the app's windows stopped changing. A
//! visually idle page gets 1 s timers, and its WebContent process may nap
//! below 1 Hz. Every tab switches that off at creation with the settings
//! WebKitTestRunner and Playwright use. Four are private WebKit API, so
//! each is applied only when the running WebKit still has it and reads
//! back as set. A missing one leaves the tab working but throttled, and
//! [`hidden_throttling`] reports it. WebKit before 627 still caps
//! frames at 30 per second while the windows are unchanged; no setting
//! lifts that.

use std::sync::Mutex;

use objc2::rc::Retained;
use objc2::runtime::{NSObject, NSObjectProtocol, Sel};
use objc2::{msg_send, sel};
use objc2_web_kit::{WKWebView, WKWebViewConfiguration};

/// Whether new tabs run at full speed when nobody sees them.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum HiddenThrottling {
    /// Every switch applied: full-rate timers, frames at 30 per second or more.
    Full,
    /// These switches are missing from the running WebKit or did not take.
    /// Hidden pages may slow to about one timer tick per second.
    Degraded(Vec<&'static str>),
}

static DEGRADED: Mutex<Vec<&'static str>> = Mutex::new(Vec::new());

/// What the most recent tab got. [`HiddenThrottling::Full`] before any tab.
pub fn hidden_throttling() -> HiddenThrottling {
    let missing = DEGRADED.lock().unwrap().clone();
    if missing.is_empty() {
        HiddenThrottling::Full
    } else {
        HiddenThrottling::Degraded(missing)
    }
}

/// `inactiveSchedulingPolicy` value that keeps a detached view running.
const POLICY_NONE: isize = 2;

/// A WebKit switch: the setter, the getter that reads it back, and the
/// value it must hold.
struct Switch {
    set: Sel,
    get: Sel,
    name: &'static str,
}

fn preference_switches() -> [Switch; 3] {
    [
        Switch {
            set: sel!(_setHiddenPageDOMTimerThrottlingEnabled:),
            get: sel!(_hiddenPageDOMTimerThrottlingEnabled),
            name: "_setHiddenPageDOMTimerThrottlingEnabled:",
        },
        Switch {
            set: sel!(_setPageVisibilityBasedProcessSuppressionEnabled:),
            get: sel!(_pageVisibilityBasedProcessSuppressionEnabled),
            name: "_setPageVisibilityBasedProcessSuppressionEnabled:",
        },
        Switch {
            set: sel!(setInactiveSchedulingPolicy:),
            get: sel!(inactiveSchedulingPolicy),
            name: "setInactiveSchedulingPolicy:",
        },
    ]
}

fn occlusion_switch() -> Switch {
    Switch {
        set: sel!(_setWindowOcclusionDetectionEnabled:),
        get: sel!(_windowOcclusionDetectionEnabled),
        name: "_setWindowOcclusionDetectionEnabled:",
    }
}

/// Applies each switch `responds` accepts with `apply`, which returns
/// whether it reads back as set, and lists the ones that are missing or
/// did not take.
fn apply_all(
    switches: &[Switch],
    responds: impl Fn(Sel) -> bool,
    mut apply: impl FnMut(&Switch) -> bool,
) -> Vec<&'static str> {
    switches
        .iter()
        .filter(|s| !(responds(s.set) && responds(s.get) && apply(s)))
        .map(|s| s.name)
        .collect()
}

/// Sets the preference switches on `config` before WebKit copies it.
///
/// # Safety
/// Call on the main thread with a configuration no view has used yet.
pub(crate) unsafe fn configure(config: &WKWebViewConfiguration) -> Vec<&'static str> {
    // SAFETY: `preferences` is a non-null WKPreferences on every macOS this
    // crate supports; the caller holds the main thread.
    let prefs: Retained<NSObject> = unsafe { msg_send![config, preferences] };
    let responds = |s| prefs.respondsToSelector(s);
    apply_all(&preference_switches(), responds, |s| {
        // SAFETY: each selector was checked above; the policy takes and
        // returns NSInteger, the others BOOL.
        unsafe {
            match s.name {
                "_setHiddenPageDOMTimerThrottlingEnabled:" => {
                    let _: () = msg_send![&*prefs, _setHiddenPageDOMTimerThrottlingEnabled: false];
                    let read: bool = msg_send![&*prefs, _hiddenPageDOMTimerThrottlingEnabled];
                    !read
                }
                "_setPageVisibilityBasedProcessSuppressionEnabled:" => {
                    let _: () =
                        msg_send![&*prefs, _setPageVisibilityBasedProcessSuppressionEnabled: false];
                    let read: bool =
                        msg_send![&*prefs, _pageVisibilityBasedProcessSuppressionEnabled];
                    !read
                }
                _ => {
                    let _: () = msg_send![&*prefs, setInactiveSchedulingPolicy: POLICY_NONE];
                    let read: isize = msg_send![&*prefs, inactiveSchedulingPolicy];
                    read == POLICY_NONE
                }
            }
        }
    })
}

/// Stops `view` treating unchanged or covered windows as hidden, and
/// records what this tab got.
///
/// # Safety
/// Call on the main thread before the view loads anything.
pub(crate) unsafe fn finish(view: &WKWebView, mut missing: Vec<&'static str>) {
    let responds = |s| view.respondsToSelector(s);
    missing.extend(apply_all(&[occlusion_switch()], responds, |_| {
        // SAFETY: checked above; BOOL in, BOOL out.
        unsafe {
            let _: () = msg_send![view, _setWindowOcclusionDetectionEnabled: false];
            let read: bool = msg_send![view, _windowOcclusionDetectionEnabled];
            !read
        }
    }));
    let mut degraded = DEGRADED.lock().unwrap();
    if !missing.is_empty() && *degraded != missing {
        eprintln!(
            "clast-browser: WebKit lacks {}; hidden tabs may slow to 1 timer tick per second",
            missing.join(", ")
        );
    }
    *degraded = missing;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_missing_or_stuck_switch_is_reported_and_not_sent() {
        let switches = preference_switches();
        let gone = sel!(_setPageVisibilityBasedProcessSuppressionEnabled:);
        let mut sent = Vec::new();
        let missing = apply_all(
            &switches,
            |s| s != gone,
            |s| {
                sent.push(s.name);
                s.set != sel!(setInactiveSchedulingPolicy:)
            },
        );
        assert_eq!(
            missing,
            [
                "_setPageVisibilityBasedProcessSuppressionEnabled:",
                "setInactiveSchedulingPolicy:"
            ]
        );
        assert!(!sent.contains(&"_setPageVisibilityBasedProcessSuppressionEnabled:"));
        assert_eq!(apply_all(&switches, |_| true, |_| true), Vec::<&str>::new());
    }
}
