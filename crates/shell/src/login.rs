//! Start at login. `Clast Browser.app` carries one launch agent for each
//! choice; registering it with `SMAppService` makes launchd run it when the
//! person logs in.

use std::path::{Path, PathBuf};

/// What starts when the person logs in.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AtLogin {
    Off,
    Service,
    MenuBar,
    Window,
}

impl AtLogin {
    pub const ALL: [AtLogin; 4] = [
        AtLogin::Off,
        AtLogin::Service,
        AtLogin::MenuBar,
        AtLogin::Window,
    ];

    pub fn label(self) -> &'static str {
        match self {
            AtLogin::Off => "Off",
            AtLogin::Service => "Service only",
            AtLogin::MenuBar => "Menu bar",
            AtLogin::Window => "Open window",
        }
    }

    pub fn hint(self) -> &'static str {
        match self {
            AtLogin::Off => "Nothing starts when you log in",
            AtLogin::Service => "Agents can connect; no menu bar item",
            AtLogin::MenuBar => "Opens in the menu bar when you log in",
            AtLogin::Window => "Opens a window when you log in",
        }
    }

    /// The choice's launch agent in the bundle's
    /// `Contents/Library/LaunchAgents`, as `scripts/mac-app.sh` writes it.
    /// Menu bar keeps the name from when it was the only one, so people who
    /// had turned Start at login on keep it.
    pub fn agent(self) -> Option<&'static str> {
        match self {
            AtLogin::Off => None,
            AtLogin::Service => Some("dev.clast.browser.login-service.plist"),
            AtLogin::MenuBar => Some("dev.clast.browser.login.plist"),
            AtLogin::Window => Some("dev.clast.browser.login-window.plist"),
        }
    }
}

/// Where the app bundle holding the executable `exe` keeps its launch agents;
/// `None` when `exe` is not in a bundle's `Contents/MacOS`, as in a build run
/// from `target`.
pub fn agents_dir(exe: &Path) -> Option<PathBuf> {
    let macos = exe.parent()?;
    let contents = macos.parent()?;
    (macos.file_name()? == "MacOS" && contents.file_name()? == "Contents")
        .then(|| contents.join("Library/LaunchAgents"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_agents_sit_in_the_bundle_beside_the_executable() {
        assert_eq!(
            agents_dir(Path::new(
                "/Applications/Clast Browser.app/Contents/MacOS/clast-browser-shell"
            )),
            Some(PathBuf::from(
                "/Applications/Clast Browser.app/Contents/Library/LaunchAgents"
            ))
        );
    }

    #[test]
    fn a_build_outside_a_bundle_has_no_agents() {
        assert_eq!(
            agents_dir(Path::new("/src/target/debug/clast-browser-shell")),
            None
        );
        assert_eq!(agents_dir(Path::new("/MacOS/clast-browser-shell")), None);
        assert_eq!(agents_dir(Path::new("clast-browser-shell")), None);
    }

    /// The names meet only at run time, in `SMAppService`.
    #[test]
    fn the_app_script_writes_every_agent() {
        let script = include_str!("../../../scripts/mac-app.sh");
        for (choice, argument) in [
            (AtLogin::Service, "service"),
            (AtLogin::MenuBar, "menu-bar"),
            (AtLogin::Window, "window"),
        ] {
            let label = choice.agent().unwrap().strip_suffix(".plist").unwrap();
            let call = format!("login_agent {label} {argument}");
            assert!(script.lines().any(|line| line == call), "{call}");
        }
    }
}
