//! A [`Chord`] as CDP `Input.dispatchKeyEvent` calls. On macOS, Chromium
//! runs editing shortcuts (select all, delete, caret moves) through Cocoa,
//! which synthesized events never reach, so those events name the editing
//! command themselves.

use clast_browser_engine::{ALT, CONTROL, Chord, HeldKey, META, SHIFT};
use serde_json::{Value, json};

/// Modifier keys in the order they go down: `(bit, key, code, key code)`.
const MODIFIERS: &[(u8, &str, &str, u32)] = &[
    (ALT, "Alt", "AltLeft", 18),
    (CONTROL, "Control", "ControlLeft", 17),
    (META, "Meta", "MetaLeft", 91),
    (SHIFT, "Shift", "ShiftLeft", 16),
];

/// The keys of the signs on a US keyboard: what each types without and with
/// Shift, its DOM code and its Windows key code.
const SIGNS: &[(&str, &str, u32)] = &[
    ("0)", "Digit0", 48),
    ("1!", "Digit1", 49),
    ("2@", "Digit2", 50),
    ("3#", "Digit3", 51),
    ("4$", "Digit4", 52),
    ("5%", "Digit5", 53),
    ("6^", "Digit6", 54),
    ("7&", "Digit7", 55),
    ("8*", "Digit8", 56),
    ("9(", "Digit9", 57),
    (";:", "Semicolon", 186),
    ("=+", "Equal", 187),
    (",<", "Comma", 188),
    ("-_", "Minus", 189),
    (".>", "Period", 190),
    ("/?", "Slash", 191),
    ("`~", "Backquote", 192),
    ("[{", "BracketLeft", 219),
    ("\\|", "Backslash", 220),
    ("]}", "BracketRight", 221),
    ("'\"", "Quote", 222),
];

/// macOS editing commands by modifiers and code, after Chromium's own
/// key bindings. Typing keys (Enter, Tab) are left out: their text does it.
const MAC_COMMANDS: &[(u8, &str, &str)] = &[
    (0, "Backspace", "deleteBackward"),
    (0, "Delete", "deleteForward"),
    (0, "ArrowLeft", "moveLeft"),
    (0, "ArrowRight", "moveRight"),
    (0, "ArrowUp", "moveUp"),
    (0, "ArrowDown", "moveDown"),
    (0, "Home", "scrollToBeginningOfDocument"),
    (0, "End", "scrollToEndOfDocument"),
    (0, "PageUp", "scrollPageUp"),
    (0, "PageDown", "scrollPageDown"),
    (SHIFT, "ArrowLeft", "moveLeftAndModifySelection"),
    (SHIFT, "ArrowRight", "moveRightAndModifySelection"),
    (SHIFT, "ArrowUp", "moveUpAndModifySelection"),
    (SHIFT, "ArrowDown", "moveDownAndModifySelection"),
    (SHIFT, "Home", "moveToBeginningOfDocumentAndModifySelection"),
    (SHIFT, "End", "moveToEndOfDocumentAndModifySelection"),
    (SHIFT, "PageUp", "pageUpAndModifySelection"),
    (SHIFT, "PageDown", "pageDownAndModifySelection"),
    (ALT, "Backspace", "deleteWordBackward"),
    (ALT, "Delete", "deleteWordForward"),
    (ALT, "ArrowLeft", "moveWordLeft"),
    (ALT, "ArrowRight", "moveWordRight"),
    (ALT, "ArrowUp", "moveToBeginningOfParagraph"),
    (ALT, "ArrowDown", "moveToEndOfParagraph"),
    (ALT | SHIFT, "ArrowLeft", "moveWordLeftAndModifySelection"),
    (ALT | SHIFT, "ArrowRight", "moveWordRightAndModifySelection"),
    (
        ALT | SHIFT,
        "ArrowUp",
        "moveParagraphBackwardAndModifySelection",
    ),
    (
        ALT | SHIFT,
        "ArrowDown",
        "moveParagraphForwardAndModifySelection",
    ),
    (META, "Backspace", "deleteToBeginningOfLine"),
    (META, "ArrowLeft", "moveToLeftEndOfLine"),
    (META, "ArrowRight", "moveToRightEndOfLine"),
    (META, "ArrowUp", "moveToBeginningOfDocument"),
    (META, "ArrowDown", "moveToEndOfDocument"),
    (
        META | SHIFT,
        "ArrowLeft",
        "moveToLeftEndOfLineAndModifySelection",
    ),
    (
        META | SHIFT,
        "ArrowRight",
        "moveToRightEndOfLineAndModifySelection",
    ),
    (
        META | SHIFT,
        "ArrowUp",
        "moveToBeginningOfDocumentAndModifySelection",
    ),
    (
        META | SHIFT,
        "ArrowDown",
        "moveToEndOfDocumentAndModifySelection",
    ),
    (META, "KeyA", "selectAll"),
    (META, "KeyZ", "undo"),
    (META | SHIFT, "KeyZ", "redo"),
];

/// The `Input.dispatchKeyEvent` parameters that press and release `chord`
/// while the modifiers `held` (by `key_down`) are already down: the chord's
/// other modifiers down, the key down and up, those modifiers up in reverse.
/// A held modifier applies to the key and is never released here.
pub(crate) fn events(chord: &Chord, macos: bool, held: u8) -> Vec<Value> {
    let wanted = chord.modifiers(macos);
    let all = wanted | held;
    let own: Vec<_> = MODIFIERS
        .iter()
        .filter(|m| wanted & m.0 != 0 && held & m.0 == 0)
        .collect();
    let mut out = Vec::new();
    let mut down = held;
    for &&(bit, key, code, key_code) in &own {
        down |= bit;
        out.push(json!({
            "type": "rawKeyDown", "modifiers": down, "key": key, "code": code,
            "windowsVirtualKeyCode": key_code,
        }));
    }
    let mut key = chord.key.clone();
    // A letter parsed without Shift types lowercase; a held Shift fixes that.
    if held & SHIFT != 0 && wanted & SHIFT == 0 && key.code.starts_with("Key") {
        key.key = key.key.to_ascii_uppercase();
        key.text = key.text.map(|t| t.to_ascii_uppercase());
    }
    // A shortcut such as Ctrl+A types nothing; Shift alone still types.
    let text = key.text.as_deref().filter(|_| all & !SHIFT == 0);
    let mut press = json!({
        "type": if text.is_some() { "keyDown" } else { "rawKeyDown" },
        "modifiers": all, "key": key.key, "code": key.code,
        "windowsVirtualKeyCode": key.key_code,
    });
    if let Some(text) = text {
        press["text"] = json!(text);
        press["unmodifiedText"] = json!(text);
    }
    add_command(&mut press, macos, all, &key.code);
    out.push(press);
    out.push(json!({
        "type": "keyUp", "modifiers": all, "key": key.key, "code": key.code,
        "windowsVirtualKeyCode": key.key_code,
    }));
    for &&(bit, key, code, key_code) in own.iter().rev() {
        down &= !bit;
        out.push(json!({
            "type": "keyUp", "modifiers": down, "key": key, "code": code,
            "windowsVirtualKeyCode": key_code,
        }));
    }
    out
}

/// The `Input.dispatchKeyEvent` parameters of the key that types `c`, with
/// Shift held if `shift`. Its place is the one on a US keyboard, as for a
/// [`Chord`]; a character that has none there names no place.
pub(crate) fn typing(c: char, shift: bool) -> Vec<Value> {
    let sign = SIGNS.iter().find(|sign| sign.0.contains(c));
    let upper = c.to_ascii_uppercase();
    let (code, key_code) = match c {
        ' ' => ("Space".to_owned(), 32),
        _ if c.is_ascii_alphabetic() => (format!("Key{upper}"), upper as u32),
        _ => sign.map_or_else(Default::default, |sign| (sign.1.to_owned(), sign.2)),
    };
    let event = |kind| {
        json!({
            "type": kind, "modifiers": if shift { SHIFT } else { 0 },
            "key": c, "code": code, "windowsVirtualKeyCode": key_code,
        })
    };
    let mut press = event("keyDown");
    press["text"] = json!(c);
    press["unmodifiedText"] = json!(c);
    vec![press, event("keyUp")]
}

/// Names the macOS editing command a key down with these modifiers runs.
fn add_command(event: &mut Value, macos: bool, modifiers: u8, code: &str) {
    if macos
        && let Some(&(_, _, command)) = MAC_COMMANDS
            .iter()
            .find(|c| c.0 == modifiers && c.1 == code)
    {
        event["commands"] = json!([command]);
    }
}

/// The modifiers the held keys hold down.
pub(crate) fn modifiers(held: &[HeldKey]) -> u8 {
    held.iter().fold(0, |m, k| m | k.modifier)
}

/// The `Input.dispatchKeyEvent` parameters for one held key going down or
/// up; `modifiers` are those down after the change.
pub(crate) fn hold_event(key: &HeldKey, modifiers: u8, down: bool, macos: bool) -> Value {
    let k = &key.key;
    // A shortcut such as Ctrl+A types nothing; Shift alone still types.
    let text = k
        .text
        .as_deref()
        .filter(|_| down && modifiers & !SHIFT == 0);
    let mut event = json!({
        "type": match (down, text) {
            (false, _) => "keyUp",
            (true, Some(_)) => "keyDown",
            (true, None) => "rawKeyDown",
        },
        "modifiers": modifiers, "key": k.key, "code": k.code,
        "windowsVirtualKeyCode": k.key_code,
    });
    if let Some(text) = text {
        event["text"] = json!(text);
        event["unmodifiedText"] = json!(text);
    }
    if down {
        add_command(&mut event, macos, modifiers, &k.code);
    }
    event
}

#[cfg(test)]
mod tests {
    use super::*;

    fn events_of(chord: &str, macos: bool) -> Vec<Value> {
        events(&chord.parse().unwrap(), macos, 0)
    }

    #[test]
    fn select_all_holds_the_platform_modifier_and_names_the_mac_command() {
        let mac = events_of("Mod+A", true);
        let kinds: Vec<_> = mac
            .iter()
            .map(|e| (e["type"].clone(), e["key"].clone()))
            .collect();
        assert_eq!(
            kinds,
            [
                (json!("rawKeyDown"), json!("Meta")),
                (json!("rawKeyDown"), json!("a")),
                (json!("keyUp"), json!("a")),
                (json!("keyUp"), json!("Meta")),
            ]
        );
        assert_eq!(mac[1]["commands"], json!(["selectAll"]));
        assert_eq!(mac[1]["modifiers"], json!(META));
        assert!(mac[1].get("text").is_none(), "a shortcut types nothing");
        assert_eq!(mac[3]["modifiers"], json!(0));

        let linux = events_of("Mod+A", false);
        assert_eq!(linux[0]["key"], "Control");
        assert!(linux[1].get("commands").is_none());
    }

    #[test]
    fn a_typed_character_names_its_key() {
        for (c, code, key_code) in [
            ('a', "KeyA", 65),
            // Caps Lock types it without Shift.
            ('A', "KeyA", 65),
            ('7', "Digit7", 55),
            ('&', "Digit7", 55),
            ('?', "Slash", 191),
            // Its ASCII code is the key code of Delete.
            ('.', "Period", 190),
            ('"', "Quote", 222),
            (' ', "Space", 32),
            ('ä', "", 0),
            ('ж', "", 0),
        ] {
            let [press, release] = &typing(c, false)[..] else {
                panic!("a press and a release");
            };
            assert_eq!(press["text"], json!(c));
            for (event, kind) in [(press, "keyDown"), (release, "keyUp")] {
                assert_eq!(event["type"], kind);
                assert_eq!(event["key"], json!(c));
                assert_eq!(event["code"], code, "{c}");
                assert_eq!(event["windowsVirtualKeyCode"], key_code, "{c}");
                assert_eq!(event["modifiers"], 0);
            }
        }
        assert_eq!(typing('?', true)[0]["modifiers"], SHIFT);
    }

    #[test]
    fn a_held_modifier_shapes_the_key_after_it() {
        let shift = HeldKey::parse("Shift", 0).unwrap();
        let down = hold_event(&shift, SHIFT, true, false);
        assert_eq!(
            (down["type"].clone(), down["modifiers"].clone()),
            (json!("rawKeyDown"), json!(SHIFT))
        );
        let a = HeldKey::parse("a", SHIFT).unwrap();
        let typed = hold_event(&a, SHIFT, true, false);
        assert_eq!(
            (typed["type"].clone(), typed["text"].clone()),
            (json!("keyDown"), json!("A"))
        );
        assert_eq!(hold_event(&shift, 0, false, false)["modifiers"], json!(0));
        let ctrl = HeldKey::parse("Control", 0).unwrap();
        let held = hold_event(&HeldKey::parse("a", 0).unwrap(), CONTROL, true, false);
        assert!(held.get("text").is_none(), "a shortcut types nothing");
        assert_eq!(modifiers(&[shift, ctrl, a]), SHIFT | CONTROL);
    }

    #[test]
    fn held_modifiers_apply_to_a_press_and_outlive_it() {
        let held = events(&"a".parse().unwrap(), false, SHIFT);
        assert_eq!(held.len(), 2, "no modifier events of its own");
        assert_eq!(held[0]["key"], "A");
        assert_eq!(
            (held[0]["text"].clone(), held[0]["modifiers"].clone()),
            (json!("A"), json!(SHIFT))
        );
        assert_eq!(held[1]["modifiers"], json!(SHIFT));
        // The chord's own Shift is already down: it is neither pressed nor
        // released again.
        let same = events(&"Shift+Tab".parse().unwrap(), false, SHIFT);
        assert_eq!(same.len(), 2, "{same:?}");
        // Other modifiers of the chord go down and up around the key and
        // leave the held one down.
        let mixed = events(&"Alt+Tab".parse().unwrap(), false, SHIFT);
        assert_eq!(mixed.len(), 4);
        assert_eq!(mixed[0]["modifiers"], json!(SHIFT | ALT));
        assert_eq!(mixed[3]["modifiers"], json!(SHIFT));
    }

    #[test]
    fn a_held_key_down_names_its_mac_command_and_a_key_up_never_does() {
        let delete = HeldKey::parse("Delete", 0).unwrap();
        assert_eq!(
            hold_event(&delete, 0, true, true)["commands"],
            json!(["deleteForward"])
        );
        assert!(
            hold_event(&delete, 0, true, false)
                .get("commands")
                .is_none()
        );
        assert!(
            hold_event(&delete, 0, false, true)
                .get("commands")
                .is_none()
        );
        let select_all = HeldKey::parse("a", META).unwrap();
        assert_eq!(
            hold_event(&select_all, META, true, true)["commands"],
            json!(["selectAll"])
        );
    }

    #[test]
    fn enter_types_a_carriage_return_and_shift_keeps_text() {
        let enter = events_of("Enter", true);
        assert_eq!(enter.len(), 2);
        assert_eq!(enter[0]["type"], "keyDown");
        assert_eq!(enter[0]["text"], "\r");
        let shifted = events_of("Shift+b", false);
        assert_eq!(shifted[1]["text"], "B");
        assert_eq!(shifted[1]["modifiers"], json!(SHIFT));
    }

    #[test]
    fn delete_names_its_command_only_on_macos() {
        assert_eq!(
            events_of("Delete", true)[0]["commands"],
            json!(["deleteForward"])
        );
        assert!(events_of("Delete", false)[0].get("commands").is_none());
    }
}
