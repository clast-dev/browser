//! WebKit engine for macOS. The host pumps the main AppKit run loop while
//! callers await engine operations from their async runtime.

#![cfg(target_os = "macos")]

pub mod inspector;
mod lifecycle;
mod markers;
mod metadata;
mod navigation;
mod page;
mod picker;

use clast_browser_engine::{
    Area, Capability, Context, Engine, EngineError, MarkerPlacement, MarkerTarget, PageSnapshot,
    Result, Screenshot, TabEvent, TabId, TabInfo,
};
use objc2::MainThreadMarker;
use objc2::rc::Retained;
use objc2_web_kit::WKWebView;
use tokio::sync::broadcast;

use navigation::Navigation;

pub use metadata::{LoadPhase, LoadStatus, TabMetadata};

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
}

impl Engine for WebKitEngine {
    type Context = WebKitContext;

    /// `Events` is not advertised: [`Context::events`] carries only pick
    /// events, not the navigation and title events that capability promises.
    /// The service never runs this engine directly; a WebKit tab reaches it
    /// through `engine-hosted`, whose host forwards these pick events.
    fn capabilities(&self) -> &'static [Capability] {
        &[
            Capability::Open,
            Capability::Navigate,
            Capability::History,
            Capability::Snapshot,
            Capability::SnapshotRoot,
            Capability::Input,
            Capability::Screenshot,
            Capability::Pick,
            Capability::Markers,
            Capability::Anchor,
        ]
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
}

impl WebKitContext {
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
        let area = area.clone();
        lifecycle::with_tab(self.id, tab, "screenshot", move |view, delegate, reply| {
            page::screenshot(view, delegate.clone(), area, reply);
        })
        .await
    }

    async fn click(&self, tab: &TabId, r: &str) -> Result<()> {
        let r = r.to_owned();
        lifecycle::with_tab(self.id, tab, "click", move |view, _, reply| {
            page::input(view, r, None, reply);
        })
        .await
    }

    async fn type_text(&self, tab: &TabId, r: &str, text: &str) -> Result<()> {
        let (r, text) = (r.to_owned(), text.to_owned());
        lifecycle::with_tab(self.id, tab, "type text", move |view, _, reply| {
            page::input(view, r, Some(text), reply);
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
