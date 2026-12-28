//! Finding a button of the window where AccessKit says it is.

use objc2::runtime::{NSObject, NSObjectProtocol as _};
use objc2::{msg_send, rc::Retained, sel};
use objc2_foundation::{NSArray, NSRect, NSString};

/// The screen frame of the first button whose name `wanted` accepts, or of
/// the first such one that takes a click.
pub(super) fn find_button(
    node: &NSObject,
    enabled: bool,
    wanted: &dyn Fn(&str) -> bool,
) -> Option<NSRect> {
    find_button_by(node, enabled, false, wanted)
}

pub(super) fn find_button_by(
    node: &NSObject,
    enabled: bool,
    by_id: bool,
    wanted: &dyn Fn(&str) -> bool,
) -> Option<NSRect> {
    // SAFETY: AccessKit nodes and AppKit views are read on the main thread.
    // The node class decides which NSAccessibility selectors it implements.
    unsafe {
        let attribute = if by_id {
            sel!(accessibilityIdentifier)
        } else {
            sel!(accessibilityTitle)
        };
        if node.respondsToSelector(attribute)
            && node.respondsToSelector(sel!(accessibilityRole))
            && node.respondsToSelector(sel!(accessibilityFrame))
        {
            let value: Option<Retained<NSString>> = msg_send![node, performSelector: attribute];
            let role: Option<Retained<NSString>> = msg_send![node, accessibilityRole];
            let takes_clicks = || -> bool {
                node.respondsToSelector(sel!(isAccessibilityEnabled))
                    && msg_send![node, isAccessibilityEnabled]
            };
            // A button with a pressed state is a check box to AppKit.
            let is_button = role
                .is_some_and(|role| matches!(role.to_string().as_str(), "AXButton" | "AXCheckBox"));
            if is_button
                && value.is_some_and(|value| wanted(&value.to_string()))
                && (!enabled || takes_clicks())
            {
                let frame: NSRect = msg_send![node, accessibilityFrame];
                return (frame.size.width > 0. && frame.size.height > 0.).then_some(frame);
            }
        }
        if !node.respondsToSelector(sel!(accessibilityChildren)) {
            return None;
        }
        let children: Option<Retained<NSArray<NSObject>>> = msg_send![node, accessibilityChildren];
        children?
            .iter()
            .find_map(|child| find_button_by(&child, enabled, by_id, wanted))
    }
}
