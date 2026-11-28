//! Watching a headless agent tab live (#9): the service streams the tab's
//! viewport and the page area shows the newest frame, scaled to fit, in
//! place of the window's own tab. A frame the shell has not drawn yet is
//! replaced by a newer one, never queued behind it.

use std::sync::{Arc, Mutex};

use clast_browser_sdk::{Endpoint, Tab};
use gpui::{Bounds, Context, Pixels, Window};
use objc2::{MainThreadMarker, rc::Retained};
use objc2_app_kit::{NSImage, NSImageScaling, NSImageView, NSWindowOrderingMode};
use objc2_foundation::NSData;
use tokio::sync::{mpsc, oneshot};

use super::page_slot::{self, FILL};
use super::{Command, Shell, Update};

/// The newest frame not yet drawn. One slot per watch, so a frame of an
/// earlier watch is never drawn for a later one.
#[derive(Default)]
pub(super) struct FrameSlot(Mutex<Option<Arc<[u8]>>>);

impl FrameSlot {
    /// Keeps `png` in place of an undrawn frame; true when the slot was
    /// empty, so the shell needs telling.
    pub(super) fn put(&self, png: Arc<[u8]>) -> bool {
        self.lock().replace(png).is_none()
    }

    fn take(&self) -> Option<Arc<[u8]>> {
        self.lock().take()
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Option<Arc<[u8]>>> {
        self.0
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }
}

/// Starts a watch, replacing the connection's earlier one.
pub(super) struct WatchStart {
    pub(super) session: String,
    pub(super) tab: Tab,
    pub(super) slot: Arc<FrameSlot>,
    /// Closes when the shell drops its [`Watching`]: the stream stops
    /// then, without a command that a full action queue could lose.
    pub(super) stop: oneshot::Receiver<()>,
}

impl From<WatchStart> for Command {
    fn from(start: WatchStart) -> Self {
        Self::Watch(start)
    }
}

pub(super) enum WatchUpdate {
    /// The slot holds a frame to draw.
    Frame,
    /// The stream ended: the tab closed, its session ended, or the service
    /// refused or went away.
    Ended(String),
}

/// The running stream, on the connection's runtime. Dropping it hangs up,
/// which unwatches.
pub(super) struct Stream(tokio::task::JoinHandle<()>);

impl Drop for Stream {
    fn drop(&mut self) {
        self.0.abort();
    }
}

impl Stream {
    pub(super) fn start(
        endpoint: &Endpoint,
        start: WatchStart,
        updates: mpsc::Sender<Update>,
    ) -> Self {
        let WatchStart {
            session,
            tab,
            slot,
            stop,
        } = start;
        let endpoint = endpoint.clone();
        Self(tokio::spawn(async move {
            let stream = async {
                let mut watch = endpoint.watch(&session, &tab).await?;
                while let Some(shot) = watch.next().await? {
                    if slot.put(shot.png.into())
                        && updates
                            .send(Update::Watch(slot.clone(), WatchUpdate::Frame))
                            .await
                            .is_err()
                    {
                        return Ok(None);
                    }
                }
                Ok::<_, clast_browser_sdk::Error>(Some(
                    "The browser service closed the watch.".into(),
                ))
            };
            // The person stopped: dropping the stream hangs up.
            let ended = tokio::select! {
                _ = stop => return,
                ended = stream => ended.unwrap_or_else(|error| Some(ended_message(&error))),
            };
            if let Some(message) = ended {
                let _ = updates
                    .send(Update::Watch(slot, WatchUpdate::Ended(message)))
                    .await;
            }
        }))
    }
}

fn ended_message(error: &clast_browser_sdk::Error) -> String {
    match error.code() {
        Some(
            clast_browser_sdk::ErrorCode::UnknownTab | clast_browser_sdk::ErrorCode::TabClosed,
        ) => "The watched tab closed.".into(),
        Some(clast_browser_sdk::ErrorCode::UnknownSession) => "The watched session ended.".into(),
        _ => format!("Watching stopped: {error}"),
    }
}

/// What the person is watching.
pub(super) struct Watching {
    pub(super) session: String,
    pub(super) tab: Tab,
    pub(super) banner: String,
    pub(super) slot: Arc<FrameSlot>,
    frame: Option<Arc<[u8]>>,
    /// Dropping it stops the stream ([`WatchStart::stop`]).
    _stop: oneshot::Sender<()>,
}

/// The frame, drawn by AppKit over the page area: a GPUI image would keep
/// every frame in its image cache.
#[derive(Default)]
pub(super) struct WatchView(Option<(Arc<[u8]>, Retained<NSImageView>)>);

impl WatchView {
    /// Shows `png` over the page area's `slot`, or removes the view.
    pub(super) fn layout(
        &mut self,
        window: &Window,
        slot: Bounds<Pixels>,
        png: Option<&Arc<[u8]>>,
    ) {
        let (Some(png), Some(chrome)) = (png, page_slot::chrome_view(window)) else {
            self.clear();
            return;
        };
        let frame = page_slot::slot_frame(slot, chrome.bounds(), chrome.isFlipped());
        if let Some((shown, view)) = &self.0
            && Arc::ptr_eq(shown, png)
        {
            if view.frame() != frame {
                view.setFrame(frame);
            }
            return;
        }
        let mtm = MainThreadMarker::new().expect("the page area lays out on AppKit");
        let Some(image) = NSImage::initWithData(mtm.alloc(), &NSData::with_bytes(png)) else {
            return;
        };
        let view = match self.0.take() {
            Some((_, view)) => view,
            None => {
                let view = NSImageView::initWithFrame(mtm.alloc(), frame);
                view.setImageScaling(NSImageScaling::ScaleProportionallyUpOrDown);
                view.setAutoresizingMask(FILL);
                page_slot::round_corners(&view, f64::from(f32::from(super::theme::RADIUS_MD)));
                chrome.addSubview_positioned_relativeTo(&view, NSWindowOrderingMode::Above, None);
                view
            }
        };
        view.setImage(Some(&image));
        if view.frame() != frame {
            view.setFrame(frame);
        }
        self.0 = Some((png.clone(), view));
    }

    pub(super) fn clear(&mut self) {
        if let Some((_, view)) = self.0.take() {
            view.removeFromSuperview();
        }
    }
}

impl Shell {
    /// Shows `tab` of the headless session `session` live in the page area.
    pub fn watch_tab(&mut self, session: String, tab: Tab, banner: String, cx: &mut Context<Self>) {
        if self
            .watching
            .as_ref()
            .is_some_and(|w| w.session == session && w.tab == tab)
        {
            return;
        }
        let slot = Arc::new(FrameSlot::default());
        let (stop, stopped) = oneshot::channel();
        let start = WatchStart {
            session: session.clone(),
            tab: tab.clone(),
            slot: slot.clone(),
            stop: stopped,
        };
        if self.send(start, cx) {
            self.watching = Some(Watching {
                session,
                tab,
                banner,
                slot,
                frame: None,
                _stop: stop,
            });
        }
    }

    /// Stops watching and shows the window's own tab again.
    pub fn stop_watching(&mut self, cx: &mut Context<Self>) {
        if self.watching.take().is_some() {
            cx.notify();
        }
    }

    /// The banner for watching `tab` of `session`, when the sessions
    /// section offers that tab.
    pub fn watch_offer(&self, session: &str, tab: &Tab) -> Option<String> {
        let groups = self.session_groups();
        groups
            .active
            .iter()
            .find(|row| row.id == session && row.watchable.contains(&tab.0))
            .map(crate::sessions::watch_banner)
    }

    /// What the person watches, as session id and tab.
    pub fn watched(&self) -> Option<(&str, &Tab)> {
        self.watching.as_ref().map(|w| (w.session.as_str(), &w.tab))
    }

    pub(super) fn watch_update(&mut self, slot: &Arc<FrameSlot>, update: WatchUpdate) {
        let Some(watching) = self
            .watching
            .as_mut()
            .filter(|w| Arc::ptr_eq(&w.slot, slot))
        else {
            return;
        };
        match update {
            WatchUpdate::Frame => {
                if let Some(png) = slot.take() {
                    watching.frame = Some(png);
                }
            }
            WatchUpdate::Ended(message) => {
                self.watching = None;
                self.error = Some(message);
            }
        }
    }

    /// The watched tab's newest frame drawn, a PNG.
    pub fn watched_frame(&self) -> Option<&Arc<[u8]>> {
        self.watching.as_ref()?.frame.as_ref()
    }
}
