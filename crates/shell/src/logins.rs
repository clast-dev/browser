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
            format!("Update the saved password on {site} for {username}?")
        } else {
            format!("Save the password on {site} for {username}?")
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

/// On a page that shows a login form, the app offers the logins saved for
/// its site. The person picks one when there are several.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FillOffer {
    pub site: Site,
    /// The site's saved usernames, sorted.
    pub usernames: Vec<String>,
}

impl FillOffer {
    /// The offer for a login form at `origin`, among the `saved` logins.
    /// None on a page that is not HTTP or HTTPS, or with nothing saved for
    /// its site.
    pub fn new(origin: &str, saved: &[Login]) -> Option<FillOffer> {
        let site = Site::parse(origin)?;
        let mut usernames: Vec<String> = saved
            .iter()
            .filter(|login| login.site == site)
            .map(|login| login.username.clone())
            .collect();
        usernames.sort();
        usernames.dedup();
        (!usernames.is_empty()).then_some(FillOffer { site, usernames })
    }

    /// What the offer asks after naming its site, which the bar shows
    /// first and never cuts off.
    pub fn prompt(&self) -> String {
        match self.usernames.as_slice() {
            [username] => format!("Fill the saved password for {username}?"),
            _ => "Fill a saved login:".to_owned(),
        }
    }

    /// The site and the question the offer asks.
    pub fn question(&self) -> String {
        format!("{} · {}", self.site, self.prompt())
    }

    /// `username`'s login, if the offer holds it.
    pub fn login(&self, username: &str) -> Option<Login> {
        self.usernames
            .iter()
            .any(|saved| saved == username)
            .then(|| Login {
                site: self.site.clone(),
                username: username.to_owned(),
            })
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
            "Save the password on https://example.com for ada?"
        );
        assert!(!format!("{offer:?}").contains("hunter2"));
    }

    #[test]
    fn offers_to_update_a_changed_password() {
        let offer = offer("https://example.com", "ada", Some("old")).unwrap();
        assert!(offer.update);
        assert_eq!(
            offer.question(),
            "Update the saved password on https://example.com for ada?"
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

    fn login(origin: &str, username: &str) -> Login {
        Login {
            site: Site::parse(origin).unwrap(),
            username: username.into(),
        }
    }

    #[test]
    fn offers_the_sites_saved_logins_to_fill() {
        let saved = [
            login("https://example.com", "grace"),
            login("https://example.com", "ada"),
            login("https://other.example", "eve"),
            login("http://example.com", "plain"),
        ];
        let offer = FillOffer::new("https://example.com", &saved).unwrap();
        assert_eq!(offer.usernames, ["ada", "grace"]);
        assert_eq!(
            offer.question(),
            "https://example.com · Fill a saved login:"
        );
        assert_eq!(offer.login("ada"), Some(saved[1].clone()));
        assert_eq!(offer.login("eve"), None);

        let one = FillOffer::new("https://other.example", &saved).unwrap();
        assert_eq!(
            one.question(),
            "https://other.example · Fill the saved password for eve?"
        );
    }

    #[test]
    fn offers_nothing_to_fill_without_a_saved_login() {
        let saved = [login("https://example.com", "ada")];
        assert_eq!(FillOffer::new("https://example.com:8443", &saved), None);
        assert_eq!(FillOffer::new("file://", &saved), None);
        assert_eq!(FillOffer::new("https://example.com", &[]), None);
    }

    #[test]
    fn refuses_other_schemes() {
        assert_eq!(Site::parse("file:///etc/passwd"), None);
        assert_eq!(Site::parse("about:blank"), None);
        assert_eq!(Site::parse("not an address"), None);
    }
}
