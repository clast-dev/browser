//! The engine's sources name nothing that moves the cursor, activates an
//! app or sends input through the window server.

use std::path::Path;

#[test]
fn the_engine_names_no_desktop_input_api() {
    const FORBIDDEN: &[&str] = &[
        "CGWarpMouseCursorPosition",
        "CGDisplayMoveCursorToPoint",
        "CGEventPost",
        "CGEventTapPostEvent",
        "CGAssociateMouseAndMouseCursorPosition",
        "postEvent",
        "activate",
        "NSRunningApplication",
        "makeKeyAndOrderFront",
        "makeKeyWindow",
    ];
    // This engine, and the view crate that hosts its views in the shell.
    let crate_dir = Path::new(env!("CARGO_MANIFEST_DIR"));
    let mut dirs = vec![crate_dir.join("src"), crate_dir.join("../view/src")];
    while let Some(dir) = dirs.pop() {
        for entry in std::fs::read_dir(&dir).unwrap() {
            let path = entry.unwrap().path();
            if path.is_dir() {
                dirs.push(path);
                continue;
            }
            let text = std::fs::read_to_string(&path).unwrap();
            for name in FORBIDDEN {
                assert!(!text.contains(name), "{} uses {name}", path.display());
            }
        }
    }
}
