//! What the windows share at the top beside the sidebar: the strip over a
//! screen, on a Mac over the page too, and the buttons that send the page
//! back, forward and around again. On Linux and Windows the page's toolbar
//! has rows of its own, as it can need two.

use gpui::{ElementId, Styled};
use gpui_component::{
    Disableable as _,
    button::{Button, ButtonVariants as _},
};
use gpui_kit_assets::IconName;

use super::theme;

pub(crate) const HEIGHT: f32 = 44.;
pub(crate) const BUTTON: f32 = 28.;
pub(crate) const GAP: f32 = 4.;

/// Makes `on` the strip, for a window whose strip also moves it.
pub(crate) fn strip<E: Styled>(on: E) -> E {
    on.flex_none()
        .min_h(theme::ui(HEIGHT))
        .px(theme::ui(12.))
        .flex()
        .items_center()
        .border_b_1()
        .border_color(theme::LINE)
}

/// Where a button beside the address sends the page.
#[derive(Clone, Copy)]
pub(crate) enum Travel {
    Back,
    Forward,
    Reload,
    Stop,
}

impl Travel {
    /// In their order. While the page loads, the last one stops that.
    pub fn all(loading: bool) -> [Self; 3] {
        let last = if loading { Self::Stop } else { Self::Reload };
        [Self::Back, Self::Forward, last]
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Back => "Back",
            Self::Forward => "Forward",
            Self::Reload => "Reload",
            Self::Stop => "Stop",
        }
    }

    pub fn button(self, id: impl Into<ElementId>, enabled: bool) -> Button {
        let icon = match self {
            Self::Back => IconName::ArrowLeft,
            Self::Forward => IconName::ArrowRight,
            Self::Reload => IconName::RefreshCw,
            Self::Stop => IconName::Square,
        };
        Button::new(id)
            .ghost()
            .icon(icon)
            .size(theme::ui(BUTTON))
            .accessibility_label(self.label())
            .disabled(!enabled)
    }
}
