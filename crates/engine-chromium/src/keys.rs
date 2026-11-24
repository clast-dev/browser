//! A [`Chord`] as CDP `Input.dispatchKeyEvent` calls. On macOS, Chromium
//! runs editing shortcuts (select all, delete, caret moves) through Cocoa,
//! which synthesized events never reach, so those events name the editing
//! command themselves.

use clast_browser_engine::{ALT, CONTROL, Chord, META, SHIFT};
use serde_json::{Value, json};

/// Modifier keys in the order they go down: `(bit, key, code, key code)`.
const MODIFIERS: &[(u8, &str, &str, u32)] = &[
    (ALT, "Alt", "AltLeft", 18),
    (CONTROL, "Control", "ControlLeft", 17),
    (META, "Meta", "MetaLeft", 91),
    (SHIFT, "Shift", "ShiftLeft", 16),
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

/// The `Input.dispatchKeyEvent` parameters that press and release `chord`:
/// modifiers down, the key down and up, modifiers up in reverse.
pub(crate) fn events(chord: &Chord, macos: bool) -> Vec<Value> {
    let held = chord.modifiers(macos);
    let modifiers: Vec<_> = MODIFIERS.iter().filter(|m| held & m.0 != 0).collect();
    let mut out = Vec::new();
    let mut down = 0;
    for &&(bit, key, code, key_code) in &modifiers {
        down |= bit;
        out.push(json!({
            "type": "rawKeyDown", "modifiers": down, "key": key, "code": code,
            "windowsVirtualKeyCode": key_code,
        }));
    }
    let key = &chord.key;
    // A shortcut such as Ctrl+A types nothing; Shift alone still types.
    let text = key.text.as_deref().filter(|_| held & !SHIFT == 0);
    let mut press = json!({
        "type": if text.is_some() { "keyDown" } else { "rawKeyDown" },
        "modifiers": held, "key": key.key, "code": key.code,
        "windowsVirtualKeyCode": key.key_code,
    });
    if let Some(text) = text {
        press["text"] = json!(text);
        press["unmodifiedText"] = json!(text);
    }
    if macos
        && let Some(&(_, _, command)) = MAC_COMMANDS.iter().find(|c| c.0 == held && c.1 == key.code)
    {
        press["commands"] = json!([command]);
    }
    out.push(press);
    out.push(json!({
        "type": "keyUp", "modifiers": held, "key": key.key, "code": key.code,
        "windowsVirtualKeyCode": key.key_code,
    }));
    for &&(bit, key, code, key_code) in modifiers.iter().rev() {
        down &= !bit;
        out.push(json!({
            "type": "keyUp", "modifiers": down, "key": key, "code": code,
            "windowsVirtualKeyCode": key_code,
        }));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn events_of(chord: &str, macos: bool) -> Vec<Value> {
        events(&chord.parse().unwrap(), macos)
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
