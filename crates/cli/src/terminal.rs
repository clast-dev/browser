//! What the CLI prints, safe for a terminal (#221). A page chooses much of
//! it, and a raw control sequence could clear the screen and with it the
//! untrusted-content marker. The macros here take the place of the standard
//! ones in the whole crate, so a new command is covered as well.

use std::fmt::Write as _;
use std::io::{ErrorKind, Write as _};
use std::sync::atomic::{AtomicBool, Ordering};

static CLOSED: AtomicBool = AtomicBool::new(false);
static FAILED: AtomicBool = AtomicBool::new(false);

/// Whether standard output takes no more: its reader closed the pipe, as
/// `head` and `grep -q` do once they have what they want, or a write failed.
pub(crate) fn closed() -> bool {
    CLOSED.load(Ordering::Relaxed)
}

/// Whether a write failed for another reason than a reader that left.
pub(crate) fn failed() -> bool {
    FAILED.load(Ordering::Relaxed)
}

/// Writes to standard output. Once it takes no more, the rest is dropped and
/// the command goes on, to do its work and clean up. A reader that left is no
/// failure; `main` makes any other one the exit code.
pub(crate) fn write(text: &str) {
    if closed() {
        return;
    }
    match std::io::stdout().write_all(text.as_bytes()) {
        Ok(()) => {}
        Err(e) => {
            CLOSED.store(true, Ordering::Relaxed);
            if e.kind() != ErrorKind::BrokenPipe {
                FAILED.store(true, Ordering::Relaxed);
                write_error(&format!("clast-browser: writing the output failed: {e}\n"));
            }
        }
    }
}

/// Writes to standard error. A failure has nowhere to show but the exit code.
pub(crate) fn write_error(text: &str) {
    if let Err(e) = std::io::stderr().write_all(text.as_bytes())
        && e.kind() != ErrorKind::BrokenPipe
    {
        FAILED.store(true, Ordering::Relaxed);
    }
}

/// Keep the serialized values intact while escaping terminal controls that
/// JSON permits unescaped, such as the one-character CSI (U+009B).
pub(crate) fn print_json(json: &str) {
    write(&(escape_json_controls(json) + "\n"));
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
        $crate::terminal::write(&$crate::terminal::visible(&format!($($arg)*)))
    };
}

macro_rules! println {
    () => {
        $crate::terminal::write("\n")
    };
    ($($arg:tt)*) => {
        $crate::terminal::write(&($crate::terminal::visible(&format!($($arg)*)) + "\n"))
    };
}

macro_rules! eprintln {
    ($($arg:tt)*) => {
        $crate::terminal::write_error(&($crate::terminal::visible(&format!($($arg)*)) + "\n"))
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
