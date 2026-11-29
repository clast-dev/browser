//! A person's input in a watched tab's view as drive input (#10): where a
//! view point lands on the page, which keys and scrolls the view passes
//! on, and how the input method's composition reaches the page (#14).
//! Pure, so it is tested without a window.

use std::ops::Range;

use clast_browser_sdk::{DriveInput, Popup, PopupOption};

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

/// Where the page box `bounds` (CSS pixels, `[x, y, width, height]`) shows
/// in a view `view` points large drawing a `css` viewport as
/// [`page_point`] has it: `[x, y, width, height]` in view points from the
/// top left corner. `None` for a viewport without a size.
pub(crate) fn view_rect(bounds: [f64; 4], view: [f64; 2], css: [f64; 2]) -> Option<[f64; 4]> {
    if css[0] <= 0.0 || css[1] <= 0.0 {
        return None;
    }
    let scale = (view[0] / css[0]).min(view[1] / css[1]);
    let origin = [
        (view[0] - css[0] * scale) / 2.0,
        (view[1] - css[1] * scale) / 2.0,
    ];
    Some([
        origin[0] + bounds[0] * scale,
        origin[1] + bounds[1] * scale,
        bounds[2] * scale,
        bounds[3] * scale,
    ])
}

/// One row of the native menu shown for a `<select>` (#15).
#[derive(Debug, Clone, PartialEq)]
pub(crate) enum MenuRow {
    /// An `<optgroup>`'s label: a heading, never chosen.
    Group(String),
    Option {
        title: String,
        /// The option's index in the select, for [`DriveInput::Choose`].
        index: u32,
        enabled: bool,
        /// The option the select shows: checked.
        chosen: bool,
        /// Under a group heading: indented.
        grouped: bool,
    },
}

/// The menu for a select's options, as a Mac pop-up button shows one: each
/// group's label as a heading before its options, which are indented.
pub(crate) fn menu_rows(options: &[PopupOption], selected: Option<u32>) -> Vec<MenuRow> {
    let mut rows = Vec::with_capacity(options.len());
    let mut group = None;
    for option in options {
        if option.group != group {
            group.clone_from(&option.group);
            if let Some(label) = &group {
                rows.push(MenuRow::Group(label.clone()));
            }
        }
        rows.push(MenuRow::Option {
            title: option.label.clone(),
            index: option.index,
            enabled: !option.disabled,
            chosen: selected == Some(option.index),
            grouped: group.is_some(),
        });
    }
    rows
}

/// A color input's value, `#rrggbb`, for sRGB components from 0 to 1.
pub(crate) fn color_value(rgb: [f64; 3]) -> String {
    let byte = |c: f64| (c.clamp(0.0, 1.0) * 255.0).round() as u8;
    format!(
        "#{:02x}{:02x}{:02x}",
        byte(rgb[0]),
        byte(rgb[1]),
        byte(rgb[2])
    )
}

/// The sRGB components, from 0 to 1, of a color input's `#rrggbb` value.
pub(crate) fn color_components(value: &str) -> Option<[f64; 3]> {
    let hex = value.strip_prefix('#').filter(|h| h.len() == 6)?;
    let channel = |i: usize| {
        let byte = u8::from_str_radix(hex.get(i..i + 2)?, 16).ok()?;
        Some(f64::from(byte) / 255.0)
    };
    Some([channel(0)?, channel(2)?, channel(4)?])
}

/// The popup the person may pick from (#15): the one a press of the
/// current drive answered last. A new press or the drive's end closes it,
/// so a pick from a menu or panel still on screen, sent late, is dropped.
#[derive(Debug, Default)]
pub(crate) struct OpenPopup(Option<u64>);

impl OpenPopup {
    /// Before `input` goes to the page: a press closes the popup.
    pub(crate) fn sending(&mut self, input: &DriveInput) {
        if matches!(input, DriveInput::Click { .. } | DriveInput::Down { .. }) {
            self.0 = None;
        }
    }

    pub(crate) fn answered(&mut self, popup: &Popup) {
        self.0 = Some(popup.id());
    }

    /// The drive ended: handed back, or it failed.
    pub(crate) fn close(&mut self) {
        self.0 = None;
    }

    /// Whether `input` may go to the page: a pick only to the open popup.
    pub(crate) fn admits(&self, input: &DriveInput) -> bool {
        match input {
            DriveInput::Choose { popup, .. } | DriveInput::Color { popup, .. } => {
                self.0 == Some(*popup)
            }
            _ => true,
        }
    }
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

/// When the display's density reaches a driven tab (#15): only once the
/// person's next gesture is over, so that gesture lands on the layout of
/// the frame it was aimed at (a `min-resolution` layout may move its
/// target at 2x). That holds for the first density and for a later
/// change, as when the window moves to another display (#91). Later
/// gestures aim at frames at the density.
#[derive(Debug)]
pub(crate) struct DensityPlan {
    wanted: Option<f64>,
    /// The density the tab renders at now: 1 for its own.
    applied: f64,
    pressed: bool,
    /// The display changed since the last gesture ended.
    changed: bool,
}

impl Default for DensityPlan {
    fn default() -> Self {
        Self {
            wanted: None,
            applied: 1.0,
            pressed: false,
            changed: false,
        }
    }
}

impl DensityPlan {
    /// The display's pixels per point, as the view reports it.
    pub(crate) fn display(&mut self, scale: f64) {
        self.changed |= self.wanted != Some(scale);
        self.wanted = Some(scale);
    }

    /// A new connection drives: the tab has its own density again.
    pub(crate) fn new_driver(&mut self) {
        self.applied = 1.0;
        self.pressed = false;
        self.changed = true;
    }

    /// `input` reached the tab. Any input but a press ends a gesture once
    /// no button is down.
    pub(crate) fn sent(&mut self, input: &DriveInput) {
        match input {
            DriveInput::Down { .. } => self.pressed = true,
            DriveInput::Up { .. } | DriveInput::Click { .. } => self.pressed = false,
            _ => {}
        }
        if !self.pressed {
            self.changed = false;
        }
    }

    /// The scale to send now: the display's, when it differs from the
    /// tab's, no button is down and a gesture ended since the display
    /// changed. A move to a display of 1 sends 1, which restores the tab's
    /// own density. It stays due until [`DensityPlan::applied`] says the
    /// tab took it.
    pub(crate) fn due(&self) -> Option<f64> {
        let scale = self.wanted.filter(|scale| *scale != self.applied)?;
        (!self.pressed && !self.changed).then_some(scale)
    }

    /// The tab took `scale`; a refused one stays due for the next gesture.
    pub(crate) fn applied(&mut self, scale: f64) {
        self.applied = scale;
    }
}

/// The modifier keys held during a key press.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct Modifiers {
    pub(crate) command: bool,
    pub(crate) control: bool,
    pub(crate) option: bool,
    pub(crate) shift: bool,
}

/// What a key press in the view does while the page has the keys.
#[derive(Debug, Clone, PartialEq)]
pub(crate) enum ViewInput {
    /// Sent to the page as is.
    Drive(DriveInput),
    /// Copies the page's selection to the Mac clipboard; `cut` deletes it.
    Copy { cut: bool },
    /// Pastes the Mac clipboard's text into the page.
    Paste,
    /// Goes on to the window's text input, which composes dead keys and
    /// input methods and hands the text to [`Composer`].
    Compose,
}

/// The named drive key of a macOS virtual key code.
fn named_key(key_code: u16) -> Option<&'static str> {
    Some(match key_code {
        36 | 76 => "Enter",
        51 => "Backspace",
        117 => "Delete",
        48 => "Tab",
        123 => "ArrowLeft",
        124 => "ArrowRight",
        125 => "ArrowDown",
        126 => "ArrowUp",
        115 => "Home",
        119 => "End",
        116 => "PageUp",
        121 => "PageDown",
        _ => return None,
    })
}

/// What a key press in the view does, by its macOS virtual key code, the
/// text it types (`characters`, which a dead key leaves empty) and the
/// modifiers held. `None` for a key the page does not take, which the
/// window keeps: a window shortcut (⌘L, ⌘T), a Control chord, Escape or a
/// function key. While a composition runs, every key goes to the input
/// method, which may need Enter, Escape or the arrows.
fn key_input(key_code: u16, text: &str, held: Modifiers, composing: bool) -> Option<ViewInput> {
    if composing {
        return Some(ViewInput::Compose);
    }
    if held.control {
        return None;
    }
    let chord = |key: &str| {
        let mut chord = String::new();
        for (on, name) in [
            (held.command, "Mod+"),
            (held.option, "Alt+"),
            (held.shift, "Shift+"),
        ] {
            if on {
                chord.push_str(name);
            }
        }
        chord.push_str(key);
        Some(ViewInput::Drive(DriveInput::Key { key: chord }))
    };
    if let Some(key) = named_key(key_code) {
        return chord(key);
    }
    if held.command {
        // The page's editing shortcuts; every other ⌘ key is the window's.
        return match text.to_lowercase().as_str() {
            "c" => Some(ViewInput::Copy { cut: false }),
            "x" => Some(ViewInput::Copy { cut: true }),
            "v" => Some(ViewInput::Paste),
            "a" if !held.shift => chord("A"),
            "f" if !held.shift => chord("F"),
            "z" => chord("Z"),
            _ => None,
        };
    }
    // Function keys type characters in the private use range; Escape and
    // the like type control characters. A dead key types nothing yet.
    let typing = text
        .chars()
        .all(|c| !c.is_control() && !('\u{f700}'..='\u{f8ff}').contains(&c));
    typing.then_some(ViewInput::Compose)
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

/// A scroll in the view as wheel deltas in CSS pixels. AppKit's deltas are
/// positive when the content moves down, the page's when it scrolls down;
/// a mouse wheel without precise deltas counts lines.
fn wheel_delta(delta: [f64; 2], precise: bool) -> [f64; 2] {
    let unit = if precise { 1.0 } else { LINE };
    [-delta[0] * unit, -delta[1] * unit]
}

/// CSS pixels a wheel line scrolls.
const LINE: f64 = 40.0;

/// An event over the watch view, as [`ViewFocus::input`] reads it. `at` is
/// the page point under the pointer, `None` off the drawn frame.
pub(crate) enum ViewEvent<'a> {
    MouseDown {
        at: Option<[f64; 2]>,
        clicks: isize,
    },
    /// The pointer moved with the left button down. `at` is clamped to the
    /// frame: a drag that leaves the view still reaches the page.
    MouseDrag {
        at: Option<[f64; 2]>,
    },
    /// The left button came up, `at` clamped as in `MouseDrag`.
    MouseUp {
        at: Option<[f64; 2]>,
    },
    /// The pointer moved with no button down.
    MouseMove {
        at: Option<[f64; 2]>,
    },
    Scroll {
        at: Option<[f64; 2]>,
        delta: [f64; 2],
        precise: bool,
    },
    Key {
        code: u16,
        text: &'a str,
        held: Modifiers,
        /// The window's input method is composing for the page.
        composing: bool,
    },
}

/// Which of the person's input in the watch view goes to the page. Only a
/// press or a key takes the tab: a scroll or a hover drives a tab already
/// driven.
#[derive(Default)]
pub(crate) struct ViewFocus {
    /// The person clicked into the frame last, so keys go to the page.
    pub(crate) keys: bool,
    /// The person drives the watched tab.
    pub(crate) driving: bool,
    /// The click count of the press the page has, until its release.
    pressed: Option<u8>,
}

impl ViewFocus {
    pub(crate) fn new(driving: bool) -> Self {
        Self {
            driving,
            ..Self::default()
        }
    }

    /// What `event` does, or `None` when the window keeps it. A key the
    /// page does not take (a window shortcut, Escape) gives the keyboard
    /// back to the window, as a click elsewhere does. The Mac clipboard is
    /// read or written only while the person drives the tab.
    pub(crate) fn input(&mut self, event: ViewEvent) -> Option<ViewInput> {
        let input = match event {
            ViewEvent::MouseDown { at, clicks } => {
                self.keys = at.is_some();
                self.pressed = None;
                let [x, y] = at?;
                // A third click of a triple-click goes nowhere.
                let count = u8::try_from(clicks).ok().filter(|n| (1..=2).contains(n))?;
                self.pressed = Some(count);
                DriveInput::Down { x, y, count }
            }
            ViewEvent::MouseDrag { at } => {
                self.pressed?;
                let [x, y] = at?;
                DriveInput::Move {
                    x,
                    y,
                    pressed: true,
                }
            }
            ViewEvent::MouseUp { at } => {
                let count = self.pressed.take()?;
                let [x, y] = at?;
                DriveInput::Up { x, y, count }
            }
            ViewEvent::MouseMove { at } => {
                let [x, y] = at.filter(|_| self.driving && self.pressed.is_none())?;
                DriveInput::Move {
                    x,
                    y,
                    pressed: false,
                }
            }
            ViewEvent::Scroll { at, delta, precise } => {
                let [x, y] = at.filter(|_| self.driving)?;
                let [delta_x, delta_y] = wheel_delta(delta, precise);
                // The end of a scroll or of its momentum scrolls nothing.
                if delta_x == 0.0 && delta_y == 0.0 {
                    return None;
                }
                DriveInput::Wheel {
                    x,
                    y,
                    delta_x,
                    delta_y,
                }
            }
            ViewEvent::Key {
                code,
                text,
                held,
                composing,
            } => {
                if !self.keys {
                    return None;
                }
                let input = key_input(code, text, held, composing)
                    .filter(|input| self.driving || !clipboard(input));
                self.keys = input.is_some();
                return input;
            }
        };
        Some(ViewInput::Drive(input))
    }
}

fn clipboard(input: &ViewInput) -> bool {
    matches!(input, ViewInput::Copy { .. } | ViewInput::Paste)
}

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

    const NONE: Modifiers = Modifiers {
        command: false,
        control: false,
        option: false,
        shift: false,
    };
    const COMMAND: Modifiers = Modifiers {
        command: true,
        ..NONE
    };

    fn key(key: &str) -> Option<ViewInput> {
        Some(ViewInput::Drive(DriveInput::Key { key: key.into() }))
    }

    #[test]
    fn keys_drive_text_composes_and_window_shortcuts_stay_with_the_window() {
        let plain = |code, text| key_input(code, text, NONE, false);
        assert_eq!(plain(36, "\r"), key("Enter"));
        assert_eq!(plain(76, "\u{3}"), key("Enter"));
        assert_eq!(plain(51, "\u{7f}"), key("Backspace"));
        assert_eq!(plain(117, "\u{f728}"), key("Delete"));
        assert_eq!(plain(48, "\t"), key("Tab"));
        assert_eq!(plain(126, "\u{f700}"), key("ArrowUp"));
        assert_eq!(plain(115, "\u{f729}"), key("Home"));
        assert_eq!(plain(121, "\u{f72d}"), key("PageDown"));
        let compose = Some(ViewInput::Compose);
        assert_eq!(plain(0, "a"), compose, "text goes through the input method");
        assert_eq!(plain(0, "é"), compose);
        assert_eq!(plain(10, ""), compose, "a dead key types nothing yet");
        assert_eq!(plain(53, "\u{1b}"), None, "Escape");
        assert_eq!(plain(122, "\u{f704}"), None, "F1");
        let control = Modifiers {
            control: true,
            ..NONE
        };
        assert_eq!(key_input(0, "a", control, false), None);
        assert_eq!(
            key_input(37, "l", COMMAND, false),
            None,
            "⌘L is the window's"
        );
        assert_eq!(
            key_input(17, "t", COMMAND, false),
            None,
            "⌘T is the window's"
        );
    }

    #[test]
    fn command_shortcuts_map_to_the_pages_editing_commands() {
        let command = |text| key_input(0, text, COMMAND, false);
        assert_eq!(command("a"), key("Mod+A"));
        assert_eq!(command("z"), key("Mod+Z"));
        assert_eq!(command("f"), key("Mod+F"));
        let shifted = Modifiers {
            shift: true,
            ..COMMAND
        };
        assert_eq!(key_input(6, "Z", shifted, false), key("Mod+Shift+Z"));
        assert_eq!(command("c"), Some(ViewInput::Copy { cut: false }));
        assert_eq!(command("x"), Some(ViewInput::Copy { cut: true }));
        assert_eq!(command("v"), Some(ViewInput::Paste));
        assert_eq!(
            key_input(123, "\u{f702}", COMMAND, false),
            key("Mod+ArrowLeft")
        );
        let option = Modifiers {
            option: true,
            ..NONE
        };
        assert_eq!(key_input(51, "\u{7f}", option, false), key("Alt+Backspace"));
        let shift = Modifiers {
            shift: true,
            ..NONE
        };
        assert_eq!(key_input(48, "\u{19}", shift, false), key("Shift+Tab"));
        // Option with a letter types a character (⌥L is @ on a German Mac).
        assert_eq!(key_input(37, "@", option, false), Some(ViewInput::Compose));
    }

    #[test]
    fn a_running_composition_takes_every_key() {
        for (code, held) in [(36, NONE), (53, NONE), (123, NONE), (0, COMMAND)] {
            assert_eq!(key_input(code, "", held, true), Some(ViewInput::Compose));
        }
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
    fn the_clipboard_is_used_only_while_the_person_drives() {
        let mut focus = ViewFocus::default();
        focus.input(ViewEvent::MouseDown {
            at: Some([1.0, 1.0]),
            clicks: 1,
        });
        let command = |text| ViewEvent::Key {
            code: 0,
            text,
            held: COMMAND,
            composing: false,
        };
        // Clicked, but the drive was refused: the page has no clipboard.
        assert_eq!(focus.input(command("v")), None);
        assert!(!focus.keys, "the window keeps ⌘V");
        focus.keys = true;
        assert_eq!(focus.input(command("c")), None);
        focus.keys = true;
        focus.driving = true;
        assert_eq!(focus.input(command("v")), Some(ViewInput::Paste));
        assert_eq!(
            focus.input(command("x")),
            Some(ViewInput::Copy { cut: true })
        );
    }

    #[test]
    fn a_click_takes_the_tab_and_a_scroll_only_drives_a_driven_one() {
        let mut focus = ViewFocus::default();
        let scroll = |at| ViewEvent::Scroll {
            at,
            delta: [0.0, -10.0],
            precise: true,
        };
        assert_eq!(focus.input(scroll(Some([5.0, 6.0]))), None, "only watching");
        let click = |at, clicks| ViewEvent::MouseDown { at, clicks };
        assert_eq!(
            focus.input(click(Some([5.0, 6.0]), 1)),
            Some(ViewInput::Drive(DriveInput::Down {
                x: 5.0,
                y: 6.0,
                count: 1
            }))
        );
        assert!(focus.keys);
        focus.driving = true;
        let wheel = DriveInput::Wheel {
            x: 5.0,
            y: 6.0,
            delta_x: -0.0,
            delta_y: 10.0,
        };
        assert_eq!(
            focus.input(scroll(Some([5.0, 6.0]))),
            Some(ViewInput::Drive(wheel))
        );
        assert_eq!(focus.input(scroll(None)), None, "off the frame");
        assert_eq!(focus.input(click(Some([5.0, 6.0]), 3)), None);
        assert_eq!(focus.input(click(None, 1)), None);
        assert!(!focus.keys, "a click elsewhere keeps the keys");
    }

    #[test]
    fn keys_go_to_the_page_until_the_window_takes_them_back() {
        let mut focus = ViewFocus::default();
        let key = |code, text| ViewEvent::Key {
            code,
            text,
            held: NONE,
            composing: false,
        };
        assert_eq!(focus.input(key(0, "a")), None, "no click in the frame yet");
        focus.input(ViewEvent::MouseDown {
            at: Some([1.0, 1.0]),
            clicks: 1,
        });
        assert_eq!(focus.input(key(0, "a")), Some(ViewInput::Compose));
        // A shortcut (⌘L to the address field, say) is the window's, and
        // so is the typing after it.
        let shortcut = ViewEvent::Key {
            code: 37,
            text: "l",
            held: COMMAND,
            composing: false,
        };
        assert_eq!(focus.input(shortcut), None);
        assert_eq!(focus.input(key(0, "a")), None);
    }

    #[test]
    fn a_scroll_down_is_a_positive_wheel_delta() {
        assert_eq!(wheel_delta([0.0, -12.5], true), [-0.0, 12.5]);
        assert_eq!(wheel_delta([1.0, 2.0], false), [-40.0, -80.0]);
    }

    fn drive(input: DriveInput) -> Option<ViewInput> {
        Some(ViewInput::Drive(input))
    }

    #[test]
    fn a_press_drag_and_release_is_one_gesture_and_a_release_needs_its_press() {
        let mut focus = ViewFocus::default();
        let at = |x, y| Some([x, y]);
        assert_eq!(focus.input(ViewEvent::MouseUp { at: at(1.0, 1.0) }), None);
        assert_eq!(focus.input(ViewEvent::MouseDrag { at: at(1.0, 1.0) }), None);
        let down = ViewEvent::MouseDown {
            at: at(5.0, 6.0),
            clicks: 2,
        };
        assert_eq!(
            focus.input(down),
            drive(DriveInput::Down {
                x: 5.0,
                y: 6.0,
                count: 2
            })
        );
        assert_eq!(
            focus.input(ViewEvent::MouseDrag { at: at(7.0, 8.0) }),
            drive(DriveInput::Move {
                x: 7.0,
                y: 8.0,
                pressed: true
            })
        );
        // The release carries the press's click count, so the page sees the
        // double-click's second click.
        assert_eq!(
            focus.input(ViewEvent::MouseUp { at: at(9.0, 9.0) }),
            drive(DriveInput::Up {
                x: 9.0,
                y: 9.0,
                count: 2
            })
        );
        assert_eq!(focus.input(ViewEvent::MouseUp { at: at(9.0, 9.0) }), None);
        // A press that goes nowhere (a triple-click, off the frame) leaves
        // nothing to drag or release.
        for press in [
            ViewEvent::MouseDown {
                at: at(1.0, 1.0),
                clicks: 3,
            },
            ViewEvent::MouseDown {
                at: None,
                clicks: 1,
            },
        ] {
            assert_eq!(focus.input(press), None);
            assert_eq!(focus.input(ViewEvent::MouseDrag { at: at(2.0, 2.0) }), None);
            assert_eq!(focus.input(ViewEvent::MouseUp { at: at(2.0, 2.0) }), None);
        }
    }

    #[test]
    fn a_hover_drives_only_a_driven_tab_and_never_during_a_press() {
        let mut focus = ViewFocus::default();
        let hover = |at| ViewEvent::MouseMove { at };
        assert_eq!(focus.input(hover(Some([1.0, 2.0]))), None, "only watching");
        focus.driving = true;
        assert_eq!(
            focus.input(hover(Some([1.0, 2.0]))),
            drive(DriveInput::Move {
                x: 1.0,
                y: 2.0,
                pressed: false
            })
        );
        assert_eq!(focus.input(hover(None)), None, "off the frame");
        focus.input(ViewEvent::MouseDown {
            at: Some([1.0, 2.0]),
            clicks: 1,
        });
        assert_eq!(focus.input(hover(Some([3.0, 4.0]))), None, "button down");
    }

    #[test]
    fn a_drag_outside_the_view_stays_on_the_pages_edge() {
        // An 800x600 viewport in a 400x400 view: bars of 50 above and below.
        let (view, css) = ([400.0, 400.0], [800.0, 600.0]);
        assert_eq!(
            page_point_clamped([200.0, 200.0], view, css),
            Some([400.0, 300.0])
        );
        assert_eq!(
            page_point_clamped([-50.0, 20.0], view, css),
            Some([0.0, 0.0])
        );
        let far = page_point_clamped([900.0, 900.0], view, css).unwrap();
        assert!(far[0] < 800.0 && far[0] > 799.0, "{far:?}");
        assert!(far[1] < 600.0 && far[1] > 599.0, "{far:?}");
        // Inside, it is `page_point`'s.
        assert_eq!(
            page_point_clamped([60.0, 80.0], view, css),
            page_point([60.0, 80.0], view, css)
        );
        assert_eq!(page_point_clamped([1.0, 1.0], view, [0.0, 0.0]), None);
    }

    #[test]
    fn queued_moves_and_wheels_fold_into_one_and_other_inputs_keep_their_order() {
        let moved = |x, pressed| DriveInput::Move { x, y: 0.0, pressed };
        let wheel = |y, dy| DriveInput::Wheel {
            x: 1.0,
            y,
            delta_x: 0.0,
            delta_y: dy,
        };
        let mut last = moved(1.0, true);
        assert_eq!(merge(&mut last, moved(2.0, true)), None);
        assert_eq!(merge(&mut last, moved(3.0, true)), None);
        assert_eq!(last, moved(3.0, true), "the newest position stands");
        // A hover is not a drag segment.
        assert_eq!(merge(&mut last, moved(4.0, false)), Some(moved(4.0, false)));
        let up = DriveInput::Up {
            x: 3.0,
            y: 0.0,
            count: 1,
        };
        assert_eq!(merge(&mut last, up.clone()), Some(up.clone()));
        let mut last = up;
        assert_eq!(merge(&mut last, moved(5.0, true)), Some(moved(5.0, true)));

        let mut last = wheel(10.0, 4.0);
        assert_eq!(merge(&mut last, wheel(10.0, 6.0)), None);
        assert_eq!(merge(&mut last, wheel(10.0, 1.0)), None);
        assert_eq!(last, wheel(10.0, 11.0), "the deltas add at one point");
        // Another scroll region, or the other way, is its own scroll.
        assert_eq!(merge(&mut last, wheel(300.0, 2.0)), Some(wheel(300.0, 2.0)));
        assert_eq!(merge(&mut last, wheel(10.0, -2.0)), Some(wheel(10.0, -2.0)));
        assert_eq!(last, wheel(10.0, 11.0), "refused ones leave it alone");
        let key = DriveInput::Key { key: "Tab".into() };
        assert_eq!(merge(&mut last, key.clone()), Some(key));
    }

    #[test]
    fn momentum_scrolling_arrives_as_precise_deltas_and_its_end_scrolls_nothing() {
        let mut focus = ViewFocus::new(true);
        let scroll = |dy| ViewEvent::Scroll {
            at: Some([5.0, 6.0]),
            delta: [0.0, dy],
            precise: true,
        };
        // A trackpad fling: the fingers' deltas, then the momentum phase's
        // shrinking ones, in the page's direction; the phase end is 0.
        let sent: Vec<_> = [-30.0, -12.0, -3.0, -0.5, 0.0]
            .into_iter()
            .map(|dy| focus.input(scroll(dy)))
            .collect();
        let wheel = |delta_y| {
            drive(DriveInput::Wheel {
                x: 5.0,
                y: 6.0,
                delta_x: -0.0,
                delta_y,
            })
        };
        assert_eq!(
            sent,
            [wheel(30.0), wheel(12.0), wheel(3.0), wheel(0.5), None]
        );
    }

    #[test]
    fn css_cursors_map_to_the_shells_and_unknown_ones_to_the_arrow() {
        for (css, cursor) in [
            ("pointer", PageCursor::Hand),
            ("text", PageCursor::Text),
            ("default", PageCursor::Arrow),
            ("auto", PageCursor::Arrow),
            ("crosshair", PageCursor::Crosshair),
            ("grab", PageCursor::OpenHand),
            ("grabbing", PageCursor::ClosedHand),
            ("not-allowed", PageCursor::NotAllowed),
            ("col-resize", PageCursor::ResizeHorizontal),
            ("ns-resize", PageCursor::ResizeVertical),
            ("nwse-resize", PageCursor::ResizeDiagonalDown),
            ("copy", PageCursor::Copy),
            ("zoom-in", PageCursor::Arrow),
            ("", PageCursor::Arrow),
        ] {
            assert_eq!(PageCursor::from_css(css), cursor, "{css}");
        }
    }

    #[test]
    fn the_density_reaches_the_tab_only_after_the_first_gesture() {
        let down = DriveInput::Down {
            x: 1.0,
            y: 1.0,
            count: 1,
        };
        let up = DriveInput::Up {
            x: 1.0,
            y: 1.0,
            count: 1,
        };
        let mut plan = DensityPlan::default();
        assert_eq!(plan.due(), None, "the display's density is not known");
        plan.display(2.0);
        plan.new_driver();
        // The first press lands on the layout of the 1x frame it aimed at.
        plan.sent(&down);
        assert_eq!(plan.due(), None, "a button is down");
        plan.sent(&DriveInput::Move {
            x: 2.0,
            y: 2.0,
            pressed: true,
        });
        assert_eq!(plan.due(), None);
        plan.sent(&up);
        assert_eq!(plan.due(), Some(2.0));
        plan.applied(2.0);
        assert_eq!(plan.due(), None, "once");
        // A click is a whole gesture; a new driver starts over.
        plan.new_driver();
        plan.sent(&DriveInput::Click {
            x: 1.0,
            y: 1.0,
            count: 1,
        });
        assert_eq!(plan.due(), Some(2.0));
        plan.applied(2.0);
        // A display of 1 never needs one...
        let mut plain = DensityPlan::default();
        plain.display(1.0);
        assert_eq!(plain.due(), None);
        // ...unless the window moved there from a denser one: the tab
        // keeps its override until a scale of 1 restores it, after the next
        // gesture as for the first density (#91).
        plan.display(1.0);
        assert_eq!(plan.due(), None, "the next press aims at the 2x frame");
        plan.sent(&down);
        assert_eq!(plan.due(), None, "a button is down");
        plan.sent(&up);
        assert_eq!(plan.due(), Some(1.0));
        plan.applied(1.0);
        assert_eq!(plan.due(), None, "once");
        plan.display(2.0);
        assert_eq!(plan.due(), None);
        plan.sent(&DriveInput::Click {
            x: 1.0,
            y: 1.0,
            count: 1,
        });
        assert_eq!(plan.due(), Some(2.0));
        plan.applied(2.0);
        plan.display(2.0);
        assert_eq!(plan.due(), None, "the same density again");
    }

    #[test]
    fn a_density_the_tab_refused_stays_due_for_the_next_gesture() {
        let click = DriveInput::Click {
            x: 1.0,
            y: 1.0,
            count: 1,
        };
        let mut plan = DensityPlan::default();
        plan.display(2.0);
        plan.new_driver();
        plan.sent(&click);
        // The first gesture opened an alert: the scale was refused, and
        // nothing says it was applied.
        assert_eq!(plan.due(), Some(2.0));
        assert_eq!(plan.due(), Some(2.0), "still due until the tab took it");
        plan.sent(&click);
        assert_eq!(plan.due(), Some(2.0), "the next gesture asks again");
        plan.applied(2.0);
        assert_eq!(plan.due(), None);
    }

    #[test]
    fn a_selects_options_map_to_menu_rows_with_group_headings() {
        let option = |index, label: &str, disabled: bool, group: Option<&str>| PopupOption {
            index,
            label: label.into(),
            value: label.to_lowercase(),
            disabled,
            group: group.map(Into::into),
        };
        // The select's option 1 is hidden: the rows keep the select's
        // indices.
        let options = [
            option(0, "Pick one", false, None),
            option(2, "Lemon", false, Some("Citrus")),
            option(3, "Lime", true, Some("Citrus")),
            option(4, "Quince", true, Some("Gone")),
            option(5, "Other", false, None),
        ];
        let row = |title: &str, index, enabled, chosen, grouped| MenuRow::Option {
            title: title.into(),
            index,
            enabled,
            chosen,
            grouped,
        };
        assert_eq!(
            menu_rows(&options, Some(2)),
            [
                row("Pick one", 0, true, false, false),
                MenuRow::Group("Citrus".into()),
                row("Lemon", 2, true, true, true),
                row("Lime", 3, false, false, true),
                MenuRow::Group("Gone".into()),
                row("Quince", 4, false, false, true),
                row("Other", 5, true, false, false),
            ]
        );
        assert_eq!(menu_rows(&[], None), []);
        let none_chosen = menu_rows(&options[..1], None);
        assert_eq!(none_chosen, [row("Pick one", 0, true, false, false)]);
    }

    #[test]
    fn a_pick_reaches_only_the_popup_the_last_press_opened_in_this_drive() {
        let color = |id| Popup::Color {
            id,
            bounds: clast_browser_sdk::Bounds {
                x: 0.0,
                y: 0.0,
                width: 1.0,
                height: 1.0,
            },
            value: "#000000".into(),
        };
        let pick = |popup| DriveInput::Color {
            popup,
            value: "#ffffff".into(),
        };
        let choose = |popup| DriveInput::Choose { popup, index: 0 };
        let mut open = OpenPopup::default();
        assert!(!open.admits(&pick(1)), "no popup open");
        let at = |x| DriveInput::Down {
            x,
            y: 0.0,
            count: 1,
        };
        open.sending(&at(1.0));
        open.answered(&color(1));
        assert!(open.admits(&pick(1)) && !open.admits(&pick(2)));
        assert!(open.admits(&choose(1)));
        // The release, a key and text leave it open.
        open.sending(&DriveInput::Up {
            x: 1.0,
            y: 0.0,
            count: 1,
        });
        open.sending(&DriveInput::Text { text: "a".into() });
        assert!(open.admits(&pick(1)));
        assert!(open.admits(&at(2.0)), "other input always goes");
        // The next press closes it, as a hand back does.
        open.sending(&at(2.0));
        assert!(!open.admits(&pick(1)));
        open.answered(&color(3));
        open.close();
        assert!(!open.admits(&pick(3)));
    }

    #[test]
    fn a_page_box_maps_back_to_the_view_point_it_is_drawn_at() {
        // An 800×600 viewport drawn at half size in a 400×400 view, with
        // bars above and below.
        let (view, css) = ([400.0, 400.0], [800.0, 600.0]);
        let rect = view_rect([20.0, 100.0, 200.0, 30.0], view, css).unwrap();
        assert_eq!(rect, [10.0, 100.0, 100.0, 15.0]);
        // Its top left corner is the page point it came from.
        assert_eq!(page_point([10.0, 100.0], view, css), Some([20.0, 100.0]));
        assert_eq!(view_rect([0.0; 4], view, [0.0, 600.0]), None);
    }

    #[test]
    fn a_color_inputs_value_round_trips_through_components() {
        assert_eq!(color_value([0.0, 1.0, 0.2]), "#00ff33");
        assert_eq!(color_value([-1.0, 2.0, 0.5]), "#00ff80", "clamped");
        let parsed = color_components("#336699").unwrap();
        assert_eq!(color_value(parsed), "#336699");
        assert_eq!(
            color_components("#ABCDEF").map(color_value).as_deref(),
            Some("#abcdef")
        );
        for bad in ["", "336699", "#fff", "#12345g", "#1234567"] {
            assert_eq!(color_components(bad), None, "{bad}");
        }
    }
}
