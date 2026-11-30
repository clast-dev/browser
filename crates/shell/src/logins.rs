//! Saved logins (#102): a site and username. The password lives only in the
//! macOS Keychain, which the shell reads; the service and agents never see it.

use std::collections::HashMap;
use std::fmt;

use url::Url;

/// A login's site: an HTTP or HTTPS origin.
#[derive(Clone, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct Site {
    pub host: String,
    pub secure: bool,
    pub port: u16,
}

impl Site {
    /// The origin of an HTTP or HTTPS address, such as a page's URL.
    pub fn parse(address: &str) -> Option<Site> {
        let url = Url::parse(address).ok()?;
        let secure = match url.scheme() {
            "https" => true,
            "http" => false,
            _ => return None,
        };
        Some(Site {
            host: url.host_str()?.to_owned(),
            secure,
            port: url.port_or_known_default()?,
        })
    }

    fn default_port(&self) -> u16 {
        if self.secure { 443 } else { 80 }
    }
}

/// `https://example.com`, with the port only when it is not the default.
impl fmt::Display for Site {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let scheme = if self.secure { "https" } else { "http" };
        write!(f, "{scheme}://{}", self.host)?;
        if self.port != self.default_port() {
            write!(f, ":{}", self.port)?;
        }
        Ok(())
    }
}

/// One saved login. A site holds one login per username.
#[derive(Clone, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct Login {
    pub site: Site,
    pub username: String,
}

/// After the person signs in, the app offers to save the login, or to
/// update the password it holds for it. The password stays in this offer
/// until the person answers.
#[derive(Clone, PartialEq, Eq)]
pub struct SaveOffer {
    pub login: Login,
    pub password: String,
    /// The site already has a different password for this username.
    pub update: bool,
}

impl SaveOffer {
    /// The offer for a sign-in at `origin`, given the password saved for
    /// that username (`saved`). None for a sign-in with no username, on a
    /// page that is not HTTP or HTTPS, or whose password is already saved.
    pub fn new(
        origin: &str,
        username: &str,
        password: &str,
        saved: impl FnOnce(&Login) -> Option<String>,
    ) -> Option<SaveOffer> {
        if username.is_empty() || password.is_empty() {
            return None;
        }
        let login = Login {
            site: Site::parse(origin)?,
            username: username.to_owned(),
        };
        let update = match saved(&login) {
            Some(saved) if saved == password => return None,
            Some(_) => true,
            None => false,
        };
        Some(SaveOffer {
            login,
            password: password.to_owned(),
            update,
        })
    }

    /// The question the offer asks.
    pub fn question(&self) -> String {
        let Login { site, username } = &self.login;
        if self.update {
            format!("Update the saved password for {username} on {site}?")
        } else {
            format!("Save the password for {username} on {site}?")
        }
    }
}

/// Hides the password.
impl fmt::Debug for SaveOffer {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SaveOffer")
            .field("login", &self.login)
            .field("update", &self.update)
            .finish_non_exhaustive()
    }
}

/// What the Settings Passwords section shows, for native checks.
#[doc(hidden)]
#[derive(Clone, Debug, Default)]
pub struct PasswordsView {
    pub logins: Vec<Login>,
    pub shown: HashMap<Login, String>,
    pub error: Option<String>,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_an_origin_from_a_page_address() {
        let site = Site::parse("https://Example.com/login?next=/").unwrap();
        assert_eq!(
            site,
            Site {
                host: "example.com".into(),
                secure: true,
                port: 443
            }
        );
        assert_eq!(site.to_string(), "https://example.com");
    }

    #[test]
    fn keeps_a_port_that_is_not_the_default() {
        let site = Site::parse("http://localhost:5173/").unwrap();
        assert_eq!(site.port, 5173);
        assert_eq!(site.to_string(), "http://localhost:5173");
        assert_eq!(
            Site::parse("http://localhost:80/").unwrap().to_string(),
            "http://localhost"
        );
    }

    fn offer(origin: &str, username: &str, saved: Option<&str>) -> Option<SaveOffer> {
        SaveOffer::new(origin, username, "hunter2", |_| saved.map(str::to_owned))
    }

    #[test]
    fn offers_to_save_a_new_login() {
        let offer = offer("https://example.com", "ada", None).unwrap();
        assert!(!offer.update);
        assert_eq!(offer.login.username, "ada");
        assert_eq!(offer.password, "hunter2");
        assert_eq!(
            offer.question(),
            "Save the password for ada on https://example.com?"
        );
        assert!(!format!("{offer:?}").contains("hunter2"));
    }

    #[test]
    fn offers_to_update_a_changed_password() {
        let offer = offer("https://example.com", "ada", Some("old")).unwrap();
        assert!(offer.update);
        assert_eq!(
            offer.question(),
            "Update the saved password for ada on https://example.com?"
        );
    }

    #[test]
    fn offers_nothing_for_a_saved_or_unusable_sign_in() {
        assert_eq!(offer("https://example.com", "ada", Some("hunter2")), None);
        assert_eq!(offer("https://example.com", "", None), None);
        assert_eq!(offer("file://", "ada", None), None);
        assert_eq!(
            SaveOffer::new("https://example.com", "ada", "", |_| None),
            None
        );
    }

    #[test]
    fn refuses_other_schemes() {
        assert_eq!(Site::parse("file:///etc/passwd"), None);
        assert_eq!(Site::parse("about:blank"), None);
        assert_eq!(Site::parse("not an address"), None);
    }
}
