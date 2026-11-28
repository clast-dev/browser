//! Start at login. `Clast Browser.app` carries a launch agent that runs the
//! shell with `--background`; registering it with `SMAppService` makes
//! launchd start the app in the menu bar when the person logs in.

use std::path::{Path, PathBuf};

/// The launch agent's file name in the bundle's `Contents/Library/LaunchAgents`,
/// as `scripts/mac-app.sh` writes it.
pub const AGENT_PLIST: &str = "dev.clast.browser.login.plist";

/// Where the app bundle holding the executable `exe` keeps the launch agent;
/// `None` when `exe` is not in a bundle's `Contents/MacOS`, as in a build run
/// from `target`.
pub fn agent_plist(exe: &Path) -> Option<PathBuf> {
    let macos = exe.parent()?;
    let contents = macos.parent()?;
    (macos.file_name()? == "MacOS" && contents.file_name()? == "Contents")
        .then(|| contents.join("Library/LaunchAgents").join(AGENT_PLIST))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_agent_sits_in_the_bundle_beside_the_executable() {
        assert_eq!(
            agent_plist(Path::new(
                "/Applications/Clast Browser.app/Contents/MacOS/clast-browser-shell"
            )),
            Some(PathBuf::from(
                "/Applications/Clast Browser.app/Contents/Library/LaunchAgents/dev.clast.browser.login.plist"
            ))
        );
    }

    #[test]
    fn a_build_outside_a_bundle_has_no_agent() {
        assert_eq!(
            agent_plist(Path::new("/src/target/debug/clast-browser-shell")),
            None
        );
        assert_eq!(agent_plist(Path::new("/MacOS/clast-browser-shell")), None);
        assert_eq!(agent_plist(Path::new("clast-browser-shell")), None);
    }
}
