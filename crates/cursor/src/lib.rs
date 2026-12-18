//! The agent cursor (#818): one drop of clear, slightly blue glass that
//! shows where an agent's pointer is, when it presses and what it aims at.
//!
//! Nothing here knows a platform. An app feeds [`Cursor`] the pointer events
//! it dispatched, asks it for a [`Pose`] each frame and hands that to a
//! [`Renderer`] attached to a transparent surface above its page view. With
//! the page's pixels under the cursor ([`Backdrop`]) the glass refracts
//! them; without, it is drawn from its lighting alone.

mod motion;
pub mod presets;
mod renderer;
mod settings;
mod shape;

pub use motion::{Cursor, IDLE_FRAME, Point, Pose, Rect};
pub use renderer::{Backdrop, Renderer, Scene, SurfaceTargetUnsafe, backdrop_side};
pub use settings::{
    Colour, Glass, Knob, Light, Motion, Settings, SettingsFile, Snapshot, Tint, Visibility,
    apply as apply_settings, reset as reset_settings, restore as restore_settings,
    snapshot as snapshot_settings, write as write_settings,
};
