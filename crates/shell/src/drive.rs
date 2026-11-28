//! A person's input in a watched tab's view as drive input (#10): where a
//! view point lands on the page, which keys and scrolls the view passes
//! on, and how the input method's composition reaches the page (#14).
//! Pure, so it is tested without a window.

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
}

impl Composer {
    /// The text being composed, empty when none is.
    pub(crate) fn marked(&self) -> &str {
        &self.marked
    }

    /// The input method committed `text` in place of any composition.
    pub(crate) fn commit(&mut self, text: &str) -> Option<DriveInput> {
        let composed = !std::mem::take(&mut self.marked).is_empty();
        if !text.is_empty() {
            Some(DriveInput::Text { text: text.into() })
        } else {
            composed.then(|| DriveInput::Compose {
                text: String::new(),
            })
        }
    }

    /// The input method shows `text` as the composition.
    pub(crate) fn mark(&mut self, text: &str) -> Option<DriveInput> {
        if self.marked.is_empty() && text.is_empty() {
            return None;
        }
        self.marked = text.into();
        Some(DriveInput::Compose { text: text.into() })
    }

    /// The input method keeps the composition as typed text.
    pub(crate) fn unmark(&mut self) -> Option<DriveInput> {
        let marked = std::mem::take(&mut self.marked);
        (!marked.is_empty()).then_some(DriveInput::Text { text: marked })
    }

    /// The keys left the page mid-composition: it goes, uncommitted.
    pub(crate) fn cancel(&mut self) -> Option<DriveInput> {
        let marked = std::mem::take(&mut self.marked);
        (!marked.is_empty()).then(|| DriveInput::Compose {
            text: String::new(),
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
/// click or a key takes the tab: a scroll drives a tab already driven.
#[derive(Default)]
pub(crate) struct ViewFocus {
    /// The person clicked into the frame last, so keys go to the page.
    pub(crate) keys: bool,
    /// The person drives the watched tab.
    pub(crate) driving: bool,
}

impl ViewFocus {
    /// What `event` does, or `None` when the window keeps it. A key the
    /// page does not take (a window shortcut, Escape) gives the keyboard
    /// back to the window, as a click elsewhere does. The Mac clipboard is
    /// read or written only while the person drives the tab.
    pub(crate) fn input(&mut self, event: ViewEvent) -> Option<ViewInput> {
        let input = match event {
            ViewEvent::MouseDown { at, clicks } => {
                self.keys = at.is_some();
                let [x, y] = at?;
                // A third click of a triple-click goes nowhere.
                let count = u8::try_from(clicks).ok().filter(|n| (1..=2).contains(n))?;
                DriveInput::Click { x, y, count }
            }
            ViewEvent::Scroll { at, delta, precise } => {
                let [x, y] = at.filter(|_| self.driving)?;
                let [delta_x, delta_y] = wheel_delta(delta, precise);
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
        sent.push(composer.mark("^"));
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
                Some(DriveInput::Compose { text: "^".into() }),
                text("^ä"),
            ]
        );
    }

    #[test]
    fn a_composition_ends_by_commit_unmark_or_cancel() {
        let mut composer = Composer::default();
        let cancel = Some(DriveInput::Compose {
            text: String::new(),
        });
        assert_eq!(composer.mark(""), None, "nothing to clear");
        composer.mark("にほん");
        assert_eq!(composer.commit(""), cancel, "an empty commit clears it");
        composer.mark("´");
        assert_eq!(
            composer.unmark(),
            Some(DriveInput::Text { text: "´".into() })
        );
        assert_eq!(composer.unmark(), None);
        composer.mark("^");
        assert_eq!(composer.cancel(), cancel);
        assert_eq!(composer.cancel(), None);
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
            Some(ViewInput::Drive(DriveInput::Click {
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
}
