use std::path::PathBuf;
use std::ptr::NonNull;
use std::rc::Rc;
use std::sync::Arc;

use block2::RcBlock;
use clast_browser_sdk::Tab;
use clast_browser_view::{AppKitHost, Bounds, Error as ViewError, ViewHost};
use gpui::{App, AsyncApp, Pixels, Window};
use objc2::{MainThreadMarker, msg_send, rc::Retained, runtime::AnyObject};
use objc2_app_kit::{
    NSAutoresizingMaskOptions, NSEvent, NSEventMask, NSEventType, NSView, NSWindowOrderingMode,
};
use objc2_foundation::{NSPoint, NSRect, NSSize};
use raw_window_handle::{HasWindowHandle, RawWindowHandle};

use super::last_look::LastLook;
use super::theme;

#[derive(Default)]
pub(super) struct PageSlot {
    parent: Option<Retained<NSView>>,
    pub(super) host: Option<Arc<AppKitHost>>,
    /// The page area's size at the last layout: a window off screen is laid
    /// out once, before its host connects.
    area: NSSize,
    mounted: Option<Tab>,
    /// The native view last mounted. A woken tab gets a new one.
    mounted_view: Option<Retained<NSView>>,
    /// Tabs the person allowed Safari's Web Inspector to attach to.
    inspectable: Vec<Tab>,
    /// Tabs whose developer tools reopen when their view is mounted again.
    inspecting: Vec<Tab>,
    last_look: LastLook,
    /// The agent cursor's settings file.
    cursor_settings: Option<PathBuf>,
}

pub(super) const FILL: NSAutoresizingMaskOptions =
    NSAutoresizingMaskOptions::ViewWidthSizable.union(NSAutoresizingMaskOptions::ViewHeightSizable);

impl PageSlot {
    pub(super) fn new(cursor_settings: Option<PathBuf>) -> Self {
        Self {
            cursor_settings,
            ..Self::default()
        }
    }

    pub(super) fn attach(&mut self, host: Arc<AppKitHost>) {
        if self.area.width > 0. && self.area.height > 0. {
            let _ = host.set_page_area(self.area.width, self.area.height);
        }
        self.host = Some(host);
    }

    /// The view the window's own pages are in.
    pub(super) fn view(&self) -> Option<Retained<NSView>> {
        self.parent.clone()
    }

    pub(super) fn is_mounted(&self) -> bool {
        self.mounted.is_some()
    }

    pub(super) fn present_still(&mut self, tab: &Tab) {
        if let Some(parent) = &self.parent
            && let Some(png) = self.host.as_ref().and_then(|host| host.last_look(tab))
            && self.last_look.show(parent, png)
        {
            parent.setHidden(false);
        }
    }

    /// Mount the active tab, or show its still while it sleeps; `covered`
    /// keeps it mounted but hidden under a shell panel. Fails only
    /// when the saved inspection setting cannot be applied.
    pub(super) fn layout(
        &mut self,
        window: &Window,
        slot: gpui::Bounds<Pixels>,
        active: Option<&Tab>,
        covered: bool,
    ) -> clast_browser_view::Result<()> {
        let Some(chrome) = chrome_view(window) else {
            return Ok(());
        };
        let frame = slot_frame(slot, chrome.bounds(), chrome.isFlipped());
        self.area = frame.size;
        let Some((host, tab)) = self.host.clone().zip(active) else {
            return Ok(());
        };
        let parent = self
            .parent
            .get_or_insert_with(|| {
                let mtm = MainThreadMarker::new().expect("AppKit layout runs on the main thread");
                let parent = NSView::initWithFrame(mtm.alloc(), frame);
                parent.setHidden(true);
                parent.setAutoresizingMask(FILL);
                round_corners(&parent, f64::from(f32::from(theme::RADIUS_MD)));
                chrome.addSubview(&parent);
                parent
            })
            .clone();
        let parent = &*parent;
        if parent.frame() != frame {
            parent.setFrame(frame);
        }
        // The agent cursor lies over the page as the slot's sibling: inside
        // the slot it would be taken for the page, the slot's last subview.
        if let Ok(cursor) = host.agent_cursor_view(self.cursor_settings.as_deref()) {
            // SAFETY: AppKit owns the superview on the main thread.
            if unsafe { cursor.superview() }.as_deref() != Some(chrome) {
                cursor.setAutoresizingMask(FILL);
                // Cut at the slot's corners like the page under it.
                round_corners(&cursor, f64::from(f32::from(theme::RADIUS_MD)));
                chrome.addSubview_positioned_relativeTo(
                    &cursor,
                    NSWindowOrderingMode::Above,
                    Some(parent),
                );
            }
            if cursor.frame() != frame {
                cursor.setFrame(frame);
            }
        }
        // A tab opened in the background starts at the size it is shown at.
        let _ = host.set_page_area(frame.size.width, frame.size.height);
        let bounds = Bounds {
            x: 0.,
            y: 0.,
            width: frame.size.width,
            height: frame.size.height,
        };
        // Mount is idempotent and also sets the frame. Ready can replace the
        // native view while the service tab id and the layout stay the same.
        let shown = host.mount(tab, parent, bounds).is_ok();
        let still = !shown
            && host
                .last_look(tab)
                .is_some_and(|png| self.last_look.show(parent, png));
        if !still {
            self.last_look.clear();
        }
        // A docked inspector sits below the page, so the page is the last
        // subview. WebKit sizes the inspector itself.
        let page = shown.then(|| parent.subviews().lastObject()).flatten();
        if let Some(page) = &page {
            page.setAutoresizingMask(FILL);
        }
        let fresh = page.is_some() && page != self.mounted_view;
        let inspector = if fresh && self.inspecting.contains(tab) {
            host.inspector(tab, true)
        } else {
            if shown {
                self.note_inspector(tab);
            }
            Ok(())
        };
        let inspector = match inspector {
            // Developer Tools chosen while the tab slept, on a system
            // without WebKit's in-window inspector: use Safari's instead.
            Err(ViewError::InspectorUnavailable) => {
                self.inspecting.retain(|known| known != tab);
                if !self.inspectable.contains(tab) {
                    self.inspectable.push(tab.clone());
                }
                Ok(())
            }
            result => result,
        };
        // Unmounting revokes inspection, and a woken tab has a new view.
        let inspection = if shown && self.inspectable.contains(tab) {
            host.devtools(tab, true)
        } else {
            Ok(())
        };
        parent.setHidden(covered || (!shown && !still));
        self.mounted = shown.then(|| tab.clone());
        self.mounted_view = page;
        if inspection.is_err() {
            self.inspectable.retain(|known| known != tab);
        }
        if inspector.is_err() {
            self.inspecting.retain(|known| known != tab);
        }
        inspection.and(inspector)
    }

    /// Forget a tab's developer tools once the person closes them from the
    /// inspector's own toolbar.
    fn note_inspector(&mut self, tab: &Tab) {
        if self
            .host
            .as_ref()
            .is_some_and(|host| !host.inspector_open(tab))
        {
            self.inspecting.retain(|known| known != tab);
        }
    }

    /// Open the tab's developer tools, or close them if open. A sleeping
    /// tab opens them when its view is mounted again.
    pub(super) fn toggle_inspector(&mut self, tab: &Tab) -> clast_browser_view::Result<()> {
        let host = self.host.as_ref().ok_or(ViewError::Disconnected)?;
        let open = if self.mounted.as_ref() == Some(tab) {
            let open = !host.inspector_open(tab);
            host.inspector(tab, open)?;
            open
        } else {
            !self.inspecting.contains(tab)
        };
        self.inspecting.retain(|known| known != tab);
        if open {
            self.inspecting.push(tab.clone());
        }
        Ok(())
    }

    pub(super) fn is_inspectable(&self, tab: &Tab) -> bool {
        self.inspectable.contains(tab)
    }

    /// Allow or revoke inspection for a tab, now if it is mounted and
    /// otherwise when it next mounts.
    pub(super) fn set_inspectable(
        &mut self,
        tab: &Tab,
        enabled: bool,
    ) -> clast_browser_view::Result<()> {
        if let Some(host) = &self.host
            && self.mounted.as_ref() == Some(tab)
        {
            match host.devtools(tab, enabled) {
                // A sleeping tab has no view; its next mount applies the setting.
                Ok(()) | Err(ViewError::NoView(_) | ViewError::NotMounted(_)) => {}
                Err(error) => return Err(error),
            }
        }
        self.inspectable.retain(|known| known != tab);
        if enabled {
            self.inspectable.push(tab.clone());
        }
        Ok(())
    }

    /// Forget the setting of tabs the service no longer has.
    pub(super) fn retain_inspectable(&mut self, live: impl Fn(&Tab) -> bool) {
        self.inspectable.retain(&live);
        self.inspecting.retain(live);
    }

    pub(super) fn unmount(&mut self) {
        self.last_look.clear();
        // Sleep may already have destroyed the view, which says nothing
        // about whether the person closed its developer tools.
        let live = self
            .mounted_view
            .take()
            // SAFETY: AppKit owns the superview on the main thread.
            .is_some_and(|view| unsafe { view.superview() }.is_some());
        if live && let Some(tab) = self.mounted.clone() {
            self.note_inspector(&tab);
        }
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
        (self.parent.as_ref()).is_some_and(|parent| has_focus_within(window, parent))
    }
}

/// Whether AppKit gives the keys to `view` or a view in it.
pub(super) fn has_focus_within(window: &Window, view: &NSView) -> bool {
    chrome_view(window)
        .and_then(|chrome| chrome.window())
        .and_then(|window| window.firstResponder())
        .and_then(|responder| responder.downcast::<NSView>().ok())
        .is_some_and(|focused| focused.isDescendantOf(view))
}

/// Keeps GPUI's logical focus in sync with the native child view.
pub(super) struct FocusMonitor(Retained<AnyObject>);

impl FocusMonitor {
    pub(super) fn new(
        window: &Window,
        cx: AsyncApp,
        sync: impl Fn(&mut Window, &mut App, bool) -> bool + 'static,
    ) -> Option<Self> {
        let window_number = chrome_view(window)?.window()?.windowNumber();
        let handle = window.window_handle();
        let sync = Rc::new(move |cx: &mut AsyncApp, escape| {
            handle
                .update(cx, |_, window, cx| sync(window, cx, escape))
                .unwrap_or(false)
        });
        let handler = RcBlock::new(move |event: NonNull<NSEvent>| {
            // SAFETY: AppKit lends the event for the duration of this callback.
            let event_ref = unsafe { event.as_ref() };
            if event_ref.windowNumber() == window_number {
                let mut cx = cx.clone();
                // GPUI resolves its dispatch path before its own interceptors.
                let escape =
                    event_ref.r#type() == NSEventType::KeyDown && event_ref.keyCode() == 53;
                if sync(&mut cx, escape) {
                    return std::ptr::null_mut();
                }
                if event_ref.r#type() != NSEventType::KeyDown {
                    // Mouse events can change first responder during delivery.
                    let sync = sync.clone();
                    cx.spawn(async move |cx| {
                        sync(cx, false);
                    })
                    .detach();
                }
            }
            event.as_ptr()
        });
        let mask = NSEventMask::KeyDown
            | NSEventMask::LeftMouseDown
            | NSEventMask::RightMouseDown
            | NSEventMask::OtherMouseDown;
        // SAFETY: The block returns the same live event or consumes it with nil.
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

/// GPUI cannot clip a native child view, so the page's layer rounds itself.
pub(super) fn round_corners(view: &NSView, radius: f64) {
    view.setWantsLayer(true);
    // SAFETY: `wantsLayer` gives the view a CALayer; both setters are plain
    // CALayer properties and messaging a nil layer is a no-op.
    unsafe {
        let layer: *mut AnyObject = msg_send![view, layer];
        let _: () = msg_send![layer, setCornerRadius: radius];
        let _: () = msg_send![layer, setMasksToBounds: true];
    }
}

pub(super) fn slot_frame(slot: gpui::Bounds<Pixels>, parent: NSRect, flipped: bool) -> NSRect {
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
