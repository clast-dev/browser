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
    /// Open a tab and read its URL and title.
    Open,
    Navigate,
    Snapshot,
    /// Click and type by ref.
    Input,
    Screenshot,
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

    /// PNG of the tab's viewport.
    fn screenshot(&self, tab: &TabId) -> impl Future<Output = Result<Vec<u8>>> + Send;
}
