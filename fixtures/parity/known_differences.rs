// #920: every remaining difference between an engine's snapshot and the
// parity fixtures' expectations, with the reason it stays. A difference that
// would make an agent act on the wrong element is fixed, never listed here.
//
// The test compares refs (role, name, order, the element a click reaches),
// the structural lines each fixture names, and hidden text. These cosmetic
// differences are outside what it compares, and stay:
//
// - Chromium shows accessibility-tree nodes the WebKit DOM projection has no
//   counterpart for: `LabelText`, `Legend`, `ListMarker`, `MenuListPopup`,
//   `Iframe`, an unnamed `form`, and an unnamed `group` around <details>.
//   Each engine keeps its own producer; none of these gets a ref.
// - Chromium adds `[level=N]` to headings, list items and tree items and
//   `[expanded=…]` to comboboxes, summaries and tree items; WebKit shows
//   neither. The role, name and ref match.
// - A label's text shows as a `text` line next to its control on WebKit,
//   inside a `LabelText` line on Chromium, and not at all on Chromium for a
//   label wrapping its control. The control's name is the label on both.
// - Refs count from 1 per tab on Chromium and continue a page-wide counter on
//   WebKit; the test reads refs from each snapshot, never by number.

pub struct Known {
    pub engine: &'static str,
    pub difference: &'static str,
    #[allow(dead_code)]
    pub reason: &'static str,
}

pub const KNOWN: &[Known] = &[Known {
    engine: "chromium",
    difference: r#"forms: unexpected ref for button "Locked""#,
    reason: "A disabled element keeps its ref on Chromium, so select_option and \
             click can report it as disabled; a click through it reaches the \
             element and does nothing. WebKit gives a disabled element no ref.",
}];
