//! View geometry, text composition, input coalescing and the end of watched tabs.

use std::{io::ErrorKind, ops::Range};

use clast_browser_sdk::{DriveInput, Error, ErrorCode};

pub(crate) const SERVICE_STOPPED: &str = "The browser service stopped.";

pub(crate) fn connection_message(error: &Error) -> Option<&'static str> {
    match error {
        Error::Rejected(_) => Some("The browser service refused the window's connection."),
        Error::Io(error)
            if matches!(
                error.kind(),
                ErrorKind::ConnectionRefused | ErrorKind::NotFound
            ) =>
        {
            Some("Could not connect to the browser service.")
        }
        _ => None,
    }
}

/// Why the watch of a tab ended, for the person.
pub(crate) fn ended_message(error: &Error) -> String {
    if let Some(message) = connection_message(error) {
        return message.into();
    }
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

/// The text the window's input method hands the watched page (#14):
/// composed text (a dead key's accent, an input method's candidates) shows
/// in the page as a composition until committed text replaces it.
#[derive(Debug, Default)]
pub(crate) struct Composer {
    marked: String,
    /// The input method's selected segment of `marked`, in UTF-16 units;
    /// `None` is the caret at its end.
    selected: Option<[usize; 2]>,
}

impl Composer {
    /// The text being composed, empty when none is.
    pub(crate) fn marked(&self) -> &str {
        &self.marked
    }

    /// The selected segment of the composition, in UTF-16 units: the
    /// caret at its end unless the input method selected one.
    pub(crate) fn selected(&self) -> Range<usize> {
        let end = self.marked.encode_utf16().count();
        self.selected.map_or(end..end, |[start, end]| start..end)
    }

    /// The input method committed `text` in place of any composition.
    pub(crate) fn commit(&mut self, text: &str) -> Option<DriveInput> {
        self.selected = None;
        let composed = !std::mem::take(&mut self.marked).is_empty();
        if !text.is_empty() {
            Some(DriveInput::Text { text: text.into() })
        } else {
            composed.then(|| DriveInput::Compose {
                text: String::new(),
                selection: None,
            })
        }
    }

    /// The input method shows `text` as the composition, with `selected`
    /// (UTF-16 units within `text`) as its active segment or caret.
    pub(crate) fn mark(
        &mut self,
        text: &str,
        selected: Option<Range<usize>>,
    ) -> Option<DriveInput> {
        if self.marked.is_empty() && text.is_empty() {
            return None;
        }
        self.marked = text.into();
        // Kept within the text; a caret at the end is the default.
        let len = text.encode_utf16().count();
        self.selected = selected
            .map(|range| {
                let end = range.end.min(len);
                [range.start.min(end), end]
            })
            .filter(|&range| range != [len, len]);
        let selection = self.selected.map(|range| range.map(|i| i as u32));
        Some(DriveInput::Compose {
            text: text.into(),
            selection,
        })
    }

    /// The input method keeps the composition as typed text.
    pub(crate) fn unmark(&mut self) -> Option<DriveInput> {
        self.selected = None;
        let marked = std::mem::take(&mut self.marked);
        (!marked.is_empty()).then_some(DriveInput::Text { text: marked })
    }

    /// The keys left the page mid-composition: it goes, uncommitted.
    pub(crate) fn cancel(&mut self) -> Option<DriveInput> {
        self.selected = None;
        let marked = std::mem::take(&mut self.marked);
        (!marked.is_empty()).then(|| DriveInput::Compose {
            text: String::new(),
            selection: None,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use clast_browser_sdk::ErrorBody;

    /// The German layout's "Grüße ^ä" as macOS's input method reports it:
    /// ü and ß are keys of their own; ^ is a dead key, shown as a
    /// composition, and the ä after it commits both.
    #[test]
    fn a_dead_key_shows_as_a_composition_until_the_next_key_commits_it() {
        let mut composer = Composer::default();
        let text = |t: &str| Some(DriveInput::Text { text: t.into() });
        let mut sent = Vec::new();
        for typed in ["G", "r", "ü", "ß", "e", " "] {
            sent.push(composer.commit(typed));
        }
        sent.push(composer.mark("^", None));
        assert_eq!(composer.marked(), "^");
        sent.push(composer.commit("^ä"));
        assert_eq!(composer.marked(), "");
        assert_eq!(
            sent,
            [
                text("G"),
                text("r"),
                text("ü"),
                text("ß"),
                text("e"),
                text(" "),
                Some(DriveInput::Compose {
                    text: "^".into(),
                    selection: None,
                }),
                text("^ä"),
            ]
        );
    }

    #[test]
    fn a_composition_ends_by_commit_unmark_or_cancel() {
        let mut composer = Composer::default();
        let cancel = Some(DriveInput::Compose {
            text: String::new(),
            selection: None,
        });
        assert_eq!(composer.mark("", None), None, "nothing to clear");
        composer.mark("にほん", None);
        assert_eq!(composer.commit(""), cancel, "an empty commit clears it");
        composer.mark("´", None);
        assert_eq!(
            composer.unmark(),
            Some(DriveInput::Text { text: "´".into() })
        );
        assert_eq!(composer.unmark(), None);
        composer.mark("^", None);
        assert_eq!(composer.cancel(), cancel);
        assert_eq!(composer.cancel(), None);
    }

    /// A multi-segment conversion: the input method's active segment goes
    /// to the page, kept within the text; a caret at the end is the default.
    #[test]
    fn the_input_method_selected_segment_reaches_the_page() {
        let mut composer = Composer::default();
        let compose = |text: &str, selection| {
            Some(DriveInput::Compose {
                text: text.into(),
                selection,
            })
        };
        assert_eq!(
            composer.mark("日本語", Some(1..3)),
            compose("日本語", Some([1, 3]))
        );
        assert_eq!(composer.selected(), 1..3);
        assert_eq!(
            composer.mark("日本", Some(0..9)),
            compose("日本", Some([0, 2])),
            "kept within the text"
        );
        assert_eq!(composer.mark("にほ", Some(2..2)), compose("にほ", None));
        assert_eq!(composer.selected(), 2..2, "the caret at the end");
        composer.commit("日本");
        assert_eq!(composer.selected(), 0..0);
    }

    #[test]
    fn a_refused_owner_connection_has_a_plain_message() {
        let rejected = Error::Rejected(ErrorBody {
            code: ErrorCode::Unauthorized,
            message: "invalid token".into(),
        });
        for (error, message) in [
            (
                rejected,
                "The browser service refused the window's connection.",
            ),
            (
                Error::Io(ErrorKind::ConnectionRefused.into()),
                "Could not connect to the browser service.",
            ),
        ] {
            assert_eq!(connection_message(&error), Some(message));
            assert_eq!(ended_message(&error), message);
        }
        assert_eq!(SERVICE_STOPPED, "The browser service stopped.");
    }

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
