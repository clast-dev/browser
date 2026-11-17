//! The portable engine interface (ADR 0034): what the service needs from a
//! browser engine. Chromium implements it first; engine-only abilities will
//! live in their own namespace (`chromium.*`), not here.
//!
//! An [`Engine`] is one running browser. A [`Context`] is an isolated part of
//! it (own tabs, cookies, storage, lock). The engine knows nothing about
//! workspaces or tokens: the service maps each workspace to one context.

use std::future::Future;

#[cfg(feature = "fake")]
pub mod fake;

/// Opaque tab id, unique within its context.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct TabId(pub String);

/// The portable abilities. An engine declares the ones it implements; the
/// service refuses an operation whose capability is missing.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Capability {
    /// Open, list and close tabs and read their URL and title.
    Open,
    Navigate,
    Snapshot,
    /// Click and type by ref.
    Input,
    Screenshot,
    /// Read a tab's console messages and uncaught exceptions. Only the
    /// tab's own documents for now: out-of-process iframes and workers are
    /// not recorded.
    Console,
    /// Read a tab's network requests and their response bodies, with the
    /// same limit as [`Capability::Console`].
    Network,
}

/// What a screenshot shows.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Area {
    Viewport,
    /// The whole document, beyond the viewport. An engine may cut a very
    /// long page at its largest texture size.
    FullPage,
    /// The border box of the element behind this ref.
    Element(String),
}

/// A page snapshot: indented accessibility lines, actionable elements tagged
/// `[ref=eN]`. Refs belong to the document the snapshot was taken from.
#[derive(Debug, Clone)]
pub struct PageSnapshot {
    pub url: String,
    pub text: String,
}

#[derive(Debug, Clone)]
pub struct TabInfo {
    pub url: String,
    pub title: String,
}

/// Console severity, coarsest first. Engines map their own kinds onto it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Level {
    Debug,
    Info,
    Warning,
    Error,
}

/// One console message or uncaught exception, oldest first. `text` and
/// `url` (the script that logged it, when known) are page-controlled.
#[derive(Debug, Clone)]
pub struct ConsoleMessage {
    pub level: Level,
    pub text: String,
    pub url: Option<String>,
}

/// One request a tab made, in the order it started. `status` is unset until
/// the response headers arrive; `failure` is set when no response came
/// (DNS, refused connection, blocked, cancelled).
#[derive(Debug, Clone)]
pub struct NetworkRequest {
    /// Engine id, for [`Context::response_body`].
    pub id: String,
    pub method: String,
    pub url: String,
    /// Document, script, fetch, image and so on, as the engine names it.
    pub resource_type: String,
    pub status: Option<u16>,
    pub mime_type: Option<String>,
    pub failure: Option<String>,
}

/// What a tab recorded, oldest first.
#[derive(Debug, Clone)]
pub struct Recorded<T> {
    pub entries: Vec<T>,
    /// The engine dropped events at least once (it fell behind the browser),
    /// so entries may be missing or show a request as still in flight.
    pub missed_events: bool,
}

/// A response body, cut to the requested size.
#[derive(Debug, Clone)]
pub struct ResponseBody {
    /// URL of the request the body answers.
    pub url: String,
    pub content: BodyContent,
    pub truncated: bool,
}

#[derive(Debug, Clone)]
pub enum BodyContent {
    Text(String),
    Binary(Vec<u8>),
}

#[derive(Debug, thiserror::Error)]
pub enum EngineError {
    #[error("unknown tab {0}")]
    UnknownTab(String),
    #[error("ref {0} belongs to a document that is gone; take a new snapshot")]
    StaleRef(String),
    #[error("ref {0} was never issued for this tab")]
    UnknownRef(String),
    #[error("element {0} cannot be acted on: {1}")]
    NotInteractable(String, String),
    #[error("unknown request {0}, or its body is no longer kept")]
    UnknownRequest(String),
    #[error("navigation failed: {0}")]
    NavigationFailed(String),
    #[error("timed out: {0}")]
    Timeout(String),
    #[error("this engine does not support {0:?}")]
    Unsupported(Capability),
    #[error("engine: {0}")]
    Engine(String),
}

pub type Result<T> = std::result::Result<T, EngineError>;

pub trait Engine: Send + Sync + 'static {
    type Context: Context;

    fn capabilities(&self) -> &'static [Capability];

    /// A new isolated context in the running browser. Never starts another
    /// browser.
    fn create_context(&self) -> impl Future<Output = Result<Self::Context>> + Send;
}

pub trait Context: Send + Sync + 'static {
    /// Opens a tab, navigated to `url` when given (`about:blank` otherwise).
    fn open_tab(&self, url: Option<&str>) -> impl Future<Output = Result<TabId>> + Send;

    /// URL and title of the tab's current document.
    fn tab_info(&self, tab: &TabId) -> impl Future<Output = Result<TabInfo>> + Send;

    /// The context's open tabs, in the order they were opened.
    fn list_tabs(&self) -> impl Future<Output = Result<Vec<(TabId, TabInfo)>>> + Send;

    /// Closes the tab. Later calls with its id fail with
    /// [`EngineError::UnknownTab`]; the id is never reused.
    fn close_tab(&self, tab: &TabId) -> impl Future<Output = Result<()>> + Send;

    /// Navigates and waits for the load event. Refs from earlier snapshots of
    /// this tab become stale.
    fn navigate(&self, tab: &TabId, url: &str) -> impl Future<Output = Result<()>> + Send;

    fn snapshot(&self, tab: &TabId) -> impl Future<Output = Result<PageSnapshot>> + Send;

    /// Clicks the element behind `r`. A ref from a replaced document fails
    /// with [`EngineError::StaleRef`]; it is never re-resolved by role or name.
    fn click(&self, tab: &TabId, r: &str) -> impl Future<Output = Result<()>> + Send;

    /// Focuses the element behind `r` and inserts `text`.
    fn type_text(
        &self,
        tab: &TabId,
        r: &str,
        text: &str,
    ) -> impl Future<Output = Result<()>> + Send;

    /// PNG of `area` of the tab, in CSS pixels at the device scale.
    fn screenshot(&self, tab: &TabId, area: &Area) -> impl Future<Output = Result<Vec<u8>>> + Send;

    /// Console messages and uncaught exceptions the tab recorded since it
    /// opened; the engine keeps only the most recent ones.
    fn console(
        &self,
        tab: &TabId,
    ) -> impl Future<Output = Result<Recorded<ConsoleMessage>>> + Send {
        let _ = tab;
        async { Err(EngineError::Unsupported(Capability::Console)) }
    }

    /// Requests the tab made since it opened; the engine keeps only the
    /// most recent ones.
    fn network(
        &self,
        tab: &TabId,
    ) -> impl Future<Output = Result<Recorded<NetworkRequest>>> + Send {
        let _ = tab;
        async { Err(EngineError::Unsupported(Capability::Network)) }
    }

    /// Body of a finished response, at most `max_bytes` of it.
    fn response_body(
        &self,
        tab: &TabId,
        request: &str,
        max_bytes: usize,
    ) -> impl Future<Output = Result<ResponseBody>> + Send {
        let _ = (tab, request, max_bytes);
        async { Err(EngineError::Unsupported(Capability::Network)) }
    }
}
