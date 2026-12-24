//! The shared colors and sizes, and the native forms of a color that only
//! AppKit views need.

use objc2::{msg_send, rc::Retained};
use objc2_app_kit::{NSColor, NSView};

pub(super) use crate::ui::theme::*;

pub(super) fn native_color(color: impl Into<gpui::Rgba>) -> Retained<NSColor> {
    let gpui::Rgba { r, g, b, a } = color.into();
    NSColor::colorWithSRGBRed_green_blue_alpha(r.into(), g.into(), b.into(), a.into())
}

pub(super) fn set_layer_color(view: &NSView, color: impl Into<gpui::Rgba>, border: bool) {
    let color = native_color(color).CGColor();
    // SAFETY: These are CALayer setters on a layer-backed view's main thread.
    unsafe {
        let layer: *mut objc2::runtime::AnyObject = msg_send![view, layer];
        if border {
            let _: () = msg_send![layer, setBorderColor: &*color];
            let _: () = msg_send![layer, setBorderWidth: 1_f64];
        } else {
            let _: () = msg_send![layer, setBackgroundColor: &*color];
        }
    }
}
