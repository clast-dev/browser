//! Keys and chords for [`crate::Context::press`], written like `Enter`,
//! `Mod+A` or `Shift+ArrowLeft`. The service parses a client's chord once,
//! so every engine gets the same names.

/// The named keys a chord may end in, besides a single letter or digit.
/// Each is `(name, DOM key, DOM code, Windows key code, text)`.
const NAMED: &[(&str, &str, &str, u32, Option<&str>)] = &[
    ("Enter", "Enter", "Enter", 13, Some("\r")),
    ("Tab", "Tab", "Tab", 9, None),
    ("Backspace", "Backspace", "Backspace", 8, None),
    ("Delete", "Delete", "Delete", 46, None),
    ("Escape", "Escape", "Escape", 27, None),
    ("Space", " ", "Space", 32, Some(" ")),
    ("ArrowLeft", "ArrowLeft", "ArrowLeft", 37, None),
    ("ArrowUp", "ArrowUp", "ArrowUp", 38, None),
    ("ArrowRight", "ArrowRight", "ArrowRight", 39, None),
    ("ArrowDown", "ArrowDown", "ArrowDown", 40, None),
    ("Home", "Home", "Home", 36, None),
    ("End", "End", "End", 35, None),
    ("PageUp", "PageUp", "PageUp", 33, None),
    ("PageDown", "PageDown", "PageDown", 34, None),
];

/// Modifier bits, the same as CDP's `Input.dispatchKeyEvent` `modifiers`.
pub const ALT: u8 = 1;
pub const CONTROL: u8 = 2;
pub const META: u8 = 4;
pub const SHIFT: u8 = 8;

/// A key pressed while modifiers are held: `Modifier+…+Key`. Modifiers are
/// `Alt` (`Option`), `Control` (`Ctrl`), `Meta` (`Cmd`), `Shift`, and `Mod`:
/// ⌘ on macOS, Ctrl elsewhere, for the platform the page runs on. Names are
/// case-insensitive; a letter's case comes from `Shift`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Chord {
    written: String,
    modifiers: u8,
    platform: bool,
    pub key: Key,
}

/// The key a chord presses, as a page's key events describe it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Key {
    /// `KeyboardEvent.key`: `Enter`, `a`, `A`.
    pub key: String,
    /// `KeyboardEvent.code`: `Enter`, `KeyA`.
    pub code: String,
    /// The Windows virtual key code, which `keyCode` reports.
    pub key_code: u32,
    /// What the key inserts with no modifier but `Shift` held.
    pub text: Option<String>,
}

impl Chord {
    /// The held modifiers as [`ALT`] | [`CONTROL`] | [`META`] | [`SHIFT`],
    /// with `Mod` as [`META`] on macOS and [`CONTROL`] elsewhere.
    pub fn modifiers(&self, macos: bool) -> u8 {
        let platform = match (self.platform, macos) {
            (false, _) => 0,
            (true, true) => META,
            (true, false) => CONTROL,
        };
        self.modifiers | platform
    }
}

impl std::fmt::Display for Chord {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.written)
    }
}

impl std::str::FromStr for Chord {
    type Err = String;

    fn from_str(written: &str) -> Result<Self, String> {
        // `+` alone, or ending a chord (`Shift++`), is not a key here.
        let mut parts: Vec<&str> = written.split('+').collect();
        let last = parts.pop().filter(|k| !k.is_empty()).ok_or_else(|| {
            format!("key {written:?} names no key; write a chord like Enter or Mod+A")
        })?;
        let (mut modifiers, mut platform) = (0, false);
        for part in parts {
            let is = |names: &[&str]| names.iter().any(|n| n.eq_ignore_ascii_case(part));
            let bit = if is(&["Alt", "Option"]) {
                ALT
            } else if is(&["Control", "Ctrl"]) {
                CONTROL
            } else if is(&["Meta", "Cmd", "Command"]) {
                META
            } else if is(&["Shift"]) {
                SHIFT
            } else if is(&["Mod"]) {
                platform = true;
                continue;
            } else {
                return Err(format!(
                    "unknown modifier {part:?} in {written:?}; use Alt, Control, Meta, Shift or Mod"
                ));
            };
            modifiers |= bit;
        }
        let key = key(last, modifiers & SHIFT != 0).ok_or_else(|| {
            let names: Vec<&str> = NAMED.iter().map(|n| n.0).collect();
            format!(
                "unknown key {last:?} in {written:?}; use a letter, a digit or one of {}",
                names.join(", ")
            )
        })?;
        if modifiers & SHIFT != 0 && key.code.starts_with("Digit") {
            return Err(format!(
                "{written:?}: Shift with a digit depends on the keyboard layout; type the symbol instead"
            ));
        }
        // Copy, cut and paste would reach the person's own clipboard.
        // Shift+Delete is cut on Linux.
        let shortcut = platform || modifiers & (CONTROL | META) != 0;
        let clipboard = shortcut && ["KeyC", "KeyX", "KeyV"].contains(&key.code.as_str())
            || modifiers & SHIFT != 0 && key.code == "Delete";
        if clipboard {
            return Err(format!(
                "{written:?}: clipboard shortcuts are not sent; type the text instead"
            ));
        }
        Ok(Chord {
            written: written.to_owned(),
            modifiers,
            platform,
            key,
        })
    }
}

fn key(name: &str, shift: bool) -> Option<Key> {
    if let Some(&(_, key, code, key_code, text)) =
        NAMED.iter().find(|n| n.0.eq_ignore_ascii_case(name))
    {
        return Some(Key {
            key: key.to_owned(),
            code: code.to_owned(),
            key_code,
            text: text.map(str::to_owned),
        });
    }
    let mut chars = name.chars();
    let (Some(c), None) = (chars.next(), chars.next()) else {
        return None;
    };
    let (code, typed) = if c.is_ascii_alphabetic() {
        let upper = c.to_ascii_uppercase();
        let typed = if shift { upper } else { c.to_ascii_lowercase() };
        (format!("Key{upper}"), typed)
    } else if c.is_ascii_digit() {
        (format!("Digit{c}"), c)
    } else {
        return None;
    };
    Some(Key {
        key: typed.to_string(),
        code,
        key_code: c.to_ascii_uppercase() as u32,
        text: Some(typed.to_string()),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn chord(s: &str) -> Chord {
        s.parse().unwrap()
    }

    #[test]
    fn mod_is_meta_on_macos_and_control_elsewhere() {
        let select_all = chord("Mod+A");
        assert_eq!(select_all.modifiers(true), META);
        assert_eq!(select_all.modifiers(false), CONTROL);
        assert_eq!(select_all.key.code, "KeyA");
        assert_eq!(select_all.key.key, "a", "no Shift: lowercase");
        assert_eq!(chord("ctrl+shift+a").modifiers(true), CONTROL | SHIFT);
        assert_eq!(chord("Shift+a").key.key, "A");
    }

    #[test]
    fn named_keys_carry_their_dom_identity() {
        let enter = chord("Enter");
        assert_eq!(enter.modifiers(false), 0);
        assert_eq!((enter.key.code.as_str(), enter.key.key_code), ("Enter", 13));
        assert_eq!(enter.key.text.as_deref(), Some("\r"));
        assert_eq!(chord("delete").key.key, "Delete");
        assert_eq!(chord("Space").key.key, " ");
        assert_eq!(chord("7").key.code, "Digit7");
    }

    #[test]
    fn unknown_keys_and_modifiers_are_refused_with_the_accepted_names() {
        for bad in ["", "+", "Shift+", "Hyper+A", "F13", "é", "Enter+A"] {
            let err = bad.parse::<Chord>().unwrap_err();
            assert!(
                err.contains("Enter") || err.contains("Mod"),
                "{bad:?}: {err}"
            );
        }
    }

    #[test]
    fn clipboard_shortcuts_and_shifted_digits_are_refused() {
        for bad in ["Mod+V", "Meta+c", "Control+X", "Shift+Delete", "Shift+1"] {
            assert!(bad.parse::<Chord>().is_err(), "{bad}");
        }
        for good in ["Alt+V", "Shift+V", "V", "1"] {
            assert!(good.parse::<Chord>().is_ok(), "{good}");
        }
    }

    #[test]
    fn a_chord_prints_as_written() {
        let c = chord("Mod+Shift+ArrowLeft");
        assert_eq!(c.to_string(), "Mod+Shift+ArrowLeft");
        assert_eq!(c.modifiers(true), META | SHIFT);
    }
}
