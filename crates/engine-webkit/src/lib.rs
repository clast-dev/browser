//! WebKit engine for macOS. The host pumps the main AppKit run loop while
//! callers await engine operations from their async runtime.

#![cfg(target_os = "macos")]

pub mod inspector;
mod keys;
mod lifecycle;
mod markers;
mod metadata;
mod navigation;
mod page;
mod picker;
mod pointer;

use clast_browser_engine::{
    Area, Capability, Chord, Context, Described, Engine, EngineError, Located, MarkerPlacement,
    MarkerTarget, PageSnapshot, Result, Screenshot, SelectedOption, TabEvent, TabId, TabInfo,
};
use objc2::rc::Retained;
use objc2::{MainThreadMarker, Message as _};
use objc2_web_kit::WKWebView;
use std::sync::atomic::{AtomicBool, Ordering};
use tokio::sync::broadcast;

use navigation::Navigation;
use page::Action;

pub use metadata::{LoadPhase, LoadStatus, TabMetadata};
pub use page::{CapturedElement, CapturedShot};
pub use pointer::{Mouse, Placement};

/// An async handle to native WebKit contexts on the process's main thread.
///
/// Every operation is dispatched to the main queue, so the host must keep
/// the AppKit main run loop running (for example `NSApplication::run`, or
/// pumping `NSRunLoop` as the fixture test does). A host that blocks the main
/// thread instead, say in `block_on`, sees every call end in
/// [`clast_browser_engine::EngineError::Timeout`].
pub struct WebKitEngine {
    _private: (),
}

impl WebKitEngine {
    /// `mtm` only proves construction on the AppKit main thread; callers may
    /// then use the engine and its contexts from any thread. Await its futures
    /// inside a Tokio runtime with the time driver enabled: each operation is
    /// bounded by `tokio::time::timeout`.
    pub fn new(_mtm: MainThreadMarker) -> Self {
        Self { _private: () }
    }

    /// What [`Engine::capabilities`] returns, readable without an engine.
    /// `Events` is not advertised: [`Context::events`] carries only pick
    /// events, not the navigation and title events that capability promises.
    /// The service never runs this engine directly; a WebKit tab reaches it
    /// through `engine-hosted`, whose host forwards these pick events.
    pub const CAPABILITIES: &'static [Capability] = &[
        Capability::Open,
        Capability::Navigate,
        Capability::History,
        Capability::Snapshot,
        Capability::SnapshotRoot,
        Capability::Input,
        Capability::Press,
        Capability::Fill,
        Capability::SelectOption,
        Capability::Paste,
        Capability::Screenshot,
        Capability::Pick,
        Capability::Markers,
        Capability::Anchor,
        Capability::Locate,
        Capability::Describe,
    ];
}

impl Engine for WebKitEngine {
    type Context = WebKitContext;

    fn capabilities(&self) -> &'static [Capability] {
        Self::CAPABILITIES
    }

    async fn create_context(&self) -> Result<WebKitContext> {
        lifecycle::create_context().await
    }
}

/// A group of tabs sharing a single ephemeral website data store.
pub struct WebKitContext {
    id: u64,
    events: broadcast::Sender<TabEvent>,
    metadata: broadcast::Sender<(TabId, TabMetadata)>,
    /// Input to a view outside any window fails with `ViewNotMounted`.
    input_needs_window: AtomicBool,
}

/// A paste whose page changed under it, with or without a target ref.
fn paste_page_changed(r: Option<String>) -> EngineError {
    match r {
        Some(r) => EngineError::StaleRef(r),
        None => EngineError::Engine("the page changed during the paste".into()),
    }
}

/// Fails input to a view that is in no window, when the context asks for
/// one. Checked on AppKit right before the input, so no unmount comes
/// between.
fn require_window(windowed: bool, view: &WKWebView, tab: &TabId) -> Result<()> {
    if windowed && view.window().is_none() {
        return Err(EngineError::ViewNotMounted(tab.0.clone()));
    }
    Ok(())
}

impl WebKitContext {
    /// With `css_element`, captures elements at CSS scale and returns their
    /// sampled frame when it maps to the image.
    pub async fn capture(
        &self,
        tab: &TabId,
        area: Area,
        css_element: bool,
    ) -> Result<CapturedShot> {
        lifecycle::with_tab(self.id, tab, "screenshot", move |view, delegate, reply| {
            page::screenshot(view, delegate.clone(), area, css_element, reply);
        })
        .await
    }

    /// From now on, click, type, press and fill fail with
    /// [`EngineError::ViewNotMounted`] on a view that is in no window.
    /// A host app that shows one tab at a time asks for this: its other
    /// views are detached.
    pub fn require_window_for_input(&self) {
        self.input_needs_window.store(true, Ordering::Relaxed);
    }

    fn windowed(&self) -> bool {
        self.input_needs_window.load(Ordering::Relaxed)
    }

    /// Maps `points` in the element behind `r`, offsets from its content
    /// box's corner (border box's with `border`) in CSS pixels (fractions
    /// of the box with `frac`), to viewport points from one reading, after
    /// scrolling them into view with `scroll`. A point the pointer cannot
    /// reach fails with [`EngineError::PointRefused`].
    pub async fn place(
        &self,
        tab: &TabId,
        r: &str,
        points: Vec<[f64; 2]>,
        border: bool,
        frac: bool,
        scroll: bool,
    ) -> Result<Placement> {
        let (r, windowed, id) = (r.to_owned(), self.windowed(), tab.clone());
        lifecycle::with_tab(
            self.id,
            tab,
            "place points",
            move |view, delegate, reply| {
                if let Err(e) = require_window(windowed, view, &id) {
                    let _ = reply.send(Err(e));
                    return;
                }
                let delegate = delegate.clone();
                let revision = delegate.revision();
                let reference = r.clone();
                pointer::place(view, r, points, border, frac, scroll, move |placed| {
                    // Points read from a document that was replaced meanwhile
                    // belong to no page the pointer could reach.
                    let placed = match placed {
                        Ok(_) if delegate.revision() != revision => {
                            Err(EngineError::StaleRef(reference))
                        }
                        Ok((points, frame)) => Ok(Placement {
                            points,
                            frame,
                            revision,
                        }),
                        Err(e) => Err(e),
                    };
                    let _ = reply.send(placed);
                });
            },
        )
        .await
    }

    /// Sends one native mouse event to the tab's view and returns once the
    /// page has it.
    pub async fn mouse(&self, tab: &TabId, mouse: Mouse) -> Result<()> {
        self.mouse_in(tab, mouse, None).await
    }

    /// [`Self::mouse`] into the document at `revision` only: checked as
    /// the event is dispatched, so a document that replaced it after any
    /// earlier check never gets the event ([`EngineError::StaleRevision`]).
    pub async fn mouse_in(&self, tab: &TabId, mouse: Mouse, revision: Option<u64>) -> Result<()> {
        let (windowed, id) = (self.windowed(), tab.clone());
        lifecycle::with_tab(self.id, tab, "mouse", move |view, delegate, reply| {
            if let Err(e) = require_window(windowed, view, &id) {
                // A release the view cannot take still ends the hold.
                if matches!(mouse, Mouse::Up(_)) {
                    pointer::forget(view);
                }
                let _ = reply.send(Err(e));
                return;
            }
            if revision.is_some_and(|r| r != delegate.revision()) {
                let _ = reply.send(Err(EngineError::StaleRevision(
                    "the page changed before the mouse event".into(),
                )));
                return;
            }
            pointer::send(view.retain(), mouse, move |r| {
                let _ = reply.send(r);
            });
        })
        .await
    }

    /// Releases the synthetic left button at the last point sent to the
    /// view. A detached view has already released it.
    pub async fn release_pointer(&self, tab: &TabId) -> Result<()> {
        lifecycle::with_tab(self.id, tab, "release pointer", |view, _, reply| {
            if let Some(at) = pointer::held_at(view) {
                pointer::send(view.retain(), Mouse::Up(at), move |r| {
                    let _ = reply.send(r);
                });
            } else {
                let _ = reply.send(Ok(()));
            }
        })
        .await
    }

    /// Whether the tab's view is in a window.
    pub async fn in_window(&self, tab: &TabId) -> Result<bool> {
        lifecycle::with_tab(self.id, tab, "read the view's window", |view, _, reply| {
            let _ = reply.send(Ok(view.window().is_some()));
        })
        .await
    }

    /// The current committed page metadata and latest load, including
    /// their update sequence.
    pub async fn tab_metadata(&self, tab: &TabId) -> Result<TabMetadata> {
        lifecycle::with_tab(self.id, tab, "read tab info", |view, delegate, reply| {
            let _ = reply.send(Ok(delegate.metadata(view)));
        })
        .await
    }

    /// Observe load progress, committed navigation, same-document changes
    /// and titles on native tabs, including changes initiated outside this
    /// context's calls. Each update is a full snapshot ordered by its
    /// sequence, so a reader that lags can catch up from `tab_metadata`.
    pub fn tab_updates(&self) -> broadcast::Receiver<(TabId, TabMetadata)> {
        self.metadata.subscribe()
    }

    /// Disposes of a native view whose hosted tab still exists. Any active
    /// pick emits its cancellation before the native view goes away.
    pub async fn close_tab_for_sleep(&self, tab: &TabId) -> Result<()> {
        lifecycle::close_tab(self.id, tab, true).await
    }

    /// Close an idle view only if it still shows the captured revision,
    /// is detached and has no playing media. The predicate runs on AppKit
    /// immediately before closing, with the latest committed URL.
    pub async fn close_idle_tab(
        &self,
        tab: &TabId,
        revision: u64,
        eligible: impl FnOnce(&str) -> bool + Send + 'static,
    ) -> Result<Option<TabMetadata>> {
        lifecycle::close_idle_tab(self.id, tab, revision, eligible).await
    }

    /// Gets an open tab's view on the AppKit thread so the host can size it,
    /// attach it to its own view hierarchy, or detach it again.
    ///
    /// The context owns navigation and the view's navigation delegate. Closing
    /// the tab or dropping the context detaches the view from its superview.
    pub fn view(&self, mtm: MainThreadMarker, tab: &TabId) -> Result<Retained<WKWebView>> {
        lifecycle::tab_view(self.id, mtm, tab)
    }
}

impl Drop for WebKitContext {
    fn drop(&mut self) {
        lifecycle::drop_context(self.id);
    }
}

impl Context for WebKitContext {
    async fn open_tab(&self, url: Option<&str>) -> Result<TabId> {
        lifecycle::open_tab(self.id, url.unwrap_or("about:blank")).await
    }

    async fn tab_info(&self, tab: &TabId) -> Result<TabInfo> {
        self.tab_metadata(tab).await.map(|state| state.info)
    }

    async fn list_tabs(&self) -> Result<Vec<(TabId, TabInfo)>> {
        lifecycle::list_tabs(self.id).await
    }

    async fn close_tab(&self, tab: &TabId) -> Result<()> {
        lifecycle::close_tab(self.id, tab, false).await
    }

    async fn navigate(&self, tab: &TabId, url: &str) -> Result<()> {
        lifecycle::navigate(self.id, tab, Navigation::Url(url.into()), false).await
    }

    async fn back(&self, tab: &TabId) -> Result<()> {
        lifecycle::navigate(self.id, tab, Navigation::Back, false).await
    }

    async fn forward(&self, tab: &TabId) -> Result<()> {
        lifecycle::navigate(self.id, tab, Navigation::Forward, false).await
    }

    async fn reload(&self, tab: &TabId) -> Result<()> {
        lifecycle::navigate(self.id, tab, Navigation::Reload, false).await
    }

    async fn stop(&self, tab: &TabId) -> Result<()> {
        lifecycle::with_tab(self.id, tab, "stop", |view, delegate, reply| {
            delegate.stop(view);
            let _ = reply.send(Ok(()));
        })
        .await
    }

    async fn snapshot(&self, tab: &TabId) -> Result<PageSnapshot> {
        lifecycle::with_tab(self.id, tab, "snapshot", |view, delegate, reply| {
            let url = delegate.metadata(view).info.url;
            page::snapshot(view, delegate.clone(), url, None, reply);
        })
        .await
    }

    async fn snapshot_root(&self, tab: &TabId, r: &str) -> Result<PageSnapshot> {
        let r = r.to_owned();
        lifecycle::with_tab(self.id, tab, "snapshot", move |view, delegate, reply| {
            let url = delegate.metadata(view).info.url;
            page::snapshot(view, delegate.clone(), url, Some(r), reply);
        })
        .await
    }

    async fn screenshot(&self, tab: &TabId, area: &Area) -> Result<Screenshot> {
        let shot = self.capture(tab, area.clone(), false).await?;
        Ok(Screenshot {
            png: shot.png,
            revision: shot.revision,
            element: None,
        })
    }

    async fn click(&self, tab: &TabId, r: &str) -> Result<()> {
        let (r, windowed, id) = (r.to_owned(), self.windowed(), tab.clone());
        lifecycle::with_tab(self.id, tab, "click", move |view, _, reply| {
            if let Err(e) = require_window(windowed, view, &id) {
                let _ = reply.send(Err(e));
                return;
            }
            page::input(view, r, Action::Click, move |r| {
                let _ = reply.send(r);
            });
        })
        .await
    }

    async fn type_text(&self, tab: &TabId, r: &str, text: &str) -> Result<()> {
        let (r, text) = (r.to_owned(), text.to_owned());
        let (windowed, id) = (self.windowed(), tab.clone());
        lifecycle::with_tab(self.id, tab, "type text", move |view, _, reply| {
            if let Err(e) = require_window(windowed, view, &id) {
                let _ = reply.send(Err(e));
                return;
            }
            page::input(view, r, Action::Type(text), move |r| {
                let _ = reply.send(r);
            });
        })
        .await
    }

    async fn press(&self, tab: &TabId, r: Option<&str>, key: &Chord) -> Result<()> {
        let (r, key) = (r.map(str::to_owned), key.clone());
        let (windowed, id) = (self.windowed(), tab.clone());
        lifecycle::with_tab(self.id, tab, "press", move |view, _, reply| {
            if let Err(e) = require_window(windowed, view, &id) {
                let _ = reply.send(Err(e));
                return;
            }
            let view = view.retain();
            let finish = move |r| {
                let _ = reply.send(r);
            };
            // Focusing and arming run script first: the view may have left
            // its window by the time the keydown goes.
            let ready = move |view: &WKWebView| require_window(windowed, view, &id);
            match r {
                None => keys::press(view, key, ready, finish),
                Some(r) => page::input(
                    &view.clone(),
                    r,
                    Action::Focus,
                    move |focused| match focused {
                        Ok(()) => keys::press(view, key, ready, finish),
                        Err(e) => finish(Err(e)),
                    },
                ),
            }
        })
        .await
    }

    /// Selects the field's text and replaces it with native text input, so
    /// the page sees trusted `beforeinput` and `input` events.
    async fn fill(&self, tab: &TabId, r: &str, text: &str) -> Result<String> {
        let (r, text) = (r.to_owned(), text.to_owned());
        let (windowed, id) = (self.windowed(), tab.clone());
        lifecycle::with_tab(self.id, tab, "fill", move |view, delegate, reply| {
            if let Err(e) = require_window(windowed, view, &id) {
                let _ = reply.send(Err(e));
                return;
            }
            let (view, delegate) = (view.retain(), delegate.clone());
            let revision = delegate.revision();
            page::input(&view.clone(), r.clone(), Action::Select, move |selected| {
                // Selecting runs script: the view may have left its window
                // before the text goes.
                if let Err(e) = selected.and_then(|()| require_window(windowed, &view, &id)) {
                    let _ = reply.send(Err(e));
                    return;
                }
                let read_back = move |view: Retained<WKWebView>, edited: Result<()>| {
                    if let Err(e) = edited {
                        let _ = reply.send(Err(e));
                        return;
                    }
                    page::field_value(&view, r.clone(), move |value| {
                        let value = match value {
                            Ok(_) if delegate.revision() != revision => {
                                Err(EngineError::StaleRef(r))
                            }
                            other => other,
                        };
                        let _ = reply.send(value);
                    });
                };
                if text.is_empty() {
                    // Inserting nothing leaves the selection; deleting it is
                    // the browser's own edit, with its input events.
                    keys::delete_selection(view.clone(), move |r| read_back(view, r));
                } else {
                    keys::insert_text(view.clone(), &text, move |r| read_back(view, r));
                }
            });
        })
        .await
    }

    /// Sets the option from the isolated world and fires synthetic `input`
    /// and `change` events, as the Chromium engine does.
    async fn select_option(&self, tab: &TabId, r: &str, option: &str) -> Result<SelectedOption> {
        let (r, option) = (r.to_owned(), option.to_owned());
        let (windowed, id) = (self.windowed(), tab.clone());
        lifecycle::with_tab(
            self.id,
            tab,
            "select option",
            move |view, delegate, reply| {
                if let Err(e) = require_window(windowed, view, &id) {
                    let _ = reply.send(Err(e));
                    return;
                }
                let (delegate, revision) = (delegate.clone(), delegate.revision());
                page::select_option(view, r.clone(), &option, move |selected| {
                    // A change handler that replaced the document leaves no
                    // select to report.
                    let selected = match selected {
                        Ok(_) if delegate.revision() != revision => Err(EngineError::StaleRef(r)),
                        other => other,
                    };
                    let _ = reply.send(selected);
                });
            },
        )
        .await
    }

    /// A synthetic `paste` event from the isolated world, then native text
    /// input unless the page cancelled it, as the Chromium engine does.
    async fn paste(&self, tab: &TabId, r: Option<&str>, text: &str) -> Result<()> {
        let (r, text) = (r.map(str::to_owned), text.to_owned());
        let (windowed, id) = (self.windowed(), tab.clone());
        lifecycle::with_tab(self.id, tab, "paste", move |view, delegate, reply| {
            if let Err(e) = require_window(windowed, view, &id) {
                let _ = reply.send(Err(e));
                return;
            }
            let (view, delegate) = (view.retain(), delegate.clone());
            let revision = delegate.revision();
            let (target, focus) = (r.clone(), view.clone());
            let send = move |focused: Result<()>| {
                // Focusing ran page script: the event must not carry the
                // text into a page the caller never saw, or out of the window.
                let focused = match focused {
                    Ok(()) if delegate.revision() != revision => Err(paste_page_changed(r.clone())),
                    Ok(()) => require_window(windowed, &view, &id),
                    Err(e) => Err(e),
                };
                if let Err(e) = focused {
                    let _ = reply.send(Err(e));
                    return;
                }
                let payload = text.clone();
                page::paste_event(&view.clone(), &payload, move |insert| {
                    // A handler that replaced the document gets no text: it
                    // would land in a page the caller never saw.
                    let insert = match insert {
                        Ok(_) if delegate.revision() != revision => Err(paste_page_changed(r)),
                        // The handler may have moved the view out of its window.
                        Ok(insert) => require_window(windowed, &view, &id).map(|()| insert),
                        Err(e) => Err(e),
                    };
                    match insert {
                        // A paste the page handled itself inserts nothing
                        // more, as in a browser; neither does an empty one.
                        Ok(true) if !text.is_empty() => keys::insert_text(view, &text, move |r| {
                            let _ = reply.send(r);
                        }),
                        other => {
                            let _ = reply.send(other.map(drop));
                        }
                    }
                });
            };
            match target {
                None => send(Ok(())),
                Some(target) => page::input(&focus, target, Action::Focus, send),
            }
        })
        .await
    }

    fn events(&self) -> Result<broadcast::Receiver<TabEvent>> {
        Ok(self.events.subscribe())
    }

    async fn pick_start(&self, tab: &TabId) -> Result<()> {
        lifecycle::with_tab(self.id, tab, "start pick", |view, delegate, reply| {
            delegate.picker().start(view, delegate.revision(), reply);
        })
        .await
    }

    async fn pick_cancel(&self, tab: &TabId) -> Result<()> {
        lifecycle::with_tab(self.id, tab, "cancel pick", |view, delegate, reply| {
            delegate.picker().cancel(view, reply);
        })
        .await
    }

    async fn has_picked_ref(&self, tab: &TabId, reference: &str, revision: u64) -> Result<bool> {
        let reference = reference.to_owned();
        lifecycle::with_tab(
            self.id,
            tab,
            "check picked ref",
            move |_, delegate, reply| {
                let issued = delegate.revision() == revision
                    && delegate.picker().has_picked_ref(&reference, revision);
                let _ = reply.send(Ok(issued));
            },
        )
        .await
    }

    async fn picked_anchor(
        &self,
        tab: &TabId,
        reference: &str,
        revision: u64,
    ) -> Result<Option<String>> {
        let reference = reference.to_owned();
        lifecycle::with_tab(
            self.id,
            tab,
            "read picked anchor",
            move |_, delegate, reply| {
                let anchor = (delegate.revision() == revision)
                    .then(|| delegate.picker().picked_anchor(&reference, revision))
                    .flatten();
                let _ = reply.send(Ok(anchor));
            },
        )
        .await
    }

    async fn find_anchor(&self, tab: &TabId, anchor: &str) -> Result<Option<String>> {
        let anchor = anchor.to_owned();
        lifecycle::with_tab(self.id, tab, "find anchor", move |view, delegate, reply| {
            page::find_anchor(view, delegate.clone(), &anchor, reply);
        })
        .await
    }

    async fn locate(&self, tab: &TabId, selector: &str) -> Result<Option<Located>> {
        let selector = selector.to_owned();
        lifecycle::with_tab(self.id, tab, "locate", move |view, delegate, reply| {
            page::locate(view, delegate.clone(), selector, reply);
        })
        .await
    }

    async fn is_visible(&self, tab: &TabId, r: &str) -> Result<bool> {
        let r = r.to_owned();
        lifecycle::with_tab(
            self.id,
            tab,
            "check visibility",
            move |view, delegate, reply| {
                page::is_visible(view, delegate.clone(), r, reply);
            },
        )
        .await
    }

    async fn describe(&self, tab: &TabId, r: &str) -> Result<Described> {
        let r = r.to_owned();
        lifecycle::with_tab(self.id, tab, "describe", move |view, delegate, reply| {
            page::describe(view, delegate.clone(), r, reply);
        })
        .await
    }

    async fn set_markers(
        &self,
        tab: &TabId,
        revision: Option<u64>,
        markers: &[MarkerTarget],
    ) -> Result<MarkerPlacement> {
        let markers = markers.to_vec();
        lifecycle::with_tab(self.id, tab, "set markers", move |view, delegate, reply| {
            if revision.is_some_and(|r| r != delegate.revision()) {
                let _ = reply.send(Err(EngineError::StaleRevision("the page changed".into())));
                return;
            }
            delegate.picker().set_markers(view, &markers, reply);
        })
        .await
    }
}
