//! Which hosts a private test workspace may accept self-signed certificates
//! from (#621): this machine's own, over loopback, each named exactly.

use std::net::IpAddr;
use std::time::Duration;

use url::Host;

const FORM: &str = "give one exact local host without a scheme, port, path, `*` or final dot, such as localhost, app.localhost or 127.0.0.1";

/// Longest wait for the system to look a name up.
const LOOKUP_WITHIN: Duration = Duration::from_secs(2);

/// A change to a workspace's hosts, or none.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CertificateHostChange {
    Add(String),
    /// One host, or all of them.
    Remove(Option<String>),
    List,
}

/// `given` as a URL shows it, whether or not it is local; the error says
/// what a host looks like.
pub fn canonical(given: &str) -> Result<String, String> {
    parse(given).map(|host| host.to_string())
}

fn parse(given: &str) -> Result<Host, String> {
    let bare = given
        .strip_prefix('[')
        .and_then(|rest| rest.strip_suffix(']'))
        .unwrap_or(given);
    if let Ok(address) = bare.parse() {
        return Ok(Host::Ipv6(address));
    }
    // The parser decodes `%`, and takes `*` and a final dot as part of a name.
    if given.contains(['*', '%']) || given.ends_with('.') {
        return Err(FORM.into());
    }
    Host::parse(given).map_err(|_| FORM.into())
}

/// Whether `host`, in the form [`canonical`] gives, is this machine over
/// loopback. A name counts only while every address the system has for it
/// does. Chromium sends `localhost` and the names under it to loopback
/// itself, without a lookup.
pub async fn is_local(host: &str) -> bool {
    is_local_by(host, async |name| {
        let found = tokio::net::lookup_host((name, 0)).await?;
        Ok(found.map(|address| address.ip()).collect())
    })
    .await
}

async fn is_local_by(
    host: &str,
    lookup: impl AsyncFnOnce(&str) -> std::io::Result<Vec<IpAddr>>,
) -> bool {
    match parse(host) {
        Ok(Host::Ipv4(address)) => address.is_loopback(),
        Ok(Host::Ipv6(address)) => address.is_loopback(),
        Ok(Host::Domain(name)) if name == "localhost" || name.ends_with(".localhost") => true,
        Ok(Host::Domain(name)) => match tokio::time::timeout(LOOKUP_WITHIN, lookup(&name)).await {
            Ok(Ok(found)) => !found.is_empty() && found.iter().all(IpAddr::is_loopback),
            _ => false,
        },
        Err(_) => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_host_is_kept_as_a_url_shows_it() {
        for (given, kept) in [
            ("LocalHost", "localhost"),
            ("App.Localhost", "app.localhost"),
            ("127.1", "127.0.0.1"),
            ("::1", "[::1]"),
            ("[0:0::1]", "[::1]"),
            ("shop.test", "shop.test"),
        ] {
            assert_eq!(canonical(given).as_deref(), Ok(kept), "{given}");
        }
        for bad in [
            "",
            "*",
            "*.localhost",
            "%6cocalhost",
            "localhost.",
            "localhost:8443",
            "[::1]:8443",
            "https://localhost",
            "localhost/x",
            "me@localhost",
            "local host",
            "[127.0.0.1]",
        ] {
            assert!(canonical(bad).is_err(), "{bad}");
        }
    }

    #[tokio::test(start_paused = true)]
    async fn only_loopback_is_local() {
        let answers = |addresses: &'static [&'static str]| {
            async move |_: &str| Ok(addresses.iter().map(|a| a.parse().unwrap()).collect())
        };
        let never = async |name: &str| panic!("looked up {name}");
        for local in [
            "localhost",
            "app.localhost",
            "127.0.0.1",
            "127.8.9.1",
            "[::1]",
        ] {
            assert!(is_local_by(local, never).await, "{local}");
        }
        for other in [
            "0.0.0.0",
            "10.0.0.5",
            "192.168.1.4",
            "[::]",
            "[::ffff:127.0.0.1]",
            "[fe80::1]",
        ] {
            assert!(!is_local_by(other, never).await, "{other}");
        }
        for (addresses, local) in [
            (&["127.0.0.1", "::1"][..], true),
            (&["127.0.0.1", "192.168.1.4"], false),
            (&["203.0.113.7"], false),
            (&[], false),
        ] {
            let found = is_local_by("shop.test", answers(addresses)).await;
            assert_eq!(found, local, "{addresses:?}");
        }
        let fails = async |_: &str| Err(std::io::Error::other("no such name"));
        assert!(!is_local_by("shop.test", fails).await);
        let hangs = async |_: &str| std::future::pending().await;
        assert!(!is_local_by("shop.test", hangs).await);
    }
}
