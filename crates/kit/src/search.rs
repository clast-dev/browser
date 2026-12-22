//! What the address bar does with its text: go to an address, or search
//! for it with `search.engine`.

use std::net::{Ipv4Addr, Ipv6Addr};
use std::path::Path;

use clast_browser_sdk::settings::{self, Key};

use crate::{ActionError, has_scheme, navigation_url};

/// What address-bar text is, decided by its syntax before any parsing.
#[derive(Debug, PartialEq, Eq)]
pub enum Class {
    /// An address that opens this URL.
    Address(String),
    /// Address syntax that does not parse as an http(s) URL or
    /// `about:blank`: it goes nowhere.
    InvalidAddress,
    /// Anything else, for the search engine.
    Query,
}

/// In order: a host form (`localhost`, an IP or a dotted host, each with
/// an optional port), then `about:blank`, then anything with a scheme is
/// address syntax. Everything else, except blank text, is a query.
pub fn classify(text: &str) -> Class {
    let text = text.trim();
    let url = if text.is_empty() {
        Err(ActionError::InvalidAddress)
    } else if local_host(text) {
        // A dev server or a LAN device rarely serves https.
        navigation_url(&format!("http://{text}"))
    } else if dotted_host(text) || text == "about:blank" || has_scheme(text) {
        navigation_url(text)
    } else {
        return Class::Query;
    };
    url.map_or(Class::InvalidAddress, Class::Address)
}

/// The URL that `text` from the address bar opens: its address, or a
/// query for `engine`. An invalid address goes nowhere.
pub fn submission_url(text: &str, engine: &str) -> Result<String, ActionError> {
    match classify(text) {
        Class::Address(url) => Ok(url),
        Class::InvalidAddress => Err(ActionError::InvalidAddress),
        Class::Query => Ok(search_url(engine, text.trim())),
    }
}

/// `search.engine` as `settings.toml` sets it, read at each search so a
/// change applies at once; the default without a readable, valid file.
pub fn search_engine(state_dir: Option<&Path>) -> String {
    state_dir
        .and_then(|dir| settings::File::read(dir).ok())
        .and_then(|file| settings::resolve(Key::SearchEngine, None, None, &file).ok())
        .map_or_else(
            || Key::SearchEngine.default_text().to_owned(),
            |(setting, _)| setting.value,
        )
}

/// The results page for `query`: a preset's, or a custom template with
/// `%s` replaced by the encoded query.
pub fn search_url(engine: &str, query: &str) -> String {
    let template = match engine {
        "duckduckgo" => "https://duckduckgo.com/?q=%s",
        "bing" => "https://www.bing.com/search?q=%s",
        "brave" => "https://search.brave.com/search?q=%s",
        "kagi" => "https://kagi.com/search?q=%s",
        "ecosia" => "https://www.ecosia.org/search?q=%s",
        custom if custom.contains("%s") => custom,
        _ => "https://www.google.com/search?q=%s",
    };
    // `%20`, not `+`, so a template with `%s` in its path gets a space too;
    // a literal `+` is already `%2B`.
    let query = url::form_urlencoded::byte_serialize(query.as_bytes())
        .collect::<String>()
        .replace('+', "%20");
    template.replace("%s", &query)
}

/// The host of `text`, when it has no whitespace and starts with a host and
/// an optional numeric port. An IPv6 host keeps its brackets.
fn host(text: &str) -> Option<&str> {
    if text.contains(char::is_whitespace) {
        return None;
    }
    let authority = text.split(['/', '?', '#']).next()?;
    let (host, port) = match authority.strip_prefix('[') {
        Some(rest) => {
            let (ip, port) = rest.split_once(']')?;
            ip.parse::<Ipv6Addr>().ok()?;
            let port = match port {
                "" => None,
                port => Some(port.strip_prefix(':')?),
            };
            (&authority[..ip.len() + 2], port)
        }
        None => match authority.rsplit_once(':') {
            Some((host, port)) => (host, Some(port)),
            None => (authority, None),
        },
    };
    port.is_none_or(numeric).then_some(host)
}

/// `localhost` or an IP literal, with an optional port and path.
fn local_host(text: &str) -> bool {
    host(text).is_some_and(|host| {
        host.eq_ignore_ascii_case("localhost")
            || host.parse::<Ipv4Addr>().is_ok()
            || host.starts_with('[')
    })
}

/// A host of dot-separated labels whose last label has a letter, so
/// `3.14` stays a query. Labels may be Unicode (`bücher.de`); the URL
/// parser turns them into punycode.
fn dotted_host(text: &str) -> bool {
    let Some(host) = host(text) else {
        return false;
    };
    let labels: Vec<_> = host.split('.').collect();
    labels.len() > 1
        && labels.iter().all(|label| {
            !label.is_empty() && label.chars().all(|c| c.is_alphanumeric() || c == '-')
        })
        && labels
            .last()
            .is_some_and(|tld| tld.contains(char::is_alphabetic))
}

fn numeric(port: &str) -> bool {
    !port.is_empty() && port.chars().all(|c| c.is_ascii_digit())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn opens(text: &str) -> String {
        submission_url(text, "google").unwrap()
    }

    #[test]
    fn host_forms_are_addresses() {
        assert_eq!(opens("localhost:3000"), "http://localhost:3000/");
        assert_eq!(opens("LOCALHOST"), "http://localhost/");
        assert_eq!(
            opens("127.0.0.1:8080/api?x=1"),
            "http://127.0.0.1:8080/api?x=1"
        );
        assert_eq!(opens("[::1]:5173"), "http://[::1]:5173/");
        assert_eq!(opens("example.com:8080"), "https://example.com:8080/");
        assert_eq!(opens(" example.com "), "https://example.com/");
        assert_eq!(opens("bücher.de"), "https://xn--bcher-kva.de/");
        assert_eq!(
            opens("example.com/login?next=https://example.com/home"),
            "https://example.com/login?next=https://example.com/home"
        );
    }

    #[test]
    fn about_blank_and_http_urls_are_addresses() {
        assert_eq!(opens("about:blank"), "about:blank");
        assert_eq!(opens("http://example.com"), "http://example.com/");
        assert_eq!(opens("https://intranet/page"), "https://intranet/page");
    }

    #[test]
    fn other_addresses_are_invalid_and_go_nowhere() {
        for text in [
            "file:///x",
            "https://",
            "https://exa mple.com",
            "ftp://example.com",
            "localhost:99999",
            "",
            "   ",
        ] {
            assert!(
                matches!(
                    submission_url(text, "google"),
                    Err(ActionError::InvalidAddress)
                ),
                "{text:?} was not refused"
            );
        }
    }

    #[test]
    fn everything_else_is_a_query() {
        assert_eq!(
            opens("rust borrow checker"),
            "https://www.google.com/search?q=rust%20borrow%20checker"
        );
        for query in [
            "intranet",
            "3.14",
            "example.com is down",
            "c++ & rust?",
            "javascript:alert(1)",
            "user@example.com",
            "localhost:dev",
            "[::1]x",
        ] {
            assert!(
                opens(query).starts_with("https://www.google.com/search?q="),
                "{query:?} was not searched"
            );
        }
        assert_eq!(
            opens("c++ & rust?"),
            "https://www.google.com/search?q=c%2B%2B%20%26%20rust%3F"
        );
    }

    #[test]
    fn each_engine_has_its_results_page() {
        for engine in settings::SEARCH_ENGINES {
            let url = submission_url("cats", engine).unwrap();
            let parsed = url::Url::parse(&url).unwrap();
            assert_eq!(parsed.scheme(), "https", "{engine}");
            assert!(
                parsed.query_pairs().any(|(k, v)| k == "q" && v == "cats"),
                "{engine}: {url}"
            );
        }
        assert_eq!(
            submission_url("a b", "http://localhost:8888/search?q=%s&src=clast").unwrap(),
            "http://localhost:8888/search?q=a%20b&src=clast"
        );
        // In a path, `+` would stay a literal plus.
        assert_eq!(
            submission_url("a b+c", "https://search.example/q/%s").unwrap(),
            "https://search.example/q/a%20b%2Bc"
        );
    }

    #[test]
    fn text_classifies_as_address_invalid_address_or_query() {
        assert_eq!(
            classify("localhost:3000"),
            Class::Address("http://localhost:3000/".into())
        );
        assert_eq!(
            classify("example.com:8080"),
            Class::Address("https://example.com:8080/".into())
        );
        assert_eq!(classify("file:///x"), Class::InvalidAddress);
        assert_eq!(classify("https://exa mple.com"), Class::InvalidAddress);
        assert_eq!(classify("rust borrow checker"), Class::Query);
    }

    #[test]
    fn the_engine_comes_from_the_settings_file_at_each_search() {
        let dir = tempfile::tempdir().unwrap();
        assert_eq!(search_engine(None), "google");
        assert_eq!(search_engine(Some(dir.path())), "google");
        settings::set(dir.path(), "search.engine", "kagi").unwrap();
        assert_eq!(search_engine(Some(dir.path())), "kagi");
        settings::set(dir.path(), "search.engine", "https://s.example/?q=%s").unwrap();
        assert_eq!(search_engine(Some(dir.path())), "https://s.example/?q=%s");
    }
}
