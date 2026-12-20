//! What the Linux window's own menu and color picker do with keys and the
//! pointer, and where they open (#488). Pure, so it is tested without a
//! window.

use clast_browser_sdk::{DriveInput, PopupOption};

use crate::drive::{MenuRow, color_components, color_value, menu_rows};
use crate::watched_input::dialogs::visible_char;

/// The space kept between a panel and the edge of the page area.
const MARGIN: f64 = 4.;
/// A page can make a label of any length; more than this is never readable.
const MAX_LABEL_CHARS: usize = 200;

/// Whether `input` may go to the page while a popup is open there. Keys,
/// text, moves and scrolls queued before the window showed the popup were
/// not meant for the page: a key could even open the popup anew.
pub(crate) fn passes_open_popup(input: &DriveInput) -> bool {
    matches!(
        input,
        DriveInput::Down { .. }
            | DriveInput::Up { .. }
            | DriveInput::RightClick { .. }
            | DriveInput::Choose { .. }
            | DriveInput::Color { .. }
    )
}

/// Where a panel of `content` size opens for the control at `anchor` in a
/// page area of `area`: `[x, y, width, height]`. Below the control, else
/// above it. Where it fits on neither side it takes the larger one, unless
/// that leaves less than `min_height`: then it covers the control.
pub(crate) fn place(
    anchor: [f64; 4],
    content: [f64; 2],
    min_height: f64,
    area: [f64; 2],
) -> [f64; 4] {
    // Not `clamp`: a compositor may make the window smaller than its minimum.
    let within = |at: f64, end: f64| at.min(end - MARGIN).max(MARGIN);
    let width = content[0].min(area[0] - 2. * MARGIN).max(0.);
    let x = within(anchor[0], area[0] - width);
    let top = within(anchor[1], area[1]);
    let bottom = within(anchor[1] + anchor[3], area[1]);
    let (above, below) = (top - MARGIN, area[1] - MARGIN - bottom);
    let height = content[1].min(area[1] - 2. * MARGIN).max(0.);
    let side = above.max(below);
    let (y, height) = if height <= below {
        (bottom, height)
    } else if height <= above {
        (top - height, height)
    } else if side < min_height {
        (within(bottom, area[1] - height), height)
    } else if below >= above {
        (bottom, below)
    } else {
        (MARGIN, above)
    };
    [x, y, width, height]
}

/// A `<select>`'s menu: its rows and the one the keyboard or pointer is on.
pub(crate) struct Menu {
    pub(crate) rows: Vec<MenuRow>,
    pub(crate) active: Option<usize>,
}

impl Menu {
    pub(crate) fn new(options: &[PopupOption], selected: Option<u32>) -> Self {
        let mut rows = menu_rows(options, selected);
        for row in &mut rows {
            let (MenuRow::Group(text) | MenuRow::Option { title: text, .. }) = row;
            *text = text
                .chars()
                .take(MAX_LABEL_CHARS)
                .map(visible_char)
                .collect();
        }
        let active = rows
            .iter()
            .position(|row| matches!(row, MenuRow::Option { chosen: true, .. }));
        Self { rows, active }
    }

    /// The option a person picks with `row`; none for a heading or a
    /// disabled option.
    pub(crate) fn option(&self, row: usize) -> Option<u32> {
        match self.rows.get(row)? {
            MenuRow::Option {
                index,
                enabled: true,
                ..
            } => Some(*index),
            _ => None,
        }
    }

    /// Moves to another option for `key`, `page` options at once for the
    /// page keys. False for any other key.
    pub(crate) fn step(&mut self, key: &str, page: usize) -> bool {
        let options: Vec<usize> = (0..self.rows.len())
            .filter(|row| self.option(*row).is_some())
            .collect();
        // The active row may be one nobody can pick, a disabled placeholder.
        let before = options.partition_point(|row| Some(*row) < self.active);
        let on_option = options.get(before).copied() == self.active && self.active.is_some();
        let down = |count: usize| before + count - usize::from(!on_option);
        let to = match key {
            "down" => down(1),
            "pagedown" => down(page.max(1)),
            "up" => before.saturating_sub(1),
            "pageup" => before.saturating_sub(page.max(1)),
            "home" => 0,
            "end" => usize::MAX,
            _ => return false,
        };
        if let Some(last) = options.len().checked_sub(1) {
            self.active = Some(options[to.min(last)]);
        }
        true
    }
}

/// A color input's picker: hue, saturation and value from 0 to 1, and the
/// digits of its `#rrggbb` field.
pub(crate) struct ColorPicker {
    pub(crate) hsv: [f64; 3],
    pub(crate) digits: String,
    /// The person edits the field: until then a digit replaces it whole.
    editing: bool,
}

impl ColorPicker {
    pub(crate) fn new(value: &str) -> Self {
        let mut picker = Self {
            hsv: [0.; 3],
            digits: String::new(),
            editing: false,
        };
        picker.paste(value);
        picker
    }

    pub(crate) fn value(&self) -> Option<String> {
        let value = format!("#{}", self.digits);
        color_components(&value).map(|_| value)
    }

    pub(crate) fn set_hue(&mut self, hue: f64) {
        self.hsv[0] = hue;
        self.show_hsv();
    }

    pub(crate) fn set_shade(&mut self, saturation: f64, value: f64) {
        self.hsv = [self.hsv[0], saturation, value];
        self.show_hsv();
    }

    fn show_hsv(&mut self) {
        self.digits = color_value(hsv_to_rgb(self.hsv))[1..].to_owned();
        self.editing = false;
    }

    pub(crate) fn type_text(&mut self, text: &str) {
        for digit in text.chars().filter(char::is_ascii_hexdigit) {
            if !std::mem::replace(&mut self.editing, true) {
                self.digits.clear();
            }
            if self.digits.len() < 6 {
                self.digits.push(digit.to_ascii_lowercase());
            }
        }
        self.read_digits();
    }

    pub(crate) fn backspace(&mut self) {
        self.editing = true;
        self.digits.pop();
    }

    /// Takes a whole color, with or without its `#`, and nothing else.
    pub(crate) fn paste(&mut self, text: &str) {
        let text = text.trim();
        let value = format!("#{}", text.strip_prefix('#').unwrap_or(text)).to_ascii_lowercase();
        if color_components(&value).is_some() {
            self.digits = value[1..].to_owned();
            self.editing = false;
            self.read_digits();
        }
    }

    fn read_digits(&mut self) {
        if let Some(rgb) = color_components(&format!("#{}", self.digits)) {
            self.hsv = rgb_to_hsv(rgb, self.hsv[0]);
        }
    }
}

fn hsv_to_rgb([hue, saturation, value]: [f64; 3]) -> [f64; 3] {
    [5., 3., 1.].map(|offset| {
        let k = (offset + hue * 6.) % 6.;
        value * (1. - saturation * k.min(4. - k).clamp(0., 1.))
    })
}

/// A gray has no hue of its own: it keeps `hue`.
fn rgb_to_hsv([red, green, blue]: [f64; 3], hue: f64) -> [f64; 3] {
    let max = red.max(green).max(blue);
    let range = max - red.min(green).min(blue);
    if range == 0. {
        return [hue, 0., max];
    }
    let sixth = if max == red {
        ((green - blue) / range).rem_euclid(6.)
    } else if max == green {
        (blue - red) / range + 2.
    } else {
        (red - green) / range + 4.
    };
    [sixth / 6., range / max, max]
}

#[cfg(test)]
mod tests {
    use super::*;

    const AREA: [f64; 2] = [420., 218.];

    #[test]
    fn a_panel_opens_on_the_side_of_its_control_with_room() {
        let content = [120., 80.];
        let at = |anchor| place(anchor, content, 72., AREA);
        assert_eq!(at([20., 40., 100., 20.]), [20., 60., 120., 80.]);
        assert_eq!(at([20., 180., 100., 20.]), [20., 100., 120., 80.], "above");
        assert_eq!(at([390., 40., 100., 20.])[0], 296., "kept in the window");
        assert_eq!(at([-50., 40., 100., 20.])[0], 4.);
        // Scrolled half out of the page area, at either end.
        assert_eq!(at([20., -10., 100., 20.])[1], 10.);
        assert_eq!(at([20., 210., 100., 20.]), [20., 130., 120., 80.]);
    }

    #[test]
    fn a_panel_too_tall_for_both_sides_stays_inside_the_page_area() {
        let long = |anchor| place(anchor, [120., 2000.], 72., AREA);
        assert_eq!(long([20., 40., 100., 20.]), [20., 60., 120., 154.]);
        assert_eq!(long([20., 150., 100., 20.]), [20., 4., 120., 146.]);
        // The control fills the page area: the panel covers it.
        assert_eq!(long([0., 0., 420., 218.]), [4., 4., 120., 210.]);
        // The color picker cannot shrink.
        let fixed = place([20., 100., 100., 20.], [200., 170.], 170., AREA);
        assert_eq!(fixed, [20., 44., 200., 170.]);
        // A compositor can make the window smaller than any panel.
        let tiny = place([0., 0., 10., 10.], [120., 80.], 72., [6., 5.]);
        assert_eq!(tiny[2..], [0., 0.]);
    }

    fn option(index: u32, label: &str, disabled: bool, group: Option<&str>) -> PopupOption {
        PopupOption {
            index,
            label: label.into(),
            value: index.to_string(),
            disabled,
            group: group.map(str::to_owned),
        }
    }

    #[test]
    fn menu_keys_stop_only_on_options_a_person_can_pick() {
        // Rows: 0 disabled placeholder, 1 One, 2 heading, 3 Two, 4 disabled, 5 Four.
        let options = [
            option(0, "Choose…", true, None),
            option(1, "One", false, None),
            option(2, "Two", false, Some("More")),
            option(3, "Three", true, Some("More")),
            option(4, "Four", false, Some("More")),
        ];
        let mut menu = Menu::new(&options, Some(0));
        assert_eq!((menu.active, menu.option(0)), (Some(0), None));
        let mut step = |key| {
            assert!(menu.step(key, 2));
            menu.active.and_then(|row| menu.option(row))
        };
        assert_eq!(step("down"), Some(1));
        assert_eq!(step("down"), Some(2), "past the heading");
        assert_eq!(step("down"), Some(4), "past the disabled option");
        assert_eq!(step("down"), Some(4), "the last one");
        assert_eq!(step("pageup"), Some(1));
        assert_eq!(step("up"), Some(1), "the first one");
        assert_eq!(step("pagedown"), Some(4));
        assert_eq!(step("home"), Some(1));
        assert_eq!(step("end"), Some(4));
        assert!(!menu.step("x", 2));

        let mut unset = Menu::new(&options, None);
        unset.step("down", 2);
        assert_eq!(unset.active, Some(1));
        let mut none = Menu::new(&options[..1], None);
        assert!(none.step("end", 2));
        assert_eq!(none.active, None);
    }

    #[test]
    fn menu_labels_cannot_rearrange_the_window() {
        let options = [
            option(0, "a\u{202e}b\nc", false, Some("d\u{2066}e\nf")),
            option(1, &"ä".repeat(10_000), false, None),
        ];
        let menu = Menu::new(&options, None);
        assert_eq!(menu.rows[0], MenuRow::Group("d e f".into()));
        assert!(matches!(&menu.rows[1], MenuRow::Option { title, .. } if title == "a b c"));
        assert!(
            matches!(&menu.rows[2], MenuRow::Option { title, .. } if title.chars().count() == 200)
        );
    }

    #[test]
    fn an_open_popup_holds_back_everything_but_presses_and_its_pick() {
        let at = |x| DriveInput::Down { x, y: 0., count: 1 };
        let key = DriveInput::Key {
            key: "ArrowDown".into(),
        };
        let pressed = DriveInput::Move {
            x: 1.,
            y: 1.,
            pressed: true,
        };
        let up = DriveInput::Up {
            x: 1.,
            y: 1.,
            count: 1,
        };
        assert!(!passes_open_popup(&key) && !passes_open_popup(&pressed));
        assert!(!passes_open_popup(&DriveInput::Text { text: "a".into() }));
        assert!(passes_open_popup(&up), "the press it opened on ends");
        assert!(passes_open_popup(&at(1.)), "a press elsewhere closes it");
        assert!(passes_open_popup(&DriveInput::Choose {
            popup: 1,
            index: 0
        }));
    }

    #[test]
    fn a_color_can_be_typed_pasted_and_picked() {
        let mut picker = ColorPicker::new("#336699");
        assert_eq!(picker.value().as_deref(), Some("#336699"));
        picker.type_text("F");
        assert_eq!((picker.digits.as_str(), picker.value()), ("f", None));
        picker.type_text("f80zz009");
        assert_eq!(picker.value().as_deref(), Some("#ff8000"));
        picker.backspace();
        picker.type_text("1");
        assert_eq!(picker.value().as_deref(), Some("#ff8001"));
        picker.paste(" #00FF00\n");
        assert_eq!(picker.value().as_deref(), Some("#00ff00"));
        picker.paste("green");
        assert_eq!(picker.value().as_deref(), Some("#00ff00"));

        picker.set_hue(2. / 3.);
        assert_eq!(picker.value().as_deref(), Some("#0000ff"));
        picker.set_shade(0., 1.);
        assert_eq!(picker.value().as_deref(), Some("#ffffff"));
        picker.set_shade(1., 1.);
        assert_eq!(picker.value().as_deref(), Some("#0000ff"), "hue kept");
    }

    #[test]
    fn a_color_survives_the_way_through_hue_and_shade() {
        for value in [
            "#000000", "#ffffff", "#336699", "#ff8001", "#7f00ff", "#01fe7c",
        ] {
            let rgb = color_components(value).unwrap();
            assert_eq!(color_value(hsv_to_rgb(rgb_to_hsv(rgb, 0.))), value);
        }
    }
}
