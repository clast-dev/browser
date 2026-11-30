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

    #[test]
    fn refuses_other_schemes() {
        assert_eq!(Site::parse("file:///etc/passwd"), None);
        assert_eq!(Site::parse("about:blank"), None);
        assert_eq!(Site::parse("not an address"), None);
    }
}
