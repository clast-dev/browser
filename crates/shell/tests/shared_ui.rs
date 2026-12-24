//! The screens in `src/ui` stay free of system code (#538): one source draws
//! them on macOS, Linux and Windows.

use std::path::{Path, PathBuf};

/// Code for one system, a native library, or one of the windows that show the
/// screens.
const BANNED: [&str; 11] = [
    "target_os",
    "target_family",
    "cfg(unix",
    "cfg(windows",
    "cfg(not(unix",
    "cfg(not(windows",
    "objc2",
    "windows_sys",
    "clast_browser_view",
    "crate::macos",
    "crate::watch_window",
];

/// Each line of `source` that names something banned, with its number.
fn system_code(source: &str) -> Vec<(usize, &str)> {
    source
        .lines()
        .enumerate()
        .filter(|(_, line)| BANNED.iter().any(|banned| line.contains(banned)))
        .map(|(at, line)| (at + 1, line.trim()))
        .collect()
}

fn sources(dir: &Path) -> Vec<PathBuf> {
    let mut found = Vec::new();
    for entry in std::fs::read_dir(dir).expect("read the shared module") {
        let path = entry.expect("read an entry").path();
        if path.is_dir() {
            found.extend(sources(&path));
        } else {
            found.push(path);
        }
    }
    found
}

#[test]
fn the_shared_screens_hold_no_system_code() {
    let sources = sources(&Path::new(env!("CARGO_MANIFEST_DIR")).join("src/ui"));
    assert!(!sources.is_empty());
    for path in sources {
        let source = std::fs::read_to_string(&path).expect("read a source file");
        let found = system_code(&source);
        assert!(found.is_empty(), "{}: {found:?}", path.display());
    }
}

#[test]
fn the_check_finds_code_for_one_system() {
    for line in [
        "#[cfg(target_os = \"linux\")]",
        "if cfg!(target_os = \"macos\") {",
        "#[cfg(windows)]",
        "use objc2_app_kit::NSView;",
        "use windows_sys::Win32::Foundation::HWND;",
        "use clast_browser_view::AppKitHost;",
    ] {
        assert_eq!(system_code(line).len(), 1, "{line}");
    }
    assert!(system_code("use gpui::{App, Window};").is_empty());
}
