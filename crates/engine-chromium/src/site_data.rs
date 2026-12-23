//! A context's cookies across an engine sleep (#25), so a session stays
//! signed in when Chromium exits and comes back.
//!
//! A session's browser keeps its site data in a profile of its own (#48):
//! localStorage, IndexedDB, Cache Storage, persistent cookies and the
//! storage of third-party frames stay on disk across the sleep. What does
//! not is carried in memory: session cookies, which a browser drops when
//! it quits, from `Storage.getCookies` with the rest of the jar; and each
//! unloaded tab's sessionStorage, which its unload read
//! (`ChromiumContext::session_storage`). Cookies the service revokes while
//! the browser sleeps are deleted from the profile before any tab loads.

use std::sync::Arc;
use std::time::Duration;

use clast_browser_engine::{
    Cookie, CookieCopy, CookieKey, EngineError, Result, SameSite, SiteData,
};
use serde_json::{Value, json};

use crate::cdp::{Cdp, CdpError};
use crate::{engine, str_field};

/// How long one context's save or restore may take; a slower one fails,
/// and the browser stays awake (or the session asleep) until a later try
/// succeeds.
const SAVE_WITHIN: Duration = Duration::from_secs(30);

/// `scheme://host[:port]` of an http(s) URL; `None` for any other URL.
pub(crate) fn origin(url: &str) -> Option<String> {
    let (scheme, rest) = url.split_once("://")?;
    if !matches!(scheme, "http" | "https") {
        return None;
    }
    let authority = rest.split(['/', '?', '#']).next()?;
    let host = authority.rsplit('@').next()?;
    (!host.is_empty()).then(|| format!("{scheme}://{host}"))
}

/// Reads the context's cookies, within [`SAVE_WITHIN`]: the service holds
/// its locks meanwhile.
pub(crate) async fn save(cdp: &Arc<Cdp>, context: &str) -> Result<SiteData> {
    let read = cdp.call(
        None,
        "Storage.getCookies",
        json!({ "browserContextId": context }),
    );
    let reply = tokio::time::timeout(SAVE_WITHIN, read)
        .await
        .map_err(|_| EngineError::Timeout("saving cookies".into()))?
        .map_err(engine)?;
    let cookies = reply
        .get("cookies")
        .and_then(Value::as_array)
        .ok_or_else(|| EngineError::Engine("Storage.getCookies without cookies".into()))?
        .clone();
    Ok(SiteData {
        cookies,
        ..SiteData::default()
    })
}

/// Deletes the cookies revoked while the browser slept from `context`,
/// then writes the cookies [`save`] read. A cookie the browser refuses is
/// left out, so one bad entry cannot keep the session from waking on every
/// call after. Fails when a revoked cookie stays, when the browser went
/// away, or when the whole restore took longer than [`SAVE_WITHIN`]: the
/// caller keeps the saved copy for its next try.
pub(crate) async fn restore(cdp: &Arc<Cdp>, context: &str, data: &SiteData) -> Result<()> {
    tokio::time::timeout(SAVE_WITHIN, write(cdp, context, data))
        .await
        .map_err(|_| EngineError::Timeout("restoring cookies".into()))?
}

async fn write(cdp: &Arc<Cdp>, context: &str, data: &SiteData) -> Result<()> {
    if !data.revoked.is_empty() {
        delete(cdp, context, &data.revoked).await?;
    }
    // A refusal skips the entry; a browser that went away or stopped
    // answering fails the restore, so the saved copy is kept.
    let refused = |e: CdpError| {
        if e.exited || e.timed_out || cdp.exited() {
            Err(engine(e))
        } else {
            Ok(false)
        }
    };
    let set = |cookies: Vec<Value>| async move {
        let params = json!({ "cookies": cookies, "browserContextId": context });
        match cdp.call(None, "Storage.setCookies", params).await {
            Ok(_) => Ok(true),
            Err(e) => refused(e),
        }
    };
    let cookies: Vec<Value> = data.cookies.iter().filter_map(cookie_param).collect();
    // Chromium refuses the whole list for one invalid cookie, and some
    // cookies only without their source scheme and port.
    if !cookies.is_empty() && !set(cookies.clone()).await? {
        for mut cookie in cookies {
            if !set(vec![cookie.clone()]).await? {
                if let Some(c) = cookie.as_object_mut() {
                    c.remove("sourceScheme");
                    c.remove("sourcePort");
                }
                set(vec![cookie]).await?;
            }
        }
    }
    Ok(())
}

/// The `Network.CookieParam` that sets `cookie` (a `Network.Cookie`) again.
/// A host-only cookie is set by URL, since a `domain` would widen it to
/// subdomains; an `https` URL would make it `Secure`, so only a secure one
/// gets one. The source scheme and port are kept; where Chromium refuses
/// them (a partitioned `Secure` cookie from a non-secure source), [`restore`]
/// tries again without them.
fn cookie_param(cookie: &Value) -> Option<Value> {
    let domain = cookie.get("domain")?.as_str()?;
    let secure = cookie.get("secure").and_then(Value::as_bool) == Some(true);
    let mut param = json!({
        "name": cookie.get("name")?,
        "value": cookie.get("value")?,
        "path": cookie.get("path")?,
        "secure": secure,
        "httpOnly": cookie.get("httpOnly").cloned().unwrap_or(json!(false)),
    });
    if domain.starts_with('.') {
        param["domain"] = json!(domain);
    } else {
        let scheme = if secure { "https" } else { "http" };
        let path = cookie.get("path")?.as_str()?;
        param["url"] = json!(format!("{scheme}://{domain}{path}"));
    }
    if cookie.get("session").and_then(Value::as_bool) != Some(true) {
        param["expires"] = cookie.get("expires")?.clone();
    }
    for key in [
        "sameSite",
        "priority",
        "partitionKey",
        "sourceScheme",
        "sourcePort",
    ] {
        if let Some(v) = cookie.get(key) {
            param[key] = v.clone();
        }
    }
    Some(param)
}

/// The longest a cookie may last from when it is set: RFC 6265bis caps an
/// expiry there, and Chromium keeps it.
const MAX_COOKIE_LIFE: i64 = 400 * 24 * 60 * 60;

/// Writes `cookies` into `context` one at a time, so one Chromium refuses
/// costs only itself, then reads them back ([`Context::copy_cookies`]).
/// Each is written and compared as Chromium stores it ([`canonical`]).
/// A refused cookie that left one under a key the context did not have
/// before (Chromium took the write in another form) is deleted again;
/// a key the context had keeps its cookie.
///
/// [`Context::copy_cookies`]: clast_browser_engine::Context::copy_cookies
pub(crate) async fn copy(cdp: &Arc<Cdp>, context: &str, cookies: &[Cookie]) -> Result<CookieCopy> {
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs() as i64);
    let before: Vec<CookieKey> = unpartitioned(cdp, context)
        .await?
        .iter()
        .map(Cookie::key)
        .collect();
    let mut written = Vec::new();
    for cookie in cookies {
        let cookie = canonical(cookie, now);
        let set = set_cookie(cdp, context, write_param(&cookie)).await?;
        written.push(set.then_some(cookie));
    }
    let held = unpartitioned(cdp, context).await?;
    let mut copy = CookieCopy::default();
    for (cookie, given) in written.iter().zip(cookies) {
        match cookie {
            Some(c) if held.contains(c) => copy.copied.push(c.key()),
            _ => copy.refused.push(given.name.clone()),
        }
    }
    let strays: Vec<CookieKey> = held
        .iter()
        .map(Cookie::key)
        .filter(|k| copy.refused.contains(&k.name))
        .filter(|k| !before.contains(k) && !copy.copied.contains(k))
        .collect();
    if !strays.is_empty() {
        delete(cdp, context, &strays).await?;
    }
    Ok(copy)
}

/// `cookie` as Chromium stores it: a lowercase domain, an empty path as
/// `/`, and an expiry past [`MAX_COOKIE_LIFE`] from `now` as that cap.
fn canonical(cookie: &Cookie, now: i64) -> Cookie {
    let mut cookie = cookie.clone();
    cookie.domain.make_ascii_lowercase();
    if cookie.path.is_empty() {
        cookie.path = "/".into();
    }
    cookie.expires = cookie.expires.map(|e| e.min(now + MAX_COOKIE_LIFE));
    cookie
}

/// Deletes the unpartitioned cookies under `keys` from `context`: an
/// expired cookie written under a key replaces the one there. It is
/// `Secure`, from an `https` source, and `HttpOnly`, and a host-only one
/// names no domain, so it meets every name prefix's rules (`__Secure-`,
/// `__Host-`, `__Http-`, `__Host-Http-`) and may replace any cookie. Fails
/// when a read back still finds one.
pub(crate) async fn delete(cdp: &Arc<Cdp>, context: &str, keys: &[CookieKey]) -> Result<()> {
    for key in keys {
        let mut param = json!({
            "name": key.name, "value": "", "path": key.path, "secure": true,
            "httpOnly": true, "expires": 1,
        });
        if key.host_only {
            param["url"] = json!(format!("https://{}{}", key.domain, key.path));
        } else {
            param["domain"] = json!(format!(".{}", key.domain));
        }
        set_cookie(cdp, context, param).await?;
    }
    let held = unpartitioned(cdp, context).await?;
    match held.iter().find(|c| keys.contains(&c.key())) {
        Some(c) => Err(EngineError::Engine(format!(
            "cookie {} of {} is still there after its delete",
            c.name, c.domain
        ))),
        None => Ok(()),
    }
}

/// Drops the unpartitioned cookies under `keys` from site data [`save`]
/// read, and has [`restore`] delete them from the profile.
pub(crate) fn forget(data: &mut SiteData, keys: &[CookieKey]) {
    data.cookies.retain(|c| {
        let owned = read_cookie(c).is_some_and(|c| keys.contains(&c.key()));
        c.get("partitionKey").is_some() || !owned
    });
    for key in keys {
        if !data.revoked.contains(key) {
            data.revoked.push(key.clone());
        }
    }
}

/// Sets one cookie; false when Chromium refused it. Fails only when the
/// browser went away or stopped answering.
pub(crate) async fn set_cookie(cdp: &Arc<Cdp>, context: &str, cookie: Value) -> Result<bool> {
    let params = json!({ "cookies": [cookie], "browserContextId": context });
    match cdp.call(None, "Storage.setCookies", params).await {
        Ok(_) => Ok(true),
        Err(e) if e.exited || e.timed_out || cdp.exited() => Err(engine(e)),
        Err(_) => Ok(false),
    }
}

/// Whether a cookie can be for `domain` and all hosts under it. For a public
/// suffix such as `co.uk` Chromium makes one for that very host instead, so
/// this asks in a context of its own.
pub(crate) async fn may_share(cdp: &Arc<Cdp>, domain: &str) -> Result<bool> {
    let made = cdp.call(
        None,
        "Target.createBrowserContext",
        json!({ "disposeOnDetach": true }),
    );
    let made = made.await.map_err(engine)?;
    let context = str_field(&made, "browserContextId")?;
    let domain = format!(".{domain}");
    let probe = json!({ "name": "probe", "value": "", "domain": domain, "path": "/" });
    let held = async {
        set_cookie(cdp, &context, probe).await?;
        unpartitioned(cdp, &context).await
    }
    .await;
    let gone = json!({ "browserContextId": context });
    cdp.send_and_forget(None, "Target.disposeBrowserContext", gone);
    Ok(held?.iter().any(|c| c.domain == domain))
}

/// The context's unpartitioned cookies.
async fn unpartitioned(cdp: &Arc<Cdp>, context: &str) -> Result<Vec<Cookie>> {
    let reply = cdp
        .call(
            None,
            "Storage.getCookies",
            json!({ "browserContextId": context }),
        )
        .await
        .map_err(engine)?;
    let cookies = reply
        .get("cookies")
        .and_then(Value::as_array)
        .ok_or_else(|| EngineError::Engine("Storage.getCookies without cookies".into()))?;
    Ok(cookies
        .iter()
        .filter(|c| c.get("partitionKey").is_none())
        .filter_map(read_cookie)
        .collect())
}

/// The `Network.CookieParam` that writes `cookie`: a host-only cookie by
/// URL, as [`cookie_param`] does.
fn write_param(cookie: &Cookie) -> Value {
    let mut param = json!({
        "name": cookie.name,
        "value": cookie.value,
        "path": cookie.path,
        "secure": cookie.secure,
        "httpOnly": cookie.http_only,
    });
    if cookie.domain.starts_with('.') {
        param["domain"] = json!(cookie.domain);
    } else {
        let scheme = if cookie.secure { "https" } else { "http" };
        param["url"] = json!(format!("{scheme}://{}{}", cookie.domain, cookie.path));
    }
    if let Some(expires) = cookie.expires {
        param["expires"] = json!(expires);
    }
    if let Some(same_site) = cookie.same_site {
        param["sameSite"] = json!(match same_site {
            SameSite::Strict => "Strict",
            SameSite::Lax => "Lax",
            SameSite::None => "None",
        });
    }
    param
}

/// A `Network.Cookie` as a [`Cookie`], its expiry cut to the second.
fn read_cookie(cookie: &Value) -> Option<Cookie> {
    let text = |key: &str| cookie.get(key)?.as_str().map(str::to_owned);
    let flag = |key: &str| cookie.get(key).and_then(Value::as_bool) == Some(true);
    let expires = match flag("session") {
        true => None,
        false => Some(cookie.get("expires")?.as_f64()?.floor() as i64),
    };
    let same_site = match cookie.get("sameSite").and_then(Value::as_str) {
        Some("Strict") => Some(SameSite::Strict),
        Some("Lax") => Some(SameSite::Lax),
        Some("None") => Some(SameSite::None),
        _ => None,
    };
    Some(Cookie {
        name: text("name")?,
        value: text("value")?,
        domain: text("domain")?,
        path: text("path")?,
        expires,
        secure: flag("secure"),
        http_only: flag("httpOnly"),
        same_site,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn origins_are_http_and_https_only() {
        assert_eq!(
            origin("https://a.test/x?y#z").as_deref(),
            Some("https://a.test")
        );
        assert_eq!(
            origin("http://u:p@127.0.0.1:8080/").as_deref(),
            Some("http://127.0.0.1:8080")
        );
        assert_eq!(origin("about:blank"), None);
        assert_eq!(origin("data:text/html,x"), None);
        assert_eq!(origin("file:///tmp/x"), None);
    }

    #[test]
    fn forgetting_a_key_keeps_partitioned_cookies_and_other_keys() {
        let cookie = |domain: &str, partitioned: bool| {
            let mut c = json!({
                "name": "sid", "value": "1", "domain": domain, "path": "/",
                "expires": -1, "session": true, "secure": true, "httpOnly": false,
            });
            if partitioned {
                c["partitionKey"] = json!({ "topLevelSite": "https://b.test" });
            }
            c
        };
        let mut data = SiteData {
            cookies: vec![
                cookie("a.test", false),
                cookie("a.test", true),
                cookie(".a.test", false),
            ],
            ..SiteData::default()
        };
        let key = CookieKey {
            name: "sid".into(),
            domain: "a.test".into(),
            host_only: true,
            path: "/".into(),
        };
        forget(&mut data, std::slice::from_ref(&key));
        forget(&mut data, std::slice::from_ref(&key));
        assert_eq!(
            data.cookies,
            [cookie("a.test", true), cookie(".a.test", false)]
        );
        // The next browser deletes it from the profile, once.
        assert_eq!(data.revoked, [key]);
    }

    #[test]
    fn a_host_only_cookie_is_set_by_url_and_a_domain_cookie_by_domain() {
        let host_only = json!({
            "name": "a", "value": "1", "domain": "127.0.0.1", "path": "/p",
            "expires": -1, "session": true, "secure": false, "httpOnly": true,
            "sourceScheme": "NonSecure", "sourcePort": 4000, "size": 2,
        });
        let p = cookie_param(&host_only).unwrap();
        assert_eq!(p["url"], "http://127.0.0.1/p");
        assert!(p.get("domain").is_none() && p.get("expires").is_none());
        assert_eq!(p["sourcePort"], 4000);
        assert!(p.get("size").is_none());
        assert_eq!(p["httpOnly"], true);

        let domain = json!({
            "name": "b", "value": "2", "domain": ".a.test", "path": "/",
            "expires": 2e9, "session": false, "secure": true, "httpOnly": false,
            "sameSite": "None", "partitionKey": { "topLevelSite": "https://a.test", "hasCrossSiteAncestor": false },
            "sourceScheme": "Secure", "sourcePort": 443,
        });
        let p = cookie_param(&domain).unwrap();
        assert_eq!(
            (&p["sourceScheme"], &p["sourcePort"]),
            (&json!("Secure"), &json!(443))
        );
        assert_eq!(p["domain"], ".a.test");
        assert_eq!(p["expires"], 2e9);
        assert_eq!(p["partitionKey"]["topLevelSite"], "https://a.test");
        assert!(p.get("url").is_none());
    }
}
