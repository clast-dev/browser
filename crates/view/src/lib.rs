//! App-side presentation of service tabs. Use the SDK's ordinary client
//! connection for navigation and tab state, and a workspace host for views.

// Platform-independent, so Linux CI runs its tests too.
#[cfg(any(target_os = "macos", test))]
mod actions;
#[cfg(target_os = "macos")]
mod appkit;
#[cfg(target_os = "macos")]
mod cursor;
#[cfg(target_os = "macos")]
mod hosted;
#[cfg(unix)]
pub mod personal;
#[cfg(target_os = "macos")]
mod relay;
#[cfg(unix)]
mod wire;

#[cfg(target_os = "macos")]
pub use actions::AgentAction;
#[cfg(target_os = "macos")]
pub use appkit::{AppKitHost, ViewEvent, ViewNavigation};
#[cfg(target_os = "macos")]
pub use clast_browser_engine_webkit::{
    LoginForm, Password, SameSite, SavedLogins, SignIn, StoreCookie, StoreId, read_cookies,
    write_cookies,
};
use clast_browser_sdk::Tab;
#[cfg(target_os = "macos")]
pub use cursor::AgentCursorState;

/// A rectangle in the native parent's local units and coordinate space.
/// AppKit uses points. A non-flipped parent's origin is at the bottom left
/// with y increasing upward. A flipped parent's origin is at the top left
/// with y increasing downward.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Bounds {
    pub x: f64,
    pub y: f64,
    pub width: f64,
    pub height: f64,
}

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("native view operations require the AppKit main thread")]
    WrongThread,
    #[error("no live view for service tab {0}")]
    NoView(String),
    #[error("tab {0} has no mounted view")]
    NotMounted(String),
    #[error("invalid view bounds")]
    InvalidBounds,
    #[error("a view cannot be mounted inside itself")]
    InvalidParent,
    #[error("the window could not focus this view")]
    FocusRejected,
    #[error("this system does not support inspecting embedded views")]
    InspectorUnavailable,
    #[error("the workspace host disconnected")]
    Disconnected,
    #[error(transparent)]
    Service(#[from] clast_browser_sdk::Error),
    #[error("view engine: {0}")]
    Engine(String),
}

pub type Result<T> = std::result::Result<T, Error>;

#[cfg(target_os = "macos")]
fn engine_error(error: clast_browser_engine::EngineError) -> Error {
    Error::Engine(error.to_string())
}

/// Local presentation of a hosted workspace's service tabs. Implementations
/// choose the native parent type. Call these methods on the UI thread.
pub trait ViewHost {
    type Parent: ?Sized;

    /// Attach the tab's live view, moving it if it already has a parent.
    /// Moving closes the tab's inspector. While the inspector is docked, the
    /// engine sizes the view next to it, so `bounds` is ignored.
    fn mount(&self, tab: &Tab, parent: &Self::Parent, bounds: Bounds) -> Result<()>;
    fn set_bounds(&self, tab: &Tab, bounds: Bounds) -> Result<()>;
    fn focus(&self, tab: &Tab) -> Result<()>;
    /// Allow or revoke an external inspector (Safari's) for the mounted tab.
    fn devtools(&self, tab: &Tab, enabled: bool) -> Result<()>;
    /// Show or close the engine's own developer tools for the mounted tab,
    /// docked in the view's parent. `InspectorUnavailable` means this system
    /// has none; `devtools` is the fallback. Showing completes asynchronously.
    fn inspector(&self, tab: &Tab, open: bool) -> Result<()>;
    /// Whether the tab's developer tools are open or opening, docked or in
    /// their own window.
    fn inspector_open(&self, tab: &Tab) -> bool;
    /// Close the inspector, detach the view and revoke developer tools. The
    /// tab remains live. Returns `Ok(())` if the live view is already
    /// unmounted.
    fn unmount(&self, tab: &Tab) -> Result<()>;
}
