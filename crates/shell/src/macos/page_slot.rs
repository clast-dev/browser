use std::ptr::NonNull;
use std::rc::Rc;

use block2::RcBlock;
use clast_browser_sdk::Tab;
use clast_browser_view::{AppKitHost, Bounds, ViewHost};
use gpui::{App, AsyncApp, Pixels, Window};
use objc2::{MainThreadMarker, rc::Retained, runtime::AnyObject};
use objc2_app_kit::{NSAutoresizingMaskOptions, NSEvent, NSEventMask, NSEventType, NSView};
use objc2_foundation::{NSPoint, NSRect, NSSize};
use raw_window_handle::{HasWindowHandle, RawWindowHandle};

#[derive(Default)]
pub(super) struct PageSlot {
    parent: Option<Retained<NSView>>,
    pub(super) host: Option<AppKitHost>,
    mounted: Option<Tab>,
}

const FILL: NSAutoresizingMaskOptions =
    NSAutoresizingMaskOptions::ViewWidthSizable.union(NSAutoresizingMaskOptions::ViewHeightSizable);

impl PageSlot {
    pub(super) fn layout(
        &mut self,
        window: &Window,
        slot: gpui::Bounds<Pixels>,
        active: Option<&Tab>,
    ) {
        let Some((host, tab)) = self.host.as_ref().zip(active) else {
            return;
        };
        let Some(chrome) = chrome_view(window) else {
            return;
        };
        let frame = slot_frame(slot, chrome.bounds(), chrome.isFlipped());
        let parent = self.parent.get_or_insert_with(|| {
            let mtm = MainThreadMarker::new().expect("AppKit layout runs on the main thread");
            let parent = NSView::initWithFrame(mtm.alloc(), frame);
            parent.setHidden(true);
            parent.setAutoresizingMask(FILL);
            chrome.addSubview(&parent);
            parent
        });
        if parent.frame() != frame {
            parent.setFrame(frame);
        }
        let bounds = Bounds {
            x: 0.,
            y: 0.,
            width: frame.size.width,
            height: frame.size.height,
        };
        // Mount is idempotent and also sets the frame. Ready can replace the
        // native view while the service tab id and the layout stay the same.
        let shown = host.mount(tab, parent, bounds).is_ok();
        if shown && let Some(page) = parent.subviews().firstObject() {
            page.setAutoresizingMask(FILL);
        }
        parent.setHidden(!shown);
        self.mounted = shown.then(|| tab.clone());
    }

    pub(super) fn unmount(&mut self) {
        if let Some((host, tab)) = self.host.as_ref().zip(self.mounted.take()) {
            // The host may already have detached the view on close or sleep.
            let _ = host.unmount(&tab);
        }
        if let Some(parent) = &self.parent {
            parent.setHidden(true);
        }
    }

    pub(super) fn focus(&self) -> bool {
        self.host
            .as_ref()
            .zip(self.mounted.as_ref())
            .is_some_and(|(host, tab)| host.focus(tab).is_ok())
    }

    pub(super) fn has_focus(&self, window: &Window) -> bool {
        self.parent.as_ref().is_some_and(|parent| {
            chrome_view(window)
                .and_then(|view| view.window())
                .and_then(|window| window.firstResponder())
                .and_then(|responder| responder.downcast::<NSView>().ok())
                .is_some_and(|view| view.isDescendantOf(parent))
        })
    }
}

/// Keeps GPUI's logical focus in sync with the native child view.
pub(super) struct FocusMonitor(Retained<AnyObject>);

impl FocusMonitor {
    pub(super) fn new(
        window: &Window,
        cx: AsyncApp,
        sync: impl Fn(&mut Window, &mut App) + 'static,
    ) -> Option<Self> {
        let window_number = chrome_view(window)?.window()?.windowNumber();
        let handle = window.window_handle();
        let sync = Rc::new(move |cx: &mut AsyncApp| {
            let _ = handle.update(cx, |_, window, cx| sync(window, cx));
        });
        let handler = RcBlock::new(move |event: NonNull<NSEvent>| {
            // SAFETY: AppKit lends the event for the duration of this callback.
            let event_ref = unsafe { event.as_ref() };
            if event_ref.windowNumber() == window_number {
                let mut cx = cx.clone();
                // GPUI resolves its dispatch path before its own interceptors.
                sync(&mut cx);
                if event_ref.r#type() != NSEventType::KeyDown {
                    // Mouse events can change first responder during delivery.
                    let sync = sync.clone();
                    cx.spawn(async move |cx| sync(cx)).detach();
                }
            }
            event.as_ptr()
        });
        let mask = NSEventMask::KeyDown
            | NSEventMask::LeftMouseDown
            | NSEventMask::RightMouseDown
            | NSEventMask::OtherMouseDown;
        // SAFETY: The block returns the same live event it was passed.
        unsafe { NSEvent::addLocalMonitorForEventsMatchingMask_handler(mask, &handler) }.map(Self)
    }
}

impl Drop for FocusMonitor {
    fn drop(&mut self) {
        // SAFETY: This is the monitor returned by AppKit at registration.
        unsafe { NSEvent::removeMonitor(&self.0) };
    }
}

pub(super) fn chrome_view(window: &Window) -> Option<&NSView> {
    MainThreadMarker::new()?;
    let RawWindowHandle::AppKit(handle) = HasWindowHandle::window_handle(window).ok()?.as_raw()
    else {
        return None;
    };
    // SAFETY: GPUI exposes its live NSView here on the main thread. The
    // borrow lasts at most as long as the window borrow.
    Some(unsafe { handle.ns_view.cast::<NSView>().as_ref() })
}

pub(super) fn focus_chrome(window: &Window) {
    if let Some(view) = chrome_view(window)
        && let Some(window) = view.window()
    {
        window.makeFirstResponder(Some(view));
    }
}

pub(super) fn chrome_has_focus(window: &Window) -> bool {
    chrome_view(window).is_none_or(|view| {
        view.window()
            .and_then(|window| window.firstResponder())
            .and_then(|responder| responder.downcast::<NSView>().ok())
            .as_deref()
            == Some(view)
    })
}

fn slot_frame(slot: gpui::Bounds<Pixels>, parent: NSRect, flipped: bool) -> NSRect {
    // GPUI lays out in logical pixels, which are AppKit points. AppKit
    // supplies WebKit with the backing scale when the window changes screens.
    let x = f64::from(f32::from(slot.origin.x));
    let y = f64::from(f32::from(slot.origin.y));
    let width = f64::from(f32::from(slot.size.width));
    let height = f64::from(f32::from(slot.size.height));
    let y = if flipped {
        y
    } else {
        parent.size.height - y - height
    };
    NSRect::new(
        NSPoint::new(parent.origin.x + x, parent.origin.y + y),
        NSSize::new(width, height),
    )
}
