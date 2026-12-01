//! The app as the service's profile host (#94). It registers once with the
//! owner token and stays registered for its connection's lifetime, with or
//! without a window, so the menu-bar-only app holds the role too. The
//! service names the persistent WebKit store of the person's profile in the
//! reply; every window the person opens keeps its cookies and site storage
//! there. Ending a workspace never deletes that store: [`is_profile_store`]
//! guards the removal path.
//!
//! The store needs macOS 14. Before it the role is not taken and the Settings
//! view says why ([`crate::settings::profile_description`]).

use std::path::Path;
use std::sync::{Arc, Mutex};

use clast_browser_import::{Browser, Cookie, KeySource, SameSite as SourceSameSite, cookies};
use clast_browser_sdk::Endpoint;
use clast_browser_view::{SameSite, StoreCookie, StoreId, write_cookies};
use tokio::runtime::Handle;

use super::site_signin;

/// The profile store while this app is the registered host.
static STORE: Mutex<Option<String>> = Mutex::new(None);

/// One attach at a time, so two callers never race for the role.
static ATTACHING: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());
static IMPORTING: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

/// Whether this macOS has persistent stores by identifier, which the
/// profile needs.
pub(super) fn available() -> bool {
    objc2::available!(macos = 14.0)
}

fn registered() -> Option<String> {
    STORE.lock().unwrap_or_else(|e| e.into_inner()).clone()
}

pub(super) fn import_store() -> Result<StoreId, &'static str> {
    if !available() {
        return Err("Import needs macOS 14 or later.");
    }
    registered()
        .and_then(|store| StoreId::parse(&store))
        .ok_or("Import is available in the browser app that hosts your profile.")
}

pub(super) async fn import_cookies(
    store: StoreId,
    browser: Browser,
    directory: impl AsRef<Path> + Send + 'static,
    keys: Arc<dyn KeySource + Send + Sync>,
    site: Option<String>,
) -> Result<String, String> {
    let _importing = IMPORTING
        .try_lock()
        .map_err(|_| "A cookie import is already running.")?;
    if import_store()? != store {
        return Err("The profile changed during import. Try again.".into());
    }
    let read = tokio::task::spawn_blocking(move || {
        cookies(browser, directory.as_ref(), &*keys, site.as_deref())
    })
    .await
    .map_err(|_| "Could not read the browser profile.")?
    .map_err(|error| error.to_string())?;
    if import_store()? != store {
        return Err("The profile changed during import. Try again.".into());
    }
    // Chrome keeps expired rows until it purges them; WebKit would drop them.
    let now = std::time::SystemTime::now();
    let (live, expired): (Vec<_>, Vec<_>) = read
        .items
        .into_iter()
        .partition(|cookie| cookie.expires.is_none_or(|expires| expires > now));
    let count = live.len();
    let newest = newest_per_key(live.into_iter().map(store_cookie));
    let duplicates = count - newest.len();
    let unique = newest.len();
    let imported = write_cookies(store, newest)
        .await
        .map_err(|error| error.to_string())?;
    Ok(crate::settings::import_summary(
        imported,
        None,
        &read.skipped,
        &[
            (expired.len(), "expired"),
            (duplicates, "duplicate"),
            (unique - imported, "WebKit could not keep"),
        ],
    ))
}

/// Rows differing only in source scheme or port share WebKit's (name,
/// domain, path) key. Rows come oldest first, so the newest one wins.
fn newest_per_key(cookies: impl IntoIterator<Item = StoreCookie>) -> Vec<StoreCookie> {
    let mut newest = std::collections::HashMap::new();
    for cookie in cookies {
        let key = (
            cookie.name.clone(),
            cookie.domain.clone(),
            cookie.path.clone(),
        );
        newest.insert(key, cookie);
    }
    newest.into_values().collect()
}

fn store_cookie(cookie: Cookie) -> StoreCookie {
    StoreCookie {
        name: cookie.name,
        value: cookie.value,
        domain: if cookie.host_only {
            cookie.domain
        } else {
            format!(".{}", cookie.domain)
        },
        path: cookie.path,
        expires: cookie.expires,
        secure: cookie.secure,
        http_only: cookie.http_only,
        same_site: match cookie.same_site {
            // Chromium enforces an unspecified policy as Lax; WebKit would
            // treat an absent one as None.
            SourceSameSite::Unspecified => Some(SameSite::Lax),
            SourceSameSite::None => Some(SameSite::None),
            SourceSameSite::Lax => Some(SameSite::Lax),
            SourceSameSite::Strict => Some(SameSite::Strict),
        },
    }
}

/// The profile store the next window uses: registers this app as the
/// profile host first when it is not yet. `None` before macOS 14, or when
/// the service has another profile host (a second shell, for one) or cannot
/// be reached; the window then keeps a store of its own, as before.
pub(super) async fn store(endpoint: &Endpoint) -> Option<StoreId> {
    if !available() {
        return None;
    }
    let _one = ATTACHING.lock().await;
    if let Some(store) = registered() {
        return StoreId::parse(&store);
    }
    let host = match endpoint.attach_profile().await {
        Ok(host) => host,
        Err(error) => {
            if error.code() != Some(clast_browser_sdk::ErrorCode::HostTaken) {
                eprintln!("clast-browser-shell: cannot register the profile host: {error}");
            }
            return None;
        }
    };
    let store = host.store().to_owned();
    let id = StoreId::parse(&store)?;
    *STORE.lock().unwrap_or_else(|e| e.into_inner()) = Some(store);
    // The registration lasts as long as this task holds the connection.
    tokio::spawn(async move {
        site_signin::serve(host, id).await;
        *STORE.lock().unwrap_or_else(|e| e.into_inner()) = None;
    });
    Some(id)
}

/// Registers in the background when this app is not the profile host yet:
/// at start, and again on each poll, which finds a service that started
/// later or restarted.
pub(super) fn keep(runtime: &Handle, endpoint: Result<Endpoint, clast_browser_sdk::Error>) {
    if !available() || registered().is_some() {
        return;
    }
    let Ok(endpoint) = endpoint else { return };
    runtime.spawn(async move {
        let _ = tokio::time::timeout(std::time::Duration::from_secs(5), store(&endpoint)).await;
    });
}

/// Whether `store` is the profile's, which only the person's "Clear
/// browsing data" removes.
pub(super) fn is_profile_store(store: &StoreId) -> bool {
    registered()
        .and_then(|profile| StoreId::parse(&profile))
        .is_some_and(|profile| profile == *store)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_newest_row_wins_for_one_name_domain_and_path() {
        let cookie = |value: &str, path: &str| StoreCookie {
            name: "sid".into(),
            value: value.into(),
            domain: ".example.com".into(),
            path: path.into(),
            expires: None,
            secure: true,
            http_only: true,
            same_site: Some(SameSite::Lax),
        };
        let mut kept = newest_per_key([
            cookie("old", "/"),
            cookie("other", "/a"),
            cookie("new", "/"),
        ])
        .into_iter()
        .map(|cookie| (cookie.path, cookie.value))
        .collect::<Vec<_>>();
        kept.sort();
        assert_eq!(
            kept,
            [("/".into(), "new".into()), ("/a".into(), "other".into())]
        );
    }

    #[test]
    fn only_the_registered_profile_store_is_the_profiles() {
        let profile = "0f".repeat(16);
        *STORE.lock().unwrap() = Some(profile.clone());
        assert!(is_profile_store(&StoreId::parse(&profile).unwrap()));
        assert!(!is_profile_store(
            &StoreId::parse(&"1e".repeat(16)).unwrap()
        ));
        *STORE.lock().unwrap() = None;
        assert!(!is_profile_store(&StoreId::parse(&profile).unwrap()));
    }
}
