//! Showing a tab this app hosts out of sight (#23): watching a tab of a
//! WebKit workspace in the backstage mounts its live view in the page
//! area, in place of the window's own tab, instead of streaming frames.
//! It is the same view, so the page does not reload and keeps its state.
//! Stopping, or the window closing, parks it in the backstage again, where
//! it keeps running.

use std::path::PathBuf;
use std::rc::Rc;

use clast_browser_sdk::Tab;
use clast_browser_view::{AppKitHost, Bounds, ViewHost};
use gpui::{Pixels, Window};
use objc2::MainThreadMarker;
use objc2::rc::Retained;
use objc2_app_kit::{NSView, NSWindowOrderingMode};

use super::page_slot::{self, FILL};
use super::theme;

/// What the person watches live in the window from the backstage.
pub(super) struct Showing {
    pub(super) session: String,
    pub(super) tab: Tab,
    pub(super) banner: String,
}

/// The page area's place for a shown backstage tab, over the window's
/// own page.
pub(super) struct GuestSlot {
    parent: Option<Retained<NSView>>,
    mounted: Option<(Rc<AppKitHost>, Tab)>,
    /// The agent cursor's settings file.
    cursor_settings: Option<PathBuf>,
}

impl GuestSlot {
    pub(super) fn new(cursor_settings: Option<PathBuf>) -> Self {
        Self {
            parent: None,
            mounted: None,
            cursor_settings,
        }
    }

    /// Mounts `tab` of `host` in the page area `slot`, with the agents'
    /// cursor over it; with no guest, parks the tab it showed. A sleeping
    /// tab has no view: it mounts once the service wakes it.
    pub(super) fn layout(
        &mut self,
        window: &Window,
        slot: gpui::Bounds<Pixels>,
        guest: Option<(Rc<AppKitHost>, Tab)>,
    ) {
        let Some((host, tab)) = guest else {
            self.park();
            return;
        };
        if self
            .mounted
            .as_ref()
            .is_some_and(|(known, shown)| !Rc::ptr_eq(known, &host) || *shown != tab)
        {
            self.park();
        }
        let Some(chrome) = page_slot::chrome_view(window) else {
            return;
        };
        let frame = page_slot::slot_frame(slot, chrome.bounds(), chrome.isFlipped());
        let parent = self
            .parent
            .get_or_insert_with(|| {
                let mtm = MainThreadMarker::new().expect("AppKit layout runs on the main thread");
                let parent = NSView::initWithFrame(mtm.alloc(), frame);
                parent.setAutoresizingMask(FILL);
                page_slot::round_corners(&parent, f64::from(f32::from(theme::RADIUS_MD)));
                chrome.addSubview(&parent);
                parent
            })
            .clone();
        if parent.frame() != frame {
            parent.setFrame(frame);
        }
        parent.setHidden(false);
        if let Ok(cursor) = host.agent_cursor_view(self.cursor_settings.as_deref()) {
            // SAFETY: AppKit owns the superview on the main thread.
            if unsafe { cursor.superview() }.as_deref() != Some(chrome) {
                cursor.setAutoresizingMask(FILL);
                page_slot::round_corners(&cursor, f64::from(f32::from(theme::RADIUS_MD)));
                chrome.addSubview_positioned_relativeTo(
                    &cursor,
                    NSWindowOrderingMode::Above,
                    Some(&parent),
                );
            }
            if cursor.frame() != frame {
                cursor.setFrame(frame);
            }
        }
        let bounds = Bounds {
            x: 0.,
            y: 0.,
            width: frame.size.width,
            height: frame.size.height,
        };
        // Mount is idempotent; a view rebuilt after sleep comes back here.
        if host.mount(&tab, &parent, bounds).is_ok()
            && let Some(page) = parent.subviews().lastObject()
        {
            page.setAutoresizingMask(FILL);
        }
        self.mounted = Some((host, tab));
    }

    /// Returns the shown tab to the backstage, where it keeps running.
    pub(super) fn park(&mut self) {
        if let Some(parent) = &self.parent {
            parent.setHidden(true);
        }
        let Some((host, tab)) = self.mounted.take() else {
            return;
        };
        if let Ok(cursor) = host.agent_cursor_view(self.cursor_settings.as_deref()) {
            cursor.removeFromSuperview();
        }
        // A closed or sleeping tab has no view to park.
        let _ = host.park(&tab);
    }
}

impl Drop for GuestSlot {
    fn drop(&mut self) {
        self.park();
    }
}
