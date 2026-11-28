//! A person's input in a watched tab's view as drive input (#10): where a
//! view point lands on the page, and which keys and scrolls the view passes
//! on. Pure, so it is tested without a window.

use clast_browser_sdk::DriveInput;

/// The page point, in CSS pixels, under `point` of a view `view` points
/// large that shows a viewport of `css` CSS pixels scaled to fit and
/// centred, as an aspect-fit image view draws it. `point` counts from the
/// view's top left corner. `None` in the bars beside the drawn frame. The
/// frame's pixel density does not matter: it shows the whole viewport, so
/// only its aspect does.
pub(crate) fn page_point(point: [f64; 2], view: [f64; 2], css: [f64; 2]) -> Option<[f64; 2]> {
    if css[0] <= 0.0 || css[1] <= 0.0 {
        return None;
    }
    let scale = (view[0] / css[0]).min(view[1] / css[1]);
    let origin = [
        (view[0] - css[0] * scale) / 2.0,
        (view[1] - css[1] * scale) / 2.0,
    ];
    let at = [
        (point[0] - origin[0]) / scale,
        (point[1] - origin[1]) / scale,
    ];
    ((0.0..css[0]).contains(&at[0]) && (0.0..css[1]).contains(&at[1])).then_some(at)
}

/// The drive input of a key press in the view: a drive key by its macOS
/// virtual key code, else the plain text it types. `None` for a shortcut
/// (Command or Control held) or a key that types no text, which the window
/// keeps.
pub(crate) fn key_input(key_code: u16, text: &str, shortcut: bool) -> Option<DriveInput> {
    if shortcut {
        return None;
    }
    let key = match key_code {
        36 | 76 => "Enter",
        51 => "Backspace",
        48 => "Tab",
        123 => "ArrowLeft",
        124 => "ArrowRight",
        125 => "ArrowDown",
        126 => "ArrowUp",
        _ => {
            // Function and arrow keys type characters in the private use
            // range; Escape and the like type control characters.
            let text: String = text
                .chars()
                .filter(|c| !c.is_control() && !('\u{f700}'..='\u{f8ff}').contains(c))
                .collect();
            return (!text.is_empty()).then_some(DriveInput::Text { text });
        }
    };
    Some(DriveInput::Key { key: key.into() })
}

/// A scroll in the view as wheel deltas in CSS pixels. AppKit's deltas are
/// positive when the content moves down, the page's when it scrolls down;
/// a mouse wheel without precise deltas counts lines.
pub(crate) fn wheel_delta(delta: [f64; 2], precise: bool) -> [f64; 2] {
    let unit = if precise { 1.0 } else { LINE };
    [-delta[0] * unit, -delta[1] * unit]
}

/// CSS pixels a wheel line scrolls.
const LINE: f64 = 40.0;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_2x_frame_scaled_into_a_smaller_view_maps_to_page_points() {
        // An 800x600 CSS viewport, captured at 2x (1600x1200 px), drawn in a
        // 400x400 view: scaled to 400x300, with bars of 50 above and below.
        let (view, css) = ([400.0, 400.0], [800.0, 600.0]);
        assert_eq!(page_point([200.0, 200.0], view, css), Some([400.0, 300.0]));
        assert_eq!(page_point([0.0, 50.0], view, css), Some([0.0, 0.0]));
        assert_eq!(page_point([60.0, 80.0], view, css), Some([120.0, 60.0]));
        assert_eq!(page_point([200.0, 20.0], view, css), None, "the top bar");
        assert_eq!(
            page_point([200.0, 360.0], view, css),
            None,
            "the bottom bar"
        );
        // A view wider than the frame's aspect: bars at the sides.
        let wide = [1000.0, 300.0];
        assert_eq!(page_point([500.0, 150.0], wide, css), Some([400.0, 300.0]));
        assert_eq!(page_point([100.0, 150.0], wide, css), None);
        assert_eq!(page_point([1.0, 1.0], view, [0.0, 0.0]), None);
    }

    #[test]
    fn keys_drive_and_shortcuts_stay_with_the_window() {
        let key = |key: &str| Some(DriveInput::Key { key: key.into() });
        let text = |text: &str| Some(DriveInput::Text { text: text.into() });
        assert_eq!(key_input(36, "\r", false), key("Enter"));
        assert_eq!(key_input(76, "\u{3}", false), key("Enter"));
        assert_eq!(key_input(51, "\u{7f}", false), key("Backspace"));
        assert_eq!(key_input(48, "\t", false), key("Tab"));
        assert_eq!(key_input(126, "\u{f700}", false), key("ArrowUp"));
        assert_eq!(key_input(0, "a", false), text("a"));
        assert_eq!(key_input(0, "é", false), text("é"));
        assert_eq!(key_input(0, "a", true), None, "a shortcut");
        assert_eq!(key_input(53, "\u{1b}", false), None, "Escape");
        assert_eq!(key_input(122, "\u{f704}", false), None, "F1");
    }

    #[test]
    fn a_scroll_down_is_a_positive_wheel_delta() {
        assert_eq!(wheel_delta([0.0, -12.5], true), [-0.0, 12.5]);
        assert_eq!(wheel_delta([1.0, 2.0], false), [-40.0, -80.0]);
    }
}
