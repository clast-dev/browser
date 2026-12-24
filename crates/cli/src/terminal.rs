//! What the CLI prints, safe for a terminal (#221). A page chooses much of
//! it, and a raw control sequence could clear the screen and with it the
//! untrusted-content marker. The macros here take the place of the standard
//! ones in the whole crate, so a new command is covered as well.

use std::fmt::Write as _;
use std::io::{ErrorKind, Write as _};
use std::sync::atomic::{AtomicBool, Ordering};

static CLOSED: AtomicBool = AtomicBool::new(false);

/// Whether the reader of the output has closed the pipe, as `head` and
/// `grep -q` do once they have what they want.
pub(crate) fn closed() -> bool {
    CLOSED.load(Ordering::Relaxed)
}

/// Writes to standard output. What a closed pipe no longer takes is dropped,
/// and the command goes on: it still ends with its own exit code.
pub(crate) fn write(text: &str) {
    if closed() {
        return;
    }
    let mut out = std::io::stdout().lock();
    match out.write_all(text.as_bytes()).and_then(|()| out.flush()) {
        Ok(()) => {}
        Err(e) if e.kind() == ErrorKind::BrokenPipe => CLOSED.store(true, Ordering::Relaxed),
        Err(e) => {
            write_error(&format!("clast-browser: writing the output failed: {e}\n"));
            std::process::exit(1);
        }
    }
}

/// Writes to standard error, whose own failure has nowhere to go.
pub(crate) fn write_error(text: &str) {
    let _ = std::io::stderr().lock().write_all(text.as_bytes());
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
