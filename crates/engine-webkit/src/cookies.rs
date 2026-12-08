use std::cell::Cell;
use std::collections::HashMap;
use std::ptr::NonNull;
use std::time::{SystemTime, UNIX_EPOCH};

use block2::RcBlock;
use clast_browser_engine::{Cookie, CookieCopy, CookieKey, EngineError, Result};
use objc2::{rc::Retained, runtime::AnyObject};
use objc2_foundation::{
    NSArray, NSDate, NSDictionary, NSHTTPCookie, NSHTTPCookieDiscard, NSHTTPCookieDomain,
    NSHTTPCookieExpires, NSHTTPCookieName, NSHTTPCookiePath, NSHTTPCookieSameSitePolicy,
    NSHTTPCookieSecure, NSHTTPCookieValue, NSString, ns_string,
};
use objc2_web_kit::WKWebsiteDataStore;
use tokio::sync::oneshot;

use crate::{StoreId, lifecycle};

pub enum SameSite {
    None,
    Lax,
    Strict,
}

pub struct StoreCookie {
    pub name: String,
    pub value: String,
    /// A leading dot includes subdomains.
    pub domain: String,
    pub path: String,
    /// An absent expiration makes this a session cookie.
    pub expires: Option<SystemTime>,
    pub secure: bool,
    pub http_only: bool,
    pub same_site: Option<SameSite>,
}

/// Writes to the named persistent store, returning how many cookies WebKit kept.
/// Wait for this inside a Tokio runtime, with AppKit running on the main thread.
pub async fn write_cookies(store: StoreId, cookies: Vec<StoreCookie>) -> Result<usize> {
    if !lifecycle::persistent_stores() {
        return Err(EngineError::Engine(
            "Persistent WebKit stores need macOS 14 or later.".into(),
        ));
    }
    lifecycle::request("import cookies", move |mtm, reply| {
        let mut expected = HashMap::new();
        for cookie in &cookies {
            if let Some(native) = native_cookie(cookie) {
                expected.insert(key(&native), native);
            }
        }
        if expected.is_empty() {
            let _ = reply.send(Ok(0));
            return;
        }
        // SAFETY: called on AppKit, from macOS 14, using a non-zero identifier.
        let data = unsafe { WKWebsiteDataStore::dataStoreForIdentifier(&store.uuid(), mtm) };
        // SAFETY: the store is accessed on AppKit.
        let store = unsafe { data.httpCookieStore() };
        let cookies = expected.values().cloned().collect::<Vec<_>>();
        // The blocks hold the data store, not just its cookie store: a cookie
        // store alone lets the data store go when its last window closes.
        let done = {
            let data = data.clone();
            let result = Cell::new(Some((expected, reply)));
            RcBlock::new(move || {
                if let Some((expected, reply)) = result.take() {
                    confirm(data.clone(), expected, reply);
                }
            })
        };
        // SAFETY: all calls and completions run on AppKit. The block owns
        // the store and cookies until the final completion reads them back.
        unsafe {
            if objc2::available!(macos = 26.0) {
                let batch = NSArray::from_retained_slice(&cookies);
                store.setCookies_completionHandler(&batch, Some(&done));
            } else {
                let remaining = Cell::new(cookies.len());
                let each = RcBlock::new(move || {
                    let left = remaining.get() - 1;
                    remaining.set(left);
                    if left == 0 {
                        done.call(());
                    }
                });
                for cookie in cookies {
                    store.setCookie_completionHandler(&cookie, Some(&each));
                }
            }
        }
    })
    .await
}

/// Reads the cookies of the named persistent store whose domain `keep`
/// accepts. Partitioned cookies are left out, and so is any whose value
/// WebKit cannot report. Wait for this inside a Tokio runtime, with AppKit
/// running on the main thread.
pub async fn read_cookies(
    store: StoreId,
    keep: impl Fn(&str) -> bool + Send + 'static,
) -> Result<Vec<StoreCookie>> {
    if !lifecycle::persistent_stores() {
        return Err(EngineError::Engine(
            "Persistent WebKit stores need macOS 14 or later.".into(),
        ));
    }
    lifecycle::request("read cookies", move |mtm, reply| {
        // SAFETY: called on AppKit, from macOS 14, using a non-zero identifier.
        let data = unsafe { WKWebsiteDataStore::dataStoreForIdentifier(&store.uuid(), mtm) };
        // SAFETY: the store is accessed on AppKit.
        let cookies = unsafe { data.httpCookieStore() };
        let reply = Cell::new(Some(reply));
        let done = {
            let data = data.clone();
            RcBlock::new(move |actual: NonNull<NSArray<NSHTTPCookie>>| {
                let _data = &data;
                let Some(reply) = reply.take() else { return };
                // SAFETY: the array is live for this WebKit callback.
                let actual = unsafe { actual.as_ref() };
                let kept = actual
                    .to_vec()
                    .iter()
                    .filter(|cookie| keep(&cookie.domain().to_string()) && !is_partitioned(cookie))
                    .map(|cookie| store_cookie(cookie))
                    .collect();
                let _ = reply.send(Ok(kept));
            })
        };
        // SAFETY: called on AppKit; the block owns the data store.
        unsafe { cookies.getAllCookies(&done) };
    })
    .await
}

/// Writes `cookies` into the named persistent store and reads them back, as
/// [`Context::copy_cookies`](clast_browser_engine::Context::copy_cookies)
/// does. Wait for it as for [`write_cookies`].
pub async fn copy_cookies(store: StoreId, cookies: &[Cookie]) -> Result<CookieCopy> {
    let before = held(store).await?;
    let cookies: Vec<Cookie> = cookies.iter().map(canonical).collect();
    write_cookies(store, cookies.iter().map(to_store).collect()).await?;
    let (copy, strays) = read_back(&before, &cookies, &held(store).await?);
    if !strays.is_empty() {
        delete_cookies(store, &strays).await?;
    }
    Ok(copy)
}

/// What writing `given` over the cookies `before` left as `held`, and which
/// cookies to delete again: a refused one whose key holds anything but what
/// it held before. That may be the sign-in as a page just renewed it, which
/// no approval would own.
fn read_back(before: &[Cookie], given: &[Cookie], held: &[Cookie]) -> (CookieCopy, Vec<CookieKey>) {
    let mut copy = CookieCopy::default();
    let mut strays = Vec::new();
    for cookie in given {
        let key = cookie.key();
        if held.contains(cookie) {
            copy.copied.push(key);
            continue;
        }
        copy.refused.push(cookie.name.clone());
        if held.iter().any(|c| c.key() == key && !before.contains(c)) {
            strays.push(key);
        }
    }
    // Of two given under one key, the last write is kept.
    strays.retain(|key| !copy.copied.contains(key));
    (copy, strays)
}

/// How often a delete is tried: a page's response may set the cookie again
/// between the delete and the read-back.
const DELETE_TRIES: usize = 3;

/// Deletes the cookies under `keys` from the named persistent store, whatever
/// their value, and fails when one is still there after. Wait for it as for
/// [`write_cookies`].
pub async fn delete_cookies(store: StoreId, keys: &[CookieKey]) -> Result<()> {
    if !lifecycle::persistent_stores() {
        return Err(EngineError::Engine(
            "Persistent WebKit stores need macOS 14 or later.".into(),
        ));
    }
    for _ in 0..DELETE_TRIES {
        delete_once(store, keys).await?;
        if !held(store).await?.iter().any(|c| keys.contains(&c.key())) {
            return Ok(());
        }
    }
    Err(EngineError::Engine("WebKit kept a deleted cookie".into()))
}

async fn delete_once(store: StoreId, keys: &[CookieKey]) -> Result<()> {
    let doomed = keys.to_vec();
    lifecycle::request("delete cookies", move |mtm, reply| {
        // SAFETY: called on AppKit, from macOS 14, using a non-zero identifier.
        let data = unsafe { WKWebsiteDataStore::dataStoreForIdentifier(&store.uuid(), mtm) };
        // SAFETY: the store is accessed on AppKit.
        let cookies = unsafe { data.httpCookieStore() };
        let reply = Cell::new(Some(reply));
        let found = RcBlock::new(move |actual: NonNull<NSArray<NSHTTPCookie>>| {
            let Some(reply) = reply.take() else { return };
            // SAFETY: the array is live for this WebKit callback.
            let mut actual = unsafe { actual.as_ref() }.to_vec();
            actual.retain(|c| !is_partitioned(c) && doomed.contains(&cookie_key(c)));
            if actual.is_empty() {
                let _ = reply.send(Ok(()));
                return;
            }
            let (left, reply) = (Cell::new(actual.len()), Cell::new(Some(reply)));
            let each = {
                let data = data.clone();
                RcBlock::new(move || {
                    let _data = &data;
                    left.set(left.get() - 1);
                    if left.get() == 0
                        && let Some(reply) = reply.take()
                    {
                        let _ = reply.send(Ok(()));
                    }
                })
            };
            // SAFETY: WebKit calls back on AppKit; the block owns the store.
            unsafe {
                let cookies = data.httpCookieStore();
                for cookie in &actual {
                    cookies.deleteCookie_completionHandler(cookie, Some(&each));
                }
            }
        });
        // SAFETY: called on AppKit; the block owns the data store.
        unsafe { cookies.getAllCookies(&found) };
    })
    .await
}

/// Whether this macOS has the named persistent stores cookies are copied to.
pub fn persistent_stores() -> bool {
    lifecycle::persistent_stores()
}

async fn held(store: StoreId) -> Result<Vec<Cookie>> {
    let cookies = read_cookies(store, |_| true).await?;
    Ok(cookies.into_iter().map(from_store).collect())
}

/// `cookie` as [`read_cookies`] reports it once stored: WebKit does not tell
/// an absent policy from `SameSite=None`, which only a secure cookie keeps.
fn canonical(cookie: &Cookie) -> Cookie {
    use clast_browser_engine::SameSite;
    let mut cookie = cookie.clone();
    cookie.domain.make_ascii_lowercase();
    if cookie.secure {
        cookie.same_site = cookie.same_site.or(Some(SameSite::None));
    }
    cookie
}

fn cookie_key(cookie: &NSHTTPCookie) -> CookieKey {
    let (name, domain, path) = key(cookie);
    CookieKey::new(&name, &domain, &path)
}

fn to_store(cookie: &Cookie) -> StoreCookie {
    use clast_browser_engine::SameSite as Policy;
    StoreCookie {
        name: cookie.name.clone(),
        value: cookie.value.clone(),
        domain: cookie.domain.clone(),
        path: cookie.path.clone(),
        // One from before 1970 is as expired as one from then.
        expires: cookie.expires.map(|at| {
            UNIX_EPOCH + std::time::Duration::from_secs(u64::try_from(at).unwrap_or_default())
        }),
        secure: cookie.secure,
        http_only: cookie.http_only,
        same_site: cookie.same_site.map(|policy| match policy {
            Policy::None => SameSite::None,
            Policy::Lax => SameSite::Lax,
            Policy::Strict => SameSite::Strict,
        }),
    }
}

fn from_store(cookie: StoreCookie) -> Cookie {
    use clast_browser_engine::SameSite as Policy;
    Cookie {
        name: cookie.name,
        value: cookie.value,
        domain: cookie.domain,
        path: cookie.path,
        expires: cookie
            .expires
            .and_then(|at| at.duration_since(UNIX_EPOCH).ok())
            .and_then(|since| i64::try_from(since.as_secs()).ok()),
        secure: cookie.secure,
        http_only: cookie.http_only,
        same_site: cookie.same_site.map(|policy| match policy {
            SameSite::None => Policy::None,
            SameSite::Lax => Policy::Lax,
            SameSite::Strict => Policy::Strict,
        }),
    }
}

/// A cookie with a partition key, which has no place in a sign-in.
fn is_partitioned(cookie: &NSHTTPCookie) -> bool {
    cookie.properties().is_some_and(|properties| {
        properties
            .allKeys()
            .to_vec()
            .iter()
            .any(|key| key.to_string().to_ascii_lowercase().contains("partition"))
    })
}

fn store_cookie(cookie: &NSHTTPCookie) -> StoreCookie {
    let secure = cookie.isSecure();
    StoreCookie {
        name: cookie.name().to_string(),
        value: cookie.value().to_string(),
        domain: cookie.domain().to_string(),
        path: cookie.path().to_string(),
        expires: expiry_seconds(cookie)
            .filter(|_| !cookie.isSessionOnly())
            .and_then(|seconds| u64::try_from(seconds).ok())
            .map(|seconds| UNIX_EPOCH + std::time::Duration::from_secs(seconds)),
        secure,
        http_only: cookie.isHTTPOnly(),
        // WebKit reports an absent policy as "none". Browsers refuse an
        // insecure SameSite=None, so only a secure cookie keeps it.
        same_site: cookie
            .sameSitePolicy()
            .and_then(|policy| match policy.to_string().as_str() {
                "lax" => Some(SameSite::Lax),
                "strict" => Some(SameSite::Strict),
                "none" if secure => Some(SameSite::None),
                _ => None,
            }),
    }
}

fn native_cookie(cookie: &StoreCookie) -> Option<Retained<NSHTTPCookie>> {
    let name = NSString::from_str(&cookie.name);
    let value = NSString::from_str(&cookie.value);
    let domain = NSString::from_str(&cookie.domain);
    let path = NSString::from_str(&cookie.path);
    let yes = NSString::from_str("TRUE");
    let http_only = NSString::from_str("HttpOnly");
    let same_site = match cookie.same_site {
        None => None,
        Some(SameSite::None) => Some(ns_string!("none")),
        Some(SameSite::Lax) => Some(ns_string!("lax")),
        Some(SameSite::Strict) => Some(ns_string!("strict")),
    };
    let expires = match cookie.expires {
        Some(expires) if expires <= SystemTime::now() => return None,
        Some(expires) => {
            let seconds = expires.duration_since(UNIX_EPOCH).ok()?.as_secs_f64();
            Some(NSDate::dateWithTimeIntervalSince1970(seconds))
        }
        None => None,
    };
    // SAFETY: Foundation exports these immutable strings.
    let (mut keys, mut values): (Vec<&NSString>, Vec<&AnyObject>) = unsafe {
        (
            vec![
                NSHTTPCookieName,
                NSHTTPCookieValue,
                NSHTTPCookieDomain,
                NSHTTPCookiePath,
            ],
            vec![&*name, &*value, &*domain, &*path],
        )
    };
    if let Some(expires) = &expires {
        keys.push(unsafe { NSHTTPCookieExpires });
        values.push(&**expires);
    } else {
        keys.push(unsafe { NSHTTPCookieDiscard });
        values.push(&*yes);
    }
    if cookie.secure {
        keys.push(unsafe { NSHTTPCookieSecure });
        values.push(&*yes);
    }
    if cookie.http_only {
        keys.push(&http_only);
        values.push(&*yes);
    }
    if let Some(same_site) = same_site {
        keys.push(unsafe { NSHTTPCookieSameSitePolicy });
        values.push(same_site);
    }
    let properties = NSDictionary::from_slices(&keys, &values);
    // SAFETY: properties have the documented string keys and value types.
    let native = unsafe { NSHTTPCookie::cookieWithProperties(&properties) }?;
    (native.name() == name
        && native.value() == value
        && native.domain() == domain
        && native.path() == path
        && native.isSecure() == cookie.secure
        && native.isHTTPOnly() == cookie.http_only
        && native.isSessionOnly() == expires.is_none()
        && native.sameSitePolicy().as_deref() == same_site)
        .then_some(native)
}

fn key(cookie: &NSHTTPCookie) -> (String, String, String) {
    (
        cookie.name().to_string(),
        cookie.domain().to_string(),
        cookie.path().to_string(),
    )
}

fn confirm(
    data: Retained<WKWebsiteDataStore>,
    expected: HashMap<(String, String, String), Retained<NSHTTPCookie>>,
    reply: oneshot::Sender<Result<usize>>,
) {
    // SAFETY: the store is accessed on AppKit.
    let store = unsafe { data.httpCookieStore() };
    let result = Cell::new(Some((expected, reply)));
    let done = RcBlock::new(move |actual: NonNull<NSArray<NSHTTPCookie>>| {
        let _data = &data;
        let Some((mut expected, reply)) = result.take() else {
            return;
        };
        // SAFETY: the array is live for this WebKit callback.
        let actual = unsafe { actual.as_ref() };
        let mut imported = 0;
        for cookie in actual.to_vec() {
            let key = key(&cookie);
            if let Some(wanted) = expected.get(&key)
                && cookie.value() == wanted.value()
                && cookie.isSecure() == wanted.isSecure()
                && cookie.isHTTPOnly() == wanted.isHTTPOnly()
                && cookie.isSessionOnly() == wanted.isSessionOnly()
                && same_site_policy(&cookie) == same_site_policy(wanted)
                && expiry_seconds(&cookie) == expiry_seconds(wanted)
            {
                imported += 1;
                expected.remove(&key);
            }
        }
        let _ = reply.send(Ok(imported));
    });
    // SAFETY: called on AppKit after the write completions.
    unsafe { store.getAllCookies(&done) };
}

fn same_site_policy(cookie: &NSHTTPCookie) -> Option<Retained<NSString>> {
    // WebKit returns the default policy as "none" even when Foundation
    // constructed the cookie with an absent policy.
    cookie
        .sameSitePolicy()
        .filter(|policy| &**policy != ns_string!("none"))
}

fn expiry_seconds(cookie: &NSHTTPCookie) -> Option<i64> {
    cookie
        .expiresDate()
        .map(|date| date.timeIntervalSince1970().floor() as i64)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cookie(name: &str, value: &str) -> Cookie {
        Cookie {
            name: name.into(),
            value: value.into(),
            domain: "a.test".into(),
            path: "/".into(),
            expires: None,
            secure: false,
            http_only: false,
            same_site: None,
        }
    }

    #[test]
    fn a_refused_cookie_leaves_only_what_was_there_before() {
        let before = [cookie("kept", "own"), cookie("renewed", "anonymous")];
        let given = [
            cookie("copied", "mine"),
            cookie("kept", "mine"),
            cookie("renewed", "mine"),
            cookie("altered", "mine"),
            cookie("twice", "first"),
            cookie("twice", "last"),
        ];
        let held = [
            cookie("copied", "mine"),
            cookie("kept", "own"),
            cookie("renewed", "mine-2"),
            cookie("altered", "min"),
            cookie("twice", "last"),
        ];
        let (copy, strays) = read_back(&before, &given, &held);
        let names = |keys: &[CookieKey]| keys.iter().map(|k| k.name.clone()).collect::<Vec<_>>();
        assert_eq!(names(&copy.copied), ["copied", "twice"]);
        assert_eq!(copy.refused, ["kept", "renewed", "altered", "twice"]);
        assert_eq!(names(&strays), ["renewed", "altered"]);
    }
}
