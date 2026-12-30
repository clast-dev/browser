//! View geometry, text composition, input coalescing and the end of watched tabs.

use std::ops::Range;

use clast_browser_sdk::{DriveInput, Error, ErrorCode};
use std::io::ErrorKind;

/// The service went away under a window connected to it.
pub const SERVICE_STOPPED: &str = "The browser service stopped.";

/// An open connection to it ended.
pub const CONNECTION_LOST: &str = "The connection to the browser service was lost.";

/// The app that shows a session's tabs is not running.
pub const BROWSER_AWAY: &str =
    "This session's browser does not answer. The tab works again once it does.";

/// What the person did got no answer in time, or the browser is away.
pub const BROWSER_SILENT: &str = "This session's browser did not answer. Try again.";

/// The browser hangs, or the page is stuck in a script, which trying again
/// does not help.
pub const INPUT_TIMED_OUT: &str = "The browser did not answer in time. Try again. If it keeps happening, close the tab or end its session.";

/// A session's browser ended, and the session ends with it.
pub const BROWSER_ENDED: &str =
    "This session's browser ended. Ask the agent to open the page in a new session.";

/// Why there is no owner connection to the service, for the person.
pub fn connection_message(error: &Error) -> Option<&'static str> {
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
        Error::Io(error) if error.kind() == ErrorKind::ConnectionAborted => Some(CONNECTION_LOST),
        _ => None,
    }
}

/// Why the window lost its own connection to the service, for the person.
#[cfg(any(test, target_os = "macos"))]
pub fn disconnect_message(error: &Error) -> String {
    match error {
        Error::Protocol(message) => message.clone(),
        _ => connection_message(error).map_or_else(|| error.to_string(), str::to_owned),
    }
}

/// Why the watch of a tab ended, for the person.
pub fn ended_message(error: &Error) -> String {
    if let Some(message) = connection_message(error) {
        return message.into();
    }
    match error {
        Error::Service(body) => match body.code {
            ErrorCode::UnknownTab | ErrorCode::TabClosed => "The watched tab closed.".into(),
            ErrorCode::HostGone => BROWSER_ENDED.into(),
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
pub fn page_point(point: [f64; 2], view: [f64; 2], css: [f64; 2]) -> Option<[f64; 2]> {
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
pub fn page_point_clamped(point: [f64; 2], view: [f64; 2], css: [f64; 2]) -> Option<[f64; 2]> {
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
pub enum PageCursor {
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
    pub fn from_css(keyword: &str) -> Self {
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
pub fn merge(last: &mut DriveInput, next: DriveInput) -> Option<DriveInput> {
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
pub struct Composer {
    marked: String,
    /// The input method's selected segment of `marked`, in UTF-16 units;
    /// `None` is the caret at its end.
    selected: Option<[usize; 2]>,
}

impl Composer {
    /// The text being composed, empty when none is.
    pub fn marked(&self) -> &str {
        &self.marked
    }

    /// The selected segment of the composition, in UTF-16 units: the
    /// caret at its end unless the input method selected one.
    pub fn selected(&self) -> Range<usize> {
        let end = self.marked.encode_utf16().count();
        self.selected.map_or(end..end, |[start, end]| start..end)
    }

    /// The input method committed `text` in place of any composition.
    pub fn commit(&mut self, text: &str) -> Option<DriveInput> {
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
    pub fn mark(&mut self, text: &str, selected: Option<Range<usize>>) -> Option<DriveInput> {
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
    pub fn unmark(&mut self) -> Option<DriveInput> {
        self.selected = None;
        let marked = std::mem::take(&mut self.marked);
        (!marked.is_empty()).then_some(DriveInput::Text { text: marked })
    }

    /// The keys left the page mid-composition: it goes, uncommitted.
    pub fn cancel(&mut self) -> Option<DriveInput> {
        self.selected = None;
        let marked = std::mem::take(&mut self.marked);
        (!marked.is_empty()).then(|| DriveInput::Compose {
            text: String::new(),
            selection: None,
        })
    }
}

/// A field of the window that typing goes to.
#[cfg(any(test, target_os = "linux", windows))]
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Field {
    /// The prompt of the page dialog with this id.
    Prompt(u64),
    Page,
    /// A field of a tab the window no longer watches. Typing never goes there.
    OtherTab,
}

/// The field an input method composes in. It does not know when the person
/// moves to another field mid-composition, and may commit there later: what
/// it sends goes to the field it started in, or nowhere.
#[cfg(any(test, target_os = "linux", windows))]
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Composition(Option<Field>);

#[cfg(any(test, target_os = "linux", windows))]
impl Composition {
    /// Whether an edit of the input method may go to `now`, the field
    /// typing goes to. `ends`: the edit commits or cancels; an edit refused
    /// so ends the composition all the same.
    pub fn admits(&mut self, now: Option<Field>, ends: bool) -> bool {
        let left = self.left_behind(now);
        if left && ends {
            self.0 = None;
        }
        !left
    }

    /// Whether the input method still composes for a field other than `now`,
    /// as far as it has said.
    pub fn left_behind(&self, now: Option<Field>) -> bool {
        self.0.is_some_and(|started| Some(started) != now)
    }

    /// The edit went to `now`, and leaves a composition there or none.
    pub fn composed(&mut self, now: Option<Field>, composing: bool) {
        self.0 = now.filter(|_| composing);
    }

    /// The window watches another tab: a composition stays with the old one.
    pub fn switch_tab(&mut self) {
        self.0 = self.0.map(|_| Field::OtherTab);
    }
}

/// `ch` as one line of the app's own text shows it.
pub fn visible_char(ch: char) -> char {
    match ch {
        // Explicit bidirectional formatting and line separators cannot
        // rearrange chrome or expand a single line.
        '\u{2028}'..='\u{202e}'
        | '\u{2066}'..='\u{2069}'
        | '\u{200e}'
        | '\u{200f}'
        | '\u{061c}' => ' ',
        ch if ch.is_control() => ' ',
        ch => ch,
    }
}

#[cfg(any(test, target_os = "linux", windows))]
pub mod dialogs {
    use super::visible_char;
    use clast_browser_sdk::{DialogKind, WatchedDialog};
    use std::{
        collections::{HashMap, HashSet},
        ops::Range,
        time::{Duration, Instant},
    };

    const ANSWER_DELAY: Duration = Duration::from_millis(400);

    #[derive(Default)]
    pub struct DialogInput {
        dialog: Option<u64>,
        ready_at: Option<Instant>,
        keys: HashMap<String, bool>,
        /// The keys pressed in the page and not released since.
        page_keys: HashSet<String>,
        button_press: Option<bool>,
    }

    impl DialogInput {
        pub fn track(&mut self, dialog: Option<u64>) {
            if self.dialog == dialog {
                return;
            }
            self.dialog = dialog;
            self.ready_at = None;
            self.button_press = None;
            // Until release, repeats still belong to the previous input context.
            self.keys.values_mut().for_each(|allowed| *allowed = false);
            self.page_keys.clear();
        }

        pub fn show(&mut self, now: Instant) -> Option<Instant> {
            if self.dialog.is_none() || self.ready_at.is_some() {
                return None;
            }
            let ready_at = now + ANSWER_DELAY;
            self.ready_at = Some(ready_at);
            Some(ready_at)
        }

        pub fn ready(&self, now: Instant) -> bool {
            self.ready_at.is_some_and(|ready_at| now >= ready_at)
        }

        pub fn key_down(&mut self, key: &str, held: bool, enabled: bool) -> bool {
            let allowed = self.keys.entry(key.to_owned()).or_default();
            if !held {
                *allowed = enabled;
            }
            enabled && *allowed
        }

        pub fn key_up(&mut self, key: &str) {
            self.keys.remove(key);
            self.page_keys.remove(key);
        }

        /// Whether a key does not go to the page: a repeat does only if its
        /// press went there too, not to a dialog or another tab.
        pub fn blocks_page_key(&mut self, key: &str, held: bool) -> bool {
            if !held {
                self.key_up(key);
                self.page_keys.insert(key.to_owned());
            }
            self.keys.contains_key(key) || !self.page_keys.contains(key)
        }

        pub fn press_button(&mut self, accept: bool, enabled: bool) {
            self.button_press = enabled.then_some(accept);
        }

        pub fn take_button_press(&mut self, accept: bool) -> bool {
            self.button_press.take() == Some(accept)
        }
    }

    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    pub enum DialogKey {
        Answer(bool),
        Paste,
        SelectAll,
        Edit,
        ScrollLine(i8),
        ScrollPage(i8),
    }

    pub fn dialog_key(
        kind: DialogKind,
        key: &str,
        control: bool,
        plain: bool,
    ) -> Option<DialogKey> {
        match (key, control, plain, kind) {
            ("enter", false, true, _) => Some(DialogKey::Answer(true)),
            // Dismissing an alert acknowledges its only button.
            ("escape", false, true, kind) => Some(DialogKey::Answer(kind == DialogKind::Alert)),
            ("up", false, true, _) => Some(DialogKey::ScrollLine(-1)),
            ("down", false, true, _) => Some(DialogKey::ScrollLine(1)),
            ("pageup", false, true, _) => Some(DialogKey::ScrollPage(-1)),
            ("pagedown", false, true, _) => Some(DialogKey::ScrollPage(1)),
            ("v", true, true, DialogKind::Prompt) => Some(DialogKey::Paste),
            ("a", true, true, DialogKind::Prompt) => Some(DialogKey::SelectAll),
            (
                "left" | "right" | "home" | "end" | "backspace" | "delete",
                false,
                _,
                DialogKind::Prompt,
            ) => Some(DialogKey::Edit),
            _ => None,
        }
    }

    pub fn dialog_labels(kind: DialogKind) -> (&'static str, &'static str, Option<&'static str>) {
        match kind {
            DialogKind::Alert => ("Alert", "OK", None),
            DialogKind::Confirm => ("Confirmation", "OK", Some("Cancel")),
            DialogKind::Prompt => ("Prompt", "OK", Some("Cancel")),
            DialogKind::BeforeUnload => ("Leave this page?", "Leave", Some("Stay")),
        }
    }

    pub fn dialog_origin(origin: &str) -> Option<String> {
        let clean: String = origin.chars().map(visible_char).collect();
        if clean.contains(' ') {
            return None;
        }
        let origin = url::Url::parse(&clean).ok()?.origin();
        matches!(origin, url::Origin::Tuple(..)).then(|| origin.ascii_serialization())
    }

    /// Limit the text the window lays out and preserve the page's line breaks.
    pub fn dialog_message(text: &str) -> (String, bool) {
        const MAX_CHARS: usize = 2048;
        let mut clean = String::new();
        let mut chars = text.chars().peekable();
        for _ in 0..MAX_CHARS {
            match chars.next() {
                Some('\r') if chars.peek() == Some(&'\n') => continue,
                Some('\r' | '\n') => clean.push('\n'),
                Some(ch) => clean.push(visible_char(ch)),
                None => return (clean, false),
            }
        }
        (clean, chars.peek().is_some())
    }

    /// The prompt belongs to this dialog ID and this stint of human control.
    pub fn prompt_for(
        prompt: Option<Prompt>,
        dialog: Option<&WatchedDialog>,
        driving: bool,
    ) -> Option<Prompt> {
        let dialog = dialog.filter(|open| driving && open.dialog.kind == DialogKind::Prompt)?;
        prompt.filter(|prompt| prompt.id == dialog.id).or_else(|| {
            let text = dialog
                .dialog
                .default_prompt
                .as_ref()
                .map_or("", |text| text.text.as_str());
            Some(Prompt {
                id: dialog.id,
                line: LineEdit::new(text),
            })
        })
    }

    #[derive(Debug)]
    pub struct Prompt {
        id: u64,
        pub line: LineEdit,
    }

    impl Prompt {
        /// Omit an untouched default so the browser uses the page's full value.
        pub fn answer(&self) -> Option<String> {
            self.line.edited.then(|| self.line.text.clone())
        }
    }

    /// One line of text being edited in the window.
    #[derive(Debug)]
    pub struct LineEdit {
        text: String,
        selection: Range<usize>,
        edited: bool,
    }

    impl LineEdit {
        /// `text` with the caret at its end.
        pub fn new(text: &str) -> Self {
            Self {
                text: text.to_owned(),
                selection: text.len()..text.len(),
                edited: false,
            }
        }

        #[cfg(any(target_os = "linux", windows))]
        pub fn text(&self) -> &str {
            &self.text
        }

        pub fn parts(&self) -> (&str, &str, &str) {
            (
                &self.text[..self.selection.start],
                &self.text[self.selection.clone()],
                &self.text[self.selection.end..],
            )
        }

        pub fn selection_utf16(&self) -> Range<usize> {
            let (before, selected, _) = self.parts();
            let start = before.encode_utf16().count();
            start..start + selected.encode_utf16().count()
        }

        pub fn insert(&mut self, text: &str) {
            // Keep Unicode input intact.
            let text: String = text
                .chars()
                .filter(|ch| !matches!(ch, '\r' | '\n'))
                .collect();
            self.text.replace_range(self.selection.clone(), &text);
            let end = self.selection.start + text.len();
            self.selection = end..end;
            self.edited = true;
        }

        pub fn select_all(&mut self) {
            self.selection = 0..self.text.len();
        }

        pub fn edit(&mut self, key: &str) {
            let (before, _, after) = self.parts();
            let start = self.selection.start;
            let end = self.selection.end;
            let prev = || {
                before
                    .char_indices()
                    .next_back()
                    .map_or(0, |(index, _)| index)
            };
            let next = || end + after.chars().next().map_or(0, char::len_utf8);
            match key {
                "left" => {
                    let at = if start == end { prev() } else { start };
                    self.selection = at..at;
                }
                "right" => {
                    let at = if start == end { next() } else { end };
                    self.selection = at..at;
                }
                "home" => self.selection = 0..0,
                "end" => self.selection = self.text.len()..self.text.len(),
                "backspace" | "delete" => {
                    if start == end {
                        self.selection = if key == "backspace" {
                            prev()..end
                        } else {
                            start..next()
                        };
                    }
                    if !self.selection.is_empty() {
                        self.insert("");
                    }
                }
                _ => {}
            }
        }
    }

    #[cfg(test)]
    mod tests {
        use super::*;
        use clast_browser_sdk::{Dialog, Untrusted};

        fn prompt(id: u64) -> WatchedDialog {
            let page = |text: &str| Untrusted {
                text: text.into(),
                origin: "fixture.test".into(),
                nonce: "page".into(),
            };
            WatchedDialog {
                id,
                dialog: Dialog {
                    kind: DialogKind::Prompt,
                    message: page("Say something"),
                    default_prompt: Some(page("Grüße")),
                },
            }
        }

        #[test]
        fn watched_dialog_prompt_draft_belongs_to_one_dialog_and_lease() {
            let first = prompt(1);
            assert!(prompt_for(None, Some(&first), false).is_none());
            let mut draft = prompt_for(None, Some(&first), true).unwrap();
            assert_eq!(draft.line.parts().0, "Grüße");
            assert_eq!(draft.answer(), None);
            draft.line.select_all();
            assert_eq!(draft.line.selection_utf16(), 0..5);
            draft.line.insert("Äpfel 🍏");
            draft.line.edit("backspace");
            draft.line.edit("left");
            draft.line.insert("é");
            let draft = prompt_for(Some(draft), Some(&first), true).unwrap();
            assert_eq!(draft.answer().as_deref(), Some("Äpfelé "));
            let second = prompt(2);
            let draft = prompt_for(Some(draft), Some(&second), true).unwrap();
            assert_eq!(draft.line.parts().0, "Grüße");
            assert!(prompt_for(Some(draft), None, true).is_none());
            assert!(
                prompt_for(prompt_for(None, Some(&second), true), Some(&second), false).is_none()
            );
        }

        #[test]
        fn watched_dialog_keys_only_offer_answers_and_prompt_editing() {
            let kind = DialogKind::Confirm;
            assert_eq!(
                dialog_key(kind, "enter", false, true),
                Some(DialogKey::Answer(true))
            );
            assert_eq!(
                dialog_key(kind, "escape", false, true),
                Some(DialogKey::Answer(false))
            );
            assert_eq!(dialog_key(kind, "v", true, true), None);
            assert_eq!(
                dialog_key(DialogKind::Prompt, "v", true, true),
                Some(DialogKey::Paste)
            );
            assert_eq!(
                dialog_key(DialogKind::Alert, "escape", false, true),
                Some(DialogKey::Answer(true))
            );
            assert!(dialog_labels(DialogKind::Alert).2.is_none());
            assert!(dialog_labels(DialogKind::BeforeUnload).2.is_some());
            assert_eq!(dialog_key(DialogKind::Prompt, "ü", false, true), None);
        }

        #[test]
        fn dialog_input_waits_after_each_show_and_rejects_early_presses_afterward() {
            let mut input = DialogInput::default();
            let start = Instant::now();
            let deadline = start + Duration::from_millis(400);
            assert!(input.show(start).is_none());
            input.track(Some(1));
            assert!(!input.ready(start));
            assert_eq!(input.show(start), Some(deadline));
            let early = deadline - Duration::from_millis(1);
            input.track(Some(1));
            assert!(input.show(early).is_none());
            assert!(!input.ready(early));
            assert!(!input.key_down("enter", false, input.ready(early)));
            assert!(!input.key_down("x", false, input.ready(early)));
            input.press_button(true, input.ready(early));

            assert!(input.ready(deadline));
            assert!(!input.key_down("enter", true, input.ready(deadline)));
            assert!(!input.key_down("x", true, input.ready(deadline)));
            assert!(!input.key_down("held-from-page", true, input.ready(deadline)));
            assert!(!input.take_button_press(true));
            input.key_up("enter");
            assert!(input.key_down("enter", false, input.ready(deadline)));
            input.press_button(true, input.ready(deadline));
            assert!(input.take_button_press(true));

            input.press_button(true, input.ready(deadline));
            input.track(Some(2));
            assert!(input.blocks_page_key("enter", true));
            let next_deadline = input.show(deadline).unwrap();
            assert!(!input.ready(deadline));
            assert!(!input.key_down("enter", true, input.ready(next_deadline)));
            assert!(!input.take_button_press(true));

            input.track(None);
            assert!(!input.ready(next_deadline));
            assert!(input.show(next_deadline).is_none());
            input.track(Some(2));
            assert!(input.show(next_deadline).is_some());
            assert!(!input.ready(next_deadline));
        }

        /// #455: a key held while the person switches tabs and takes control
        /// again does not repeat into the new tab. The switch starts over
        /// with a new `DialogInput`.
        #[test]
        fn a_key_repeats_only_into_the_page_it_was_pressed_in() {
            let mut input = DialogInput::default();
            assert!(!input.blocks_page_key("down", false));
            assert!(!input.blocks_page_key("down", true));

            input = DialogInput::default();
            assert!(input.blocks_page_key("down", true));
            input.key_up("down");
            assert!(!input.blocks_page_key("down", false));
            assert!(!input.blocks_page_key("down", true));

            input.track(Some(1));
            input.track(None);
            assert!(input.blocks_page_key("down", true), "a dialog came between");
        }

        #[test]
        fn reading_keys_scroll_every_kind_and_horizontal_keys_edit_the_prompt() {
            for kind in [
                DialogKind::Alert,
                DialogKind::Confirm,
                DialogKind::Prompt,
                DialogKind::BeforeUnload,
            ] {
                for (key, action) in [
                    ("up", DialogKey::ScrollLine(-1)),
                    ("down", DialogKey::ScrollLine(1)),
                    ("pageup", DialogKey::ScrollPage(-1)),
                    ("pagedown", DialogKey::ScrollPage(1)),
                ] {
                    assert_eq!(dialog_key(kind, key, false, true), Some(action));
                }
            }
            for key in ["left", "right", "home", "end"] {
                assert_eq!(
                    dialog_key(DialogKind::Prompt, key, false, true),
                    Some(DialogKey::Edit)
                );
            }
        }

        #[test]
        fn dialog_origin_shows_the_host_and_excludes_opaque_or_unsafe_text() {
            let origin = dialog_origin("https://name@sub.example.co.uk:8443/path").unwrap();
            assert_eq!(origin, "https://sub.example.co.uk:8443");
            for origin in [
                "",
                "unknown",
                "data:",
                "about:blank",
                "https://exam\u{202e}ple.com",
                "https://exam\nple.com",
            ] {
                assert_eq!(dialog_origin(origin), None);
            }
        }

        #[test]
        fn watched_dialog_message_keeps_line_breaks_and_reports_truncation() {
            assert_eq!(
                dialog_message("one\r\ntwo\n\nthree\rfour\u{202e}\u{001b}"),
                ("one\ntwo\n\nthree\nfour  ".into(), false)
            );
            let long = "ä".repeat(2048);
            assert_eq!(dialog_message(&long), (long.clone(), false));
            assert_eq!(dialog_message(&format!("{long}tail")), (long, true));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use clast_browser_sdk::ErrorBody;

    /// #496: a commit the input method sends after one prompt took the place of
    /// another goes nowhere, and the next composition starts in the new one.
    #[test]
    fn an_input_method_edit_reaches_only_the_field_it_started_in() {
        let (first, prompt) = (Some(Field::Prompt(6)), Some(Field::Prompt(7)));
        let mut composition = Composition::default();
        assert!(composition.admits(first, false));
        composition.composed(first, true);
        assert!(composition.admits(first, false), "it goes on there");
        // The marks for the first go nowhere, and so does the commit, which
        // ends that composition.
        assert!(!composition.left_behind(first) && composition.left_behind(prompt));
        assert!(!composition.admits(prompt, false));
        assert!(!composition.admits(prompt, true));
        assert!(!composition.left_behind(prompt), "its end arrived");
        assert!(composition.admits(prompt, false));
        composition.composed(prompt, true);
        assert!(!composition.admits(Some(Field::Page), true));
        // A commit without a composition goes where typing goes.
        assert!(composition.admits(Some(Field::Page), true));
        composition.composed(Some(Field::Page), false);
        assert!(composition.admits(None, true));
        // After a switch the page is another one, though typing goes to a
        // page again. The next composition is that page's.
        composition.composed(Some(Field::Page), true);
        composition.switch_tab();
        assert!(!composition.admits(Some(Field::Page), false));
        assert!(!composition.admits(Some(Field::Page), true));
        assert!(composition.admits(Some(Field::Page), false));
    }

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
            (
                Error::Io(ErrorKind::ConnectionAborted.into()),
                "The connection to the browser service was lost.",
            ),
        ] {
            assert_eq!(connection_message(&error), Some(message));
            assert_eq!(ended_message(&error), message);
            assert_eq!(disconnect_message(&error), message);
        }
        let stopped = Error::Protocol(SERVICE_STOPPED.into());
        assert_eq!(disconnect_message(&stopped), "The browser service stopped.");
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
        assert_eq!(ended(ErrorCode::HostGone, "gone"), BROWSER_ENDED);
        assert_eq!(ended(ErrorCode::TabClosed, "t1"), "The watched tab closed.");
        let other = ended(ErrorCode::Engine, "no screencast");
        assert_eq!(other, "Watching stopped: no screencast");
    }
}
