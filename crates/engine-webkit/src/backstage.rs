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

use std::cell::{OnceCell, RefCell};

use objc2::rc::Retained;
use objc2::{MainThreadMarker, MainThreadOnly};
use objc2_app_kit::{
    NSBackingStoreType, NSStatusWindowLevel, NSView, NSWindow, NSWindowCollectionBehavior,
    NSWindowStyleMask,
};
use objc2_foundation::{NSPoint, NSRect, NSSize};

thread_local! {
    /// Where the engine parks a detached view an agent acts in. Apart from
    /// any backstage the app parks views in itself, so a view the app put
    /// somewhere is never taken for one it does not show.
    static INPUT: OnceCell<Backstage> = const { OnceCell::new() };
}

/// Parks a detached view at its current size, so input reaches a page that
/// runs. Mounting it, or removing it from its superview, takes it out.
pub(crate) fn park_for_input(view: &NSView) {
    INPUT.with(|input| {
        input
            .get_or_init(|| Backstage::new(view.mtm()))
            .park(view, view.frame().size);
    });
}

/// Whether the app does not have `view` in a window: it is in none, or only
/// parked here for an agent's input.
pub fn off_screen(view: &NSView) -> bool {
    view.window().is_none()
        || INPUT.with(|input| input.get().is_some_and(|stage| stage.holds(view)))
}

/// The windows parked views live in. Dropping it closes them, and the views
/// they still hold go back to being hidden.
///
/// Each view has a window of its own: a page that focuses a field makes its
/// view the window's first responder, and WebKit clears the text selection
/// of the view that was. Two agents typing at once would lose each other's
/// caret.
pub struct Backstage {
    mtm: MainThreadMarker,
    windows: RefCell<Vec<Retained<NSWindow>>>,
}

impl Backstage {
    pub fn new(mtm: MainThreadMarker) -> Self {
        Self {
            mtm,
            windows: RefCell::default(),
        }
    }

    fn window(mtm: MainThreadMarker) -> Retained<NSWindow> {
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
        window
    }

    /// Moves `view` here, sized `size` so the page lays out as it would in
    /// a window of that size. Mounting the view anywhere else takes it back.
    pub fn park(&self, view: &NSView, size: NSSize) {
        view.removeFromSuperview();
        view.setFrame(NSRect::new(NSPoint::ZERO, size));
        let mut windows = self.windows.borrow_mut();
        // Views that closed or were mounted elsewhere left theirs empty: one
        // is used again, the others go.
        let mut free = None;
        windows.retain(|window| {
            let used = window
                .contentView()
                .is_some_and(|c| !c.subviews().is_empty());
            if !used && free.is_some() {
                window.close();
                return false;
            }
            if !used {
                free = Some(window.clone());
            }
            true
        });
        let window = free.unwrap_or_else(|| {
            let window = Self::window(self.mtm);
            windows.push(window.clone());
            window
        });
        if let Some(content) = window.contentView() {
            content.addSubview(view);
        }
    }

    /// Whether `view` is parked here.
    pub fn holds(&self, view: &NSView) -> bool {
        let window = view.window();
        window.is_some_and(|window| self.windows.borrow().contains(&window))
    }
}

impl Drop for Backstage {
    fn drop(&mut self) {
        for window in self.windows.get_mut() {
            window.close();
        }
    }
}
