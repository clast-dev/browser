//! Keeps WebKit views that nobody sees running.
//!
//! WebKit treats a view as hidden when it is in no window, or in a window
//! that is not on screen: timers drop below 1 Hz and `requestAnimationFrame`
//! stops. A view parked here stays in an ordered-in window, so the page
//! keeps its timers and frames. The window is 1 point, fully transparent,
//! ignores the mouse, never becomes key or main, floats above normal
//! windows so they cannot occlude it, and joins every Space, so the person
//! never sees or reaches it and the app never comes to the front.
//!
//! WebKit still throttles a parked page once the app's windows stop
//! changing or something covers this one; `unthrottle` switches that off.
//! `docs/view-hosting.md` ("Hidden WebKit tabs") has the measurements.

use objc2::rc::Retained;
use objc2::{MainThreadMarker, MainThreadOnly};
use objc2_app_kit::{
    NSBackingStoreType, NSStatusWindowLevel, NSView, NSWindow, NSWindowCollectionBehavior,
    NSWindowStyleMask,
};
use objc2_foundation::{NSPoint, NSRect, NSSize};

/// The window parked views live in. Dropping it closes the window, and the
/// views it still holds go back to being hidden.
pub struct Backstage {
    window: Retained<NSWindow>,
}

impl Backstage {
    pub fn new(mtm: MainThreadMarker) -> Self {
        let frame = NSRect::new(NSPoint::ZERO, NSSize::new(1.0, 1.0));
        // SAFETY: this is the AppKit thread; `Retained` owns the window, so
        // AppKit must not release it on close. A borderless window never
        // becomes key or main.
        let window = unsafe {
            let window = NSWindow::initWithContentRect_styleMask_backing_defer(
                NSWindow::alloc(mtm),
                frame,
                NSWindowStyleMask::Borderless,
                NSBackingStoreType::Buffered,
                false,
            );
            window.setReleasedWhenClosed(false);
            window
        };
        window.setAlphaValue(0.0);
        window.setOpaque(false);
        window.setHasShadow(false);
        window.setIgnoresMouseEvents(true);
        window.setLevel(NSStatusWindowLevel);
        window.setCollectionBehavior(
            NSWindowCollectionBehavior::CanJoinAllSpaces
                | NSWindowCollectionBehavior::Stationary
                | NSWindowCollectionBehavior::IgnoresCycle
                | NSWindowCollectionBehavior::FullScreenAuxiliary,
        );
        // Ordering in without making the window key leaves the frontmost
        // app as it is.
        window.orderFrontRegardless();
        Self { window }
    }

    /// Moves `view` here, sized `size` so the page lays out as it would in
    /// a window of that size. Mounting the view anywhere else takes it back.
    pub fn park(&self, view: &NSView, size: NSSize) {
        view.removeFromSuperview();
        view.setFrame(NSRect::new(NSPoint::ZERO, size));
        if let Some(content) = self.window.contentView() {
            content.addSubview(view);
        }
    }

    /// Whether `view` is parked here.
    pub fn holds(&self, view: &NSView) -> bool {
        view.window().as_deref() == Some(&*self.window)
    }
}

impl Drop for Backstage {
    fn drop(&mut self) {
        self.window.close();
    }
}
