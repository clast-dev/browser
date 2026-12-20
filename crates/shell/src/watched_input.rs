//! View geometry, input coalescing and the end of watched tabs.

use clast_browser_sdk::{DriveInput, Error, ErrorCode};

/// Why the watch of a tab ended, for the person.
pub(crate) fn ended_message(error: &Error) -> String {
    match error {
        Error::Service(body) => match body.code {
            ErrorCode::UnknownTab | ErrorCode::TabClosed => "The watched tab closed.".into(),
            // A closed session's grants are gone before its watch ends.
            ErrorCode::UnknownSession | ErrorCode::Unauthorized => {
                "The watched session ended.".into()
            }
            _ => format!("Watching stopped: {}", body.message),
        },
        _ => format!("Watching stopped: {error}"),
    }
}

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

/// [`page_point`] for a pointer that left the drawn frame during a press:
/// the nearest page point, so a drag that leaves the view, and the release
/// outside it, still reach the page at its edge. `None` only for a viewport
/// without a size.
pub(crate) fn page_point_clamped(
    point: [f64; 2],
    view: [f64; 2],
    css: [f64; 2],
) -> Option<[f64; 2]> {
    if css[0] <= 0.0 || css[1] <= 0.0 {
        return None;
    }
    let scale = (view[0] / css[0]).min(view[1] / css[1]);
    let origin = [
        (view[0] - css[0] * scale) / 2.0,
        (view[1] - css[1] * scale) / 2.0,
    ];
    // Strictly inside, as `page_point` has it: a page point of `css` is off.
    let edge = |at: f64, size: f64| at.clamp(0.0, size - f64::EPSILON.max(size * 1e-9));
    Some([
        edge((point[0] - origin[0]) / scale, css[0]),
        edge((point[1] - origin[1]) / scale, css[1]),
    ])
}

/// The cursor the page shows under the pointer, as the view draws it: the
/// CSS keywords a person can tell apart, the arrow for the rest.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) enum PageCursor {
    #[default]
    Arrow,
    Hand,
    Text,
    Crosshair,
    OpenHand,
    ClosedHand,
    NotAllowed,
    ResizeHorizontal,
    ResizeVertical,
    ResizeDiagonalDown,
    ResizeDiagonalUp,
    Copy,
    Link,
    ContextMenu,
}

impl PageCursor {
    /// The cursor for a CSS `cursor` keyword ([`clast_browser_sdk::Reply::Cursor`]).
    pub(crate) fn from_css(keyword: &str) -> Self {
        match keyword {
            "pointer" => Self::Hand,
            "text" | "vertical-text" => Self::Text,
            "crosshair" => Self::Crosshair,
            "grab" => Self::OpenHand,
            "grabbing" => Self::ClosedHand,
            "not-allowed" | "no-drop" => Self::NotAllowed,
            "e-resize" | "w-resize" | "ew-resize" | "col-resize" => Self::ResizeHorizontal,
            "n-resize" | "s-resize" | "ns-resize" | "row-resize" => Self::ResizeVertical,
            "nwse-resize" | "nw-resize" | "se-resize" => Self::ResizeDiagonalDown,
            "nesw-resize" | "ne-resize" | "sw-resize" => Self::ResizeDiagonalUp,
            "copy" => Self::Copy,
            "alias" => Self::Link,
            "context-menu" => Self::ContextMenu,
            _ => Self::Arrow,
        }
    }
}

/// Folds `next` into `last` when they are one continuing motion, so a
/// queue of them costs one round trip: a pointer move replaces an earlier
/// move with the same button state, and a wheel adds to an earlier wheel.
/// Gives `next` back when it is something else.
pub(crate) fn merge(last: &mut DriveInput, next: DriveInput) -> Option<DriveInput> {
    match (&mut *last, next) {
        (
            DriveInput::Move { pressed, .. },
            next @ DriveInput::Move {
                pressed: next_pressed,
                ..
            },
        ) if *pressed == next_pressed => {
            *last = next;
            None
        }
        // Only wheels over the same point that scroll the same way: the
        // sum is then one scroll of the same element, in the same direction.
        (
            DriveInput::Wheel {
                x,
                y,
                delta_x,
                delta_y,
            },
            DriveInput::Wheel {
                x: next_x,
                y: next_y,
                delta_x: next_delta_x,
                delta_y: next_delta_y,
            },
        ) if (*x, *y) == (next_x, next_y)
            && *delta_x * next_delta_x >= 0.0
            && *delta_y * next_delta_y >= 0.0 =>
        {
            *delta_x += next_delta_x;
            *delta_y += next_delta_y;
            None
        }
        (_, next) => Some(next),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use clast_browser_sdk::ErrorBody;

    #[test]
    fn the_end_of_a_watch_is_told_in_plain_words() {
        let ended = |code, message: &str| {
            ended_message(&Error::Service(ErrorBody {
                code,
                message: message.into(),
            }))
        };
        let session = "The watched session ended.";
        assert_eq!(ended(ErrorCode::Unauthorized, "invalid token"), session);
        assert_eq!(ended(ErrorCode::UnknownSession, "no w1"), session);
        assert_eq!(ended(ErrorCode::TabClosed, "t1"), "The watched tab closed.");
        let other = ended(ErrorCode::Engine, "no screencast");
        assert_eq!(other, "Watching stopped: no screencast");
    }
}
