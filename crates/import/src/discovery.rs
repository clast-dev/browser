use std::fs;
use std::path::{Component, Path, PathBuf};

use serde_json::Value;

use crate::Browser;

impl Browser {
    pub fn label(self) -> &'static str {
        match self {
            Self::Chrome => "Google Chrome",
            Self::Arc => "Arc",
            Self::Brave => "Brave",
            Self::Edge => "Microsoft Edge",
        }
    }
}

pub struct BrowserProfiles {
    pub browser: Browser,
    pub profiles: Vec<Profile>,
    last_used: Option<String>,
}

impl BrowserProfiles {
    /// Of the profiles with a cookie database, the browser's last-used one,
    /// falling back to Default and then the first.
    pub fn preferred_profile(&self) -> Option<&Profile> {
        let with_cookies = || self.profiles.iter().filter(|profile| profile.cookies);
        let find = |name: &str| {
            with_cookies()
                .find(|profile| profile.directory.file_name().is_some_and(|dir| dir == name))
        };
        self.last_used
            .as_deref()
            .and_then(find)
            .or_else(|| find("Default"))
            .or_else(|| with_cookies().next())
    }
}

pub struct Profile {
    pub directory: PathBuf,
    pub name: String,
    /// It has a cookie database.
    pub cookies: bool,
    /// It has a saved-login database.
    pub logins: bool,
}

/// Profiles listed by each browser under the user's Application Support directory.
pub fn discover(application_support: &Path) -> Vec<BrowserProfiles> {
    [
        (Browser::Chrome, "Google/Chrome"),
        (Browser::Arc, "Arc/User Data"),
        (Browser::Brave, "BraveSoftware/Brave-Browser"),
        (Browser::Edge, "Microsoft Edge"),
    ]
    .into_iter()
    .filter_map(|(browser, path)| {
        let source = profiles(browser, &application_support.join(path))?;
        (!source.profiles.is_empty()).then_some(source)
    })
    .collect()
}

fn profiles(browser: Browser, root: &Path) -> Option<BrowserProfiles> {
    let state: Value = serde_json::from_slice(&fs::read(root.join("Local State")).ok()?).ok()?;
    let profile = state.get("profile")?;
    let cache = profile.get("info_cache")?.as_object()?;
    Some(BrowserProfiles {
        browser,
        last_used: profile
            .get("last_used")
            .and_then(Value::as_str)
            .map(str::to_owned),
        profiles: cache
            .iter()
            .filter_map(|(directory, info)| {
                let mut components = Path::new(directory).components();
                if !matches!(components.next(), Some(Component::Normal(_)))
                    || components.next().is_some()
                {
                    return None;
                }
                let path = root.join(directory);
                let cookies = cookie_file(&path).is_file();
                let logins = path.join("Login Data").is_file();
                (cookies || logins).then(|| Profile {
                    directory: path,
                    cookies,
                    logins,
                    name: info
                        .get("name")
                        .and_then(Value::as_str)
                        .filter(|name| !name.trim().is_empty())
                        .unwrap_or(directory)
                        .to_owned(),
                })
            })
            .collect(),
    })
}

pub(super) fn cookie_file(profile: &Path) -> PathBuf {
    let network = profile.join("Network/Cookies");
    if network.is_file() {
        network
    } else {
        profile.join("Cookies")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn finds_only_listed_profiles_with_a_cookie_or_login_database() {
        let support = tempfile::tempdir().unwrap();
        let chrome = support.path().join("Google/Chrome");
        for profile in ["Default/Network", "Profile 1", "Unlisted"] {
            let path = chrome.join(profile);
            fs::create_dir_all(&path).unwrap();
            fs::write(path.join("Cookies"), []).unwrap();
        }
        fs::create_dir_all(chrome.join("Profile 2")).unwrap();
        fs::write(chrome.join("Profile 2/Login Data"), []).unwrap();
        fs::write(chrome.join("Profile 1/Login Data"), []).unwrap();
        fs::write(
            chrome.join("Local State"),
            r#"{"profile":{"info_cache":{
                "Default":{"name":"Personal"}, "Profile 1":{}, "Profile 2":{"name":"Passwords only"},
                "Missing":{"name":"No database"}, "Unlisted/..":{}, "../Chrome/Unlisted":{}
            }}}"#,
        )
        .unwrap();
        let edge = support.path().join("Microsoft Edge");
        fs::create_dir_all(&edge).unwrap();
        fs::write(edge.join("Local State"), "malformed").unwrap();

        let browsers = discover(support.path());
        assert_eq!(browsers.len(), 1);
        assert_eq!(browsers[0].browser, Browser::Chrome);
        let profiles = &browsers[0].profiles;
        let found: Vec<_> = profiles
            .iter()
            .map(|p| (p.name.as_str(), p.cookies, p.logins))
            .collect();
        assert_eq!(
            found,
            [
                ("Personal", true, false),
                ("Profile 1", true, true),
                ("Passwords only", false, true)
            ]
        );
        assert_eq!(profiles[0].directory, chrome.join("Default"));
        assert_eq!(profiles[1].directory, chrome.join("Profile 1"));
    }

    #[test]
    fn prefers_only_a_profile_with_cookies() {
        let support = tempfile::tempdir().unwrap();
        let chrome = support.path().join("Google/Chrome");
        fs::create_dir_all(chrome.join("Default")).unwrap();
        fs::write(chrome.join("Default/Login Data"), []).unwrap();
        fs::write(
            chrome.join("Local State"),
            r#"{"profile":{"info_cache":{"Default":{}},"last_used":"Default"}}"#,
        )
        .unwrap();
        let sources = discover(support.path());
        assert_eq!(sources[0].profiles.len(), 1);
        assert!(sources[0].preferred_profile().is_none());
    }

    #[test]
    fn prefers_last_used_then_default_then_first_discovered_profile() {
        let support = tempfile::tempdir().unwrap();
        let chrome = support.path().join("Google/Chrome");
        for directory in ["Another", "Default", "Profile 1"] {
            let path = chrome.join(directory);
            fs::create_dir_all(&path).unwrap();
            fs::write(path.join("Cookies"), []).unwrap();
        }
        for (last_used, has_default, expected) in [
            ("Profile 1", true, "Profile 1"),
            ("Missing", true, "Default"),
            ("../Chrome/Profile 1", true, "Default"),
            ("Default", false, "Another"),
        ] {
            if !has_default {
                fs::remove_file(chrome.join("Default/Cookies")).unwrap();
            }
            fs::write(
                chrome.join("Local State"),
                serde_json::json!({ "profile": {
                    "info_cache": {"Another": {}, "Default": {}, "Profile 1": {"name": "Work"}},
                    "last_used": last_used,
                }})
                .to_string(),
            )
            .unwrap();
            let sources = discover(support.path());
            assert_eq!(
                sources[0].preferred_profile().unwrap().directory,
                chrome.join(expected)
            );
        }
    }
}
