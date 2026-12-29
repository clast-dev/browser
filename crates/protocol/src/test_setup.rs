//! What a tab of a private test workspace starts with (#618): cookies, web
//! storage and scripts that are there before the page's own first script, and
//! the timezone, language and location it finds (#624).

use std::collections::BTreeMap;
use std::fmt;
use std::net::{Ipv4Addr, Ipv6Addr};

use serde::{Deserialize, Serialize};

use crate::CookieSameSite;

/// Most items that wait in one tab at a time.
pub const MAX_SETUP_ITEMS: usize = 32;
/// Most bytes of values, or of source, in one item.
pub const MAX_SETUP_BYTES: usize = 256 << 10;

/// What a [`SetupItem`] looks like as JSON, for one that is not: the
/// parser's own words could quote a value or a source.
pub const SETUP_ITEM_FORM: &str = r#"one JSON object with one of these keys (? is optional, other names are refused): "cookie": {origin, name, value, domain?, path?, secure?, http_only?, same_site? ("strict", "lax" or "none"), expires? (Unix seconds)}; "local_storage" or "session_storage": {origin, items: {"key": "text"}}; "script": {source, origin?}; "timezone": "Europe/Berlin"; "language": "de-DE"; "location": {latitude, longitude, accuracy? (meters)}; "location_permission": {origin, state ("granted", "denied" or "default")}. For example {"script":{"source":"window.ready = true"}}"#;

/// A tab has one timezone, one language and one location at most: adding
/// another replaces it. They apply at once, until removed.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SetupItem {
    /// Set at once, for the whole workspace, by the site rules of any cookie.
    Cookie(SetupCookie),
    /// Written once, into the tab's next top-level document on the origin.
    LocalStorage(SetupStorage),
    /// As [`SetupItem::LocalStorage`]; only this tab has it.
    SessionStorage(SetupStorage),
    /// Runs in each new top-level document of the tab until removed.
    Script(SetupScript),
    /// An IANA name, such as `Europe/Berlin`.
    Timezone(String),
    /// A tag such as `de-DE`, for `navigator`, `Intl` and `Accept-Language`.
    Language(String),
    /// Where a page is told it is. It hears of it only with a permission.
    Location(SetupLocation),
    /// Set at once, for the whole workspace.
    LocationPermission(SetupPermission),
}

/// A cookie as a server at `origin` would set it.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SetupCookie {
    pub origin: String,
    pub name: String,
    pub value: String,
    /// The origin's host or a parent domain, whose other hosts get the
    /// cookie too. Only the origin's host when unset.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub domain: Option<String>,
    /// `/` when unset.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub path: Option<String>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub secure: bool,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub http_only: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub same_site: Option<CookieSameSite>,
    /// Seconds since the Unix epoch; a session cookie when unset. A time in
    /// the past deletes the cookie.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expires: Option<i64>,
}

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SetupStorage {
    /// `scheme://host[:port]`, `http` or `https`.
    pub origin: String,
    pub items: BTreeMap<String, String>,
}

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SetupScript {
    /// The body of a function that runs in the page.
    pub source: String,
    /// Only in documents of this origin; in all when unset.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub origin: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SetupLocation {
    /// Degrees, -90 to 90.
    pub latitude: f64,
    /// Degrees, -180 to 180.
    pub longitude: f64,
    /// Meters; 10 when unset.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub accuracy: Option<f64>,
}

/// Whether pages of `origin` may ask where they are.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SetupPermission {
    pub origin: String,
    pub state: PermissionState,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PermissionState {
    Granted,
    Denied,
    /// As without the item: nobody is there to grant it.
    Default,
}

// Values and sources can hold credentials, so no log shows them.
impl fmt::Debug for SetupCookie {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SetupCookie")
            .field("origin", &self.origin)
            .field("name", &self.name)
            .finish_non_exhaustive()
    }
}

impl fmt::Debug for SetupStorage {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SetupStorage")
            .field("origin", &self.origin)
            .field("keys", &self.items.keys())
            .finish()
    }
}

impl fmt::Debug for SetupScript {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SetupScript")
            .field("origin", &self.origin)
            .field("source_bytes", &self.source.len())
            .finish()
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SetupKind {
    LocalStorage,
    SessionStorage,
    Script,
    Timezone,
    Language,
    Location,
}

/// An item as replies show it: names and sizes, never a stored value or a
/// source.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SetupInfo {
    /// Never reused within a tab.
    pub id: String,
    pub kind: SetupKind,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub origin: Option<String>,
    /// The storage keys it writes.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub keys: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_bytes: Option<u64>,
    /// The timezone, language or location.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub value: Option<String>,
    /// The kind of error it last ended with, such as `TypeError at line 2`,
    /// or that this is not known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

/// The tab's scripts, timezone, language and location, and its storage items
/// that are not written yet, in the order they apply.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct TestSetup {
    pub items: Vec<SetupInfo>,
    /// The id of the item this call added; a cookie and a permission have none.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub added: Option<String>,
}

impl SetupItem {
    /// The item with its origin as a page's `location.origin` has it and its
    /// language in the usual case, or why it is refused. Checking a checked item changes nothing.
    pub fn checked(mut self) -> Result<Self, String> {
        match &mut self {
            SetupItem::Cookie(cookie) => cookie.check()?,
            SetupItem::LocalStorage(storage) | SetupItem::SessionStorage(storage) => {
                storage.origin = origin(&storage.origin)?;
                if storage.items.is_empty() {
                    return Err("items must name at least one key".into());
                }
                let bytes = storage.items.iter().map(|(k, v)| k.len() + v.len());
                check_size("items", bytes.sum())?;
            }
            SetupItem::Script(script) => {
                if let Some(only) = &mut script.origin {
                    *only = origin(only)?;
                }
                if script.source.trim().is_empty() {
                    return Err("source is empty".into());
                }
                check_size("source", script.source.len())?;
            }
            SetupItem::Timezone(name) => {
                // Chromium takes an offset such as `+05:30` and ignores it.
                let part = |b: u8| b.is_ascii_alphanumeric() || b"/_+-".contains(&b);
                if !name.starts_with(|c: char| c.is_ascii_alphabetic()) || !name.bytes().all(part) {
                    return Err("timezone must be an IANA name, such as Europe/Berlin".into());
                }
            }
            SetupItem::Language(tag) => *tag = language(tag)?,
            SetupItem::Location(location) => location.check()?,
            SetupItem::LocationPermission(permission) => {
                permission.origin = origin(&permission.origin)?;
            }
        }
        Ok(self)
    }
}

impl SetupLocation {
    fn check(&self) -> Result<(), String> {
        for (name, value, most) in [
            ("latitude", self.latitude, 90.0),
            ("longitude", self.longitude, 180.0),
        ] {
            if !(-most..=most).contains(&value) {
                return Err(format!("{name} must be -{most} to {most}"));
            }
        }
        if !(0.0..=f64::MAX).contains(&self.accuracy()) {
            return Err("accuracy must be 0 meters or more".into());
        }
        Ok(())
    }

    pub fn accuracy(&self) -> f64 {
        self.accuracy.unwrap_or(10.0)
    }
}

impl SetupCookie {
    fn check(&mut self) -> Result<(), String> {
        self.origin = origin(&self.origin)?;
        if self.name.is_empty() {
            return Err("name is empty".into());
        }
        if let Some(domain) = &mut self.domain {
            // Browsers ignore one leading dot, no more.
            *domain = domain
                .strip_prefix('.')
                .unwrap_or(domain)
                .to_ascii_lowercase();
            let host = host(&self.origin);
            let parent = host.strip_suffix(domain.as_str());
            if domain.is_empty() || !parent.is_some_and(|sub| sub.is_empty() || sub.ends_with('.'))
            {
                return Err("domain must be the origin's host or a parent of it".into());
            }
            // An address has no parent, and naming it is naming the host.
            if host.starts_with('[') || host.parse::<Ipv4Addr>().is_ok() {
                if domain != host {
                    return Err("an address has no parent domain".into());
                }
                self.domain = None;
            }
        }
        let path = |p: &String| p.starts_with('/') && p.bytes().all(|b| b.is_ascii_graphic());
        if !self.path.as_ref().is_none_or(path) {
            return Err("path must start with / and be ASCII without spaces".into());
        }
        if self.secure && !self.origin.starts_with("https:") && !is_loopback(self.host()) {
            return Err("only an https or loopback origin can set a secure cookie".into());
        }
        if self.same_site == Some(CookieSameSite::None) && !self.secure {
            return Err("a cookie with same_site none must be secure".into());
        }
        Ok(())
    }

    /// The host the cookie is for: that of its origin, without the port.
    pub fn host(&self) -> &str {
        host(&self.origin)
    }
}

/// A language with an optional script and region, in the usual case.
fn language(tag: &str) -> Result<String, String> {
    let mut parts = tag.split('-');
    let letters = |part: &str| part.bytes().all(|b| b.is_ascii_alphabetic());
    let first = parts.next().unwrap_or_default();
    let mut read = matches!(first.len(), 2 | 3) && letters(first);
    let mut usual = first.to_ascii_lowercase();
    let mut rest = parts.peekable();
    if let Some(script) = rest.next_if(|part| part.len() == 4 && letters(part)) {
        let (initial, others) = script.split_at(1);
        usual += &format!(
            "-{}{}",
            initial.to_ascii_uppercase(),
            others.to_ascii_lowercase()
        );
    }
    let digits = |part: &str| part.len() == 3 && part.bytes().all(|b| b.is_ascii_digit());
    if let Some(region) = rest.next_if(|part| part.len() == 2 && letters(part) || digits(part)) {
        usual += &format!("-{}", region.to_ascii_uppercase());
    }
    read &= rest.next().is_none();
    match read {
        true => Ok(usual),
        false => Err("language must be one tag, such as de or de-DE".into()),
    }
}

/// `origin` as the browser writes it.
fn origin(origin: &str) -> Result<String, String> {
    let read = || {
        let lower = origin.to_ascii_lowercase();
        let (scheme, authority) = lower
            .strip_suffix('/')
            .unwrap_or(&lower)
            .split_once("://")?;
        let default = match scheme {
            "http" => 80,
            "https" => 443,
            _ => return None,
        };
        let (host, port) = authority.split_at(host_end(authority));
        let host = canonical_host(host)?;
        let port = match port.strip_prefix(':') {
            None => default,
            Some(digits) if digits.bytes().all(|b| b.is_ascii_digit()) => {
                digits.parse::<u16>().ok()?
            }
            Some(_) => return None,
        };
        Some(match port == default {
            true => format!("{scheme}://{host}"),
            false => format!("{scheme}://{host}:{port}"),
        })
    };
    read().ok_or_else(|| {
        "origin must be http or https with an ASCII host and nothing after its port, such as http://127.0.0.1:3000"
            .to_owned()
    })
}

/// Where the host ends and `:port` starts.
fn host_end(authority: &str) -> usize {
    let address = authority.find(']').map_or(0, |at| at + 1);
    let port = authority[address..].find(':');
    port.map_or(authority.len(), |at| address + at)
}

/// A lowercase host name or an IP address in its usual form.
fn canonical_host(host: &str) -> Option<String> {
    if let Some(address) = host.strip_prefix('[') {
        let address: Ipv6Addr = address.strip_suffix(']')?.parse().ok()?;
        // Browsers and the standard library write these differently.
        return address
            .to_ipv4_mapped()
            .is_none()
            .then(|| format!("[{address}]"));
    }
    let name = |b: u8| b.is_ascii_alphanumeric() || b == b'-' || b == b'_';
    if !host
        .split('.')
        .all(|label| !label.is_empty() && label.bytes().all(name))
    {
        return None;
    }
    // Browsers read a host whose last label is a number as an IPv4 address.
    let last = host.rsplit('.').next()?;
    let hex = |digits: &str| digits.bytes().all(|b| b.is_ascii_hexdigit());
    let number = last.bytes().all(|b| b.is_ascii_digit());
    match number || last.strip_prefix("0x").is_some_and(hex) {
        true => host.parse::<Ipv4Addr>().ok().map(|a| a.to_string()),
        false => Some(host.to_owned()),
    }
}

/// The host of a checked origin.
fn host(origin: &str) -> &str {
    let authority = origin.split_once("://").map_or(origin, |(_, rest)| rest);
    &authority[..host_end(authority)]
}

/// Whether browsers trust `host` without `https`.
fn is_loopback(host: &str) -> bool {
    let v4 = host.parse::<Ipv4Addr>().is_ok_and(|a| a.is_loopback());
    v4 || host == "[::1]" || host == "localhost" || host.ends_with(".localhost")
}

fn check_size(what: &str, bytes: usize) -> Result<(), String> {
    match bytes <= MAX_SETUP_BYTES {
        true => Ok(()),
        false => Err(format!("{what} are over {} KiB", MAX_SETUP_BYTES >> 10)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::{Value, json};

    fn checked(item: Value) -> Result<SetupItem, String> {
        serde_json::from_value::<SetupItem>(item).unwrap().checked()
    }

    #[test]
    fn the_form_names_every_field() {
        let origin = "http://127.0.0.1";
        for item in [
            json!({ "cookie": {
                "origin": origin, "name": "n", "value": "v", "domain": "127.0.0.1", "path": "/",
                "secure": true, "http_only": true, "same_site": "lax", "expires": 1,
            } }),
            json!({ "local_storage": { "origin": origin, "items": { "k": "v" } } }),
            json!({ "session_storage": { "origin": origin, "items": { "k": "v" } } }),
            json!({ "script": { "source": "1", "origin": origin } }),
            json!({ "timezone": "Europe/Berlin" }),
            json!({ "language": "de-DE" }),
            json!({ "location": { "latitude": 1, "longitude": 2, "accuracy": 3 } }),
            json!({ "location_permission": { "origin": origin, "state": "granted" } }),
        ] {
            let (kind, fields) = item.as_object().unwrap().iter().next().unwrap();
            let fields = fields.as_object().into_iter().flat_map(|f| f.keys());
            for name in fields.chain([kind]) {
                assert!(SETUP_ITEM_FORM.contains(name), "{name}");
            }
            assert!(checked(item).is_ok());
        }
    }

    #[test]
    fn an_origin_is_written_as_the_page_sees_it() {
        for (given, seen) in [
            ("http://127.0.0.1:3000", Some("http://127.0.0.1:3000")),
            ("HTTP://LocalHost:80/", Some("http://localhost")),
            ("https://a.test:443", Some("https://a.test")),
            ("https://a.test:80", Some("https://a.test:80")),
            ("http://[::1]:80", Some("http://[::1]")),
            ("http://[0:0::1]:080/", Some("http://[::1]")),
            ("http://a.test:0443", Some("http://a.test:443")),
            ("http://[::1", None),
            ("http://[::1]x", None),
            ("http://[1]", None),
            ("http://[::ffff:127.0.0.1]", None),
            ("http://127.0.0.1:bad", None),
            ("http://127.0.0.1:", None),
            ("http://127.0.0.1:+1", None),
            ("http://127.0.0.1:65536", None),
            ("http://127.1", None),
            ("http://a.0x7f", None),
            ("http://3d-renderer:8080", Some("http://3d-renderer:8080")),
            ("http://service.3test", Some("http://service.3test")),
            ("http://0x7f.0.0.1", None),
            ("http://a..test", None),
            ("http://a:1:2", None),
            ("http://m\u{fc}nchen.test", None),
            ("http://a.test/x", None),
            ("http://u@a.test", None),
            ("http://*.test", None),
            ("http://:80", None),
            ("http://", None),
            ("a.test", None),
            ("file:///x", None),
        ] {
            assert_eq!(origin(given).ok().as_deref(), seen, "{given}");
        }
        assert_eq!(host("http://[::1]:3000"), "[::1]");
        assert_eq!(host("http://[::1]"), "[::1]");
        assert_eq!(host("https://a.test:80"), "a.test");
    }

    #[test]
    fn a_language_is_one_tag_in_the_usual_case() {
        for (given, seen) in [
            ("de", Some("de")),
            ("de-DE", Some("de-DE")),
            ("DE-de", Some("de-DE")),
            ("zh-hant-tw", Some("zh-Hant-TW")),
            ("es-419", Some("es-419")),
            ("fil", Some("fil")),
            ("", None),
            ("d", None),
            ("de_DE", None),
            ("de-DE,de", None),
            ("de-DE;q=0.9", None),
            ("de-", None),
            ("de-DE-u-nu-latn", None),
            ("de-DE-x", None),
            ("d\u{e9}", None),
            ("de\r\nx: y", None),
        ] {
            assert_eq!(language(given).ok().as_deref(), seen, "{given}");
        }
    }

    #[test]
    fn a_place_out_of_range_is_refused() {
        let at = |latitude: f64, longitude: f64, accuracy: Option<f64>| {
            SetupItem::Location(SetupLocation {
                latitude,
                longitude,
                accuracy,
            })
        };
        let zone = |name: &str| SetupItem::Timezone(name.into());
        for good in [
            at(52.5, 13.4, None),
            at(-90.0, 180.0, Some(0.0)),
            zone("Europe/Berlin"),
            zone("Etc/GMT+5"),
            zone("America/Port-au-Prince"),
            zone("UTC"),
        ] {
            assert_eq!(good.clone().checked(), Ok(good));
        }
        for bad in [
            at(90.1, 0.0, None),
            at(0.0, -180.1, None),
            at(f64::NAN, 0.0, None),
            at(0.0, f64::INFINITY, None),
            at(0.0, 0.0, Some(-1.0)),
            at(0.0, 0.0, Some(f64::INFINITY)),
            zone(""),
            zone("+05:30"),
            zone(" Europe/Berlin"),
            zone("Europe/Berlin\n"),
        ] {
            assert!(bad.clone().checked().is_err(), "{bad:?}");
        }
    }

    #[test]
    fn a_bad_item_is_refused_without_its_values() {
        let secret = "fixture-key-4711";
        let cookie = |change: Value| {
            let mut cookie = json!({ "origin": "http://a.b.test", "name": "n", "value": secret });
            for (key, value) in change.as_object().unwrap() {
                cookie[key] = value.clone();
            }
            json!({ "cookie": cookie })
        };
        for good in [
            cookie(json!({})),
            cookie(json!({ "domain": ".B.test", "path": "/x" })),
            cookie(json!({ "origin": "https://a.b.test", "same_site": "none", "secure": true })),
            cookie(json!({ "origin": "http://a.localhost:3000", "secure": true })),
            json!({ "script": { "source": "x" } }),
        ] {
            let once = checked(good).unwrap();
            assert_eq!(once.clone().checked().unwrap(), once);
            assert!(!format!("{once:?}").contains(secret), "{once:?}");
        }
        let large = secret.repeat(MAX_SETUP_BYTES / secret.len() + 1);
        for bad in [
            cookie(json!({ "name": "" })),
            cookie(json!({ "domain": "other.test" })),
            cookie(json!({ "domain": "x.a.b.test" })),
            cookie(json!({ "domain": "est" })),
            cookie(json!({ "origin": "http://127.0.0.1", "domain": "0.0.1" })),
            cookie(json!({ "domain": "" })),
            cookie(json!({ "domain": "..b.test" })),
            cookie(json!({ "domain": "." })),
            cookie(json!({ "path": "x" })),
            cookie(json!({ "path": "/x y" })),
            cookie(json!({ "secure": true })),
            cookie(json!({ "same_site": "none" })),
            json!({ "local_storage": { "origin": "http://a", "items": {} } }),
            json!({ "session_storage": { "origin": "x", "items": { "k": secret } } }),
            json!({ "local_storage": { "origin": "http://a", "items": { "k": large } } }),
            json!({ "script": { "source": " " } }),
            json!({ "script": { "source": large } }),
            json!({ "script": { "source": secret, "origin": "about:blank" } }),
        ] {
            let why = checked(bad).unwrap_err();
            assert!(!why.contains(secret), "{why}");
        }
    }
}
