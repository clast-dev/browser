//! What the CLI prints, safe for a terminal (#221). A page chooses much of
//! it, and a raw control sequence could clear the screen and with it the
//! untrusted-content marker. The macros here take the place of the standard
//! ones in the whole crate, so a new command is covered as well.

use std::fmt::Write as _;

/// Keep the serialized values intact while escaping terminal controls that
/// JSON permits unescaped, such as the one-character CSI (U+009B).
pub(crate) fn print_json(json: &str) {
    std::println!("{}", escape_json_controls(json));
}

pub(crate) fn escape_json_controls(json: &str) -> String {
    let mut safe = String::with_capacity(json.len());
    for c in json.chars() {
        if c.is_control() {
            write!(safe, "\\u{:04x}", u32::from(c)).expect("writing to a string");
        } else {
            safe.push(c);
        }
    }
    safe
}

/// `text` with each control character but tabs and line breaks (`\n`,
/// `\r\n`) as its escape, such as `\u{1b}`.
pub(crate) fn visible(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut chars = text.chars().peekable();
    while let Some(c) = chars.next() {
        let keep = match c {
            '\t' | '\n' => true,
            '\r' => chars.peek() == Some(&'\n'),
            _ => !c.is_control(),
        };
        if keep {
            out.push(c);
        } else {
            out.extend(c.escape_default());
        }
    }
    out
}

macro_rules! print {
    ($($arg:tt)*) => {
        ::std::print!("{}", $crate::terminal::visible(&format!($($arg)*)))
    };
}

macro_rules! println {
    () => {
        ::std::println!()
    };
    ($($arg:tt)*) => {
        ::std::println!("{}", $crate::terminal::visible(&format!($($arg)*)))
    };
}

macro_rules! eprintln {
    ($($arg:tt)*) => {
        ::std::eprintln!("{}", $crate::terminal::visible(&format!($($arg)*)))
    };
}

#[cfg(test)]
mod tests {
    use super::visible;

    #[test]
    fn control_characters_show_and_tabs_and_line_breaks_stay() {
        assert_eq!(visible("a\tb\nc\r\nd é 日本"), "a\tb\nc\r\nd é 日本");
        assert_eq!(visible("\u{1b}[2J\u{1b}[H"), r"\u{1b}[2J\u{1b}[H");
        // The one-character CSI, delete, backspace, and a lone return,
        // which would overwrite its line.
        assert_eq!(
            visible("\u{9b}2J\u{7f}\u{8}real\rfake\r"),
            r"\u{9b}2J\u{7f}\u{8}real\rfake\r"
        );
    }
}
