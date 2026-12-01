//! A context's cookies and localStorage across an engine sleep (#25), so a
//! session stays signed in when Chromium exits and comes back.
//!
//! Cookies come from `Storage.getCookies` for the context, session and
//! partitioned cookies included. localStorage is only reachable from a frame
//! of its origin, so a scratch page in the context opens each origin with the
//! request answered by the engine itself (`Fetch.fulfillRequest`): no request
//! reaches the site and no page script runs. The origins are the ones the
//! context's tabs committed documents on, the latest [`MAX_ORIGINS`] of
//! them. Not carried: IndexedDB, Cache Storage, sessionStorage, and the
//! localStorage of third-party frames, which Chromium partitions by top-level
//! site. A per-session persistent profile would keep those, at one Chromium
//! process per session instead of one shared.

use std::sync::{Arc, Weak};
use std::time::Duration;

use clast_browser_engine::{
    Cookie, CookieCopy, CookieKey, EngineError, Result, SameSite, SiteData, TabEvent, TabEventKind,
    from_page_json,
};
use serde_json::{Value, json};
use tokio::sync::broadcast;

use crate::cdp::{Cdp, CdpError};
use crate::{engine, str_field};

/// Origins kept per context, most recent last; older ones lose their
/// localStorage across a sleep. Bounds the time a sleep spends saving.
const MAX_ORIGINS: usize = 256;

/// How long a scratch page waits for its fulfilled origin to commit.
const COMMIT_WITHIN: Duration = Duration::from_secs(5);

/// How long one context's save may take; a slower one fails, and the
/// browser stays awake until a later try succeeds.
const SAVE_WITHIN: Duration = Duration::from_secs(30);

/// The origins a context's tabs committed documents on, most recent last.
#[derive(Default)]
pub(crate) struct Origins(std::sync::Mutex<Vec<String>>);

impl Origins {
    pub(crate) fn note(&self, url: &str) {
        if let Some(origin) = origin(url) {
            let mut list = self.0.lock().unwrap_or_else(|e| e.into_inner());
            list.retain(|o| *o != origin);
            list.push(origin);
            if list.len() > MAX_ORIGINS {
                list.remove(0);
            }
        }
    }

    fn list(&self) -> Vec<String> {
        self.0.lock().unwrap_or_else(|e| e.into_inner()).clone()
    }
}

/// Notes the origin of every document the context's tabs commit, until the
/// context goes.
pub(crate) fn watch(mut events: broadcast::Receiver<TabEvent>, origins: Weak<Origins>) {
    tokio::spawn(async move {
        loop {
            let event = match events.recv().await {
                Ok(e) => e,
                Err(broadcast::error::RecvError::Lagged(_)) => continue,
                Err(broadcast::error::RecvError::Closed) => return,
            };
            let Some(origins) = origins.upgrade() else {
                return;
            };
            if let TabEventKind::NavigationCommitted { url, .. } = &event.kind {
                origins.note(url);
            }
        }
    });
}

/// `scheme://host[:port]` of an http(s) URL; `None` for any other URL.
fn origin(url: &str) -> Option<String> {
    let (scheme, rest) = url.split_once("://")?;
    if !matches!(scheme, "http" | "https") {
        return None;
    }
    let authority = rest.split(['/', '?', '#']).next()?;
    let host = authority.rsplit('@').next()?;
    (!host.is_empty()).then(|| format!("{scheme}://{host}"))
}

/// Reads the context's cookies and the localStorage of `extra` and every
/// origin it noted. Fails rather than leave out what it could not read,
/// and within [`SAVE_WITHIN`]: the service holds its locks meanwhile.
pub(crate) async fn save(
    cdp: &Arc<Cdp>,
    context: &str,
    origins: &Origins,
    extra: impl IntoIterator<Item = &str>,
) -> Result<SiteData> {
    for url in extra {
        origins.note(url);
    }
    tokio::time::timeout(SAVE_WITHIN, read(cdp, context, origins))
        .await
        .map_err(|_| EngineError::Timeout("saving cookies and storage".into()))?
}

async fn read(cdp: &Arc<Cdp>, context: &str, origins: &Origins) -> Result<SiteData> {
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
        .ok_or_else(|| EngineError::Engine("Storage.getCookies without cookies".into()))?
        .clone();
    let mut local_storage = Vec::new();
    let list = origins.list();
    if !list.is_empty() {
        let page = Scratch::open(cdp, context).await?;
        for origin in list {
            // By index: a key such as `length` is hidden from
            // `Object.entries` by the `Storage` member of that name.
            let expression = "JSON.stringify(Array.from({ length: localStorage.length }, \
                (_, i) => [localStorage.key(i), localStorage.getItem(localStorage.key(i))]))";
            let got = page.run_at(&origin, expression).await?;
            let items: Vec<(String, String)> = got
                .as_str()
                .and_then(|s| from_page_json(s).ok())
                .ok_or_else(|| {
                    EngineError::Engine(format!("unreadable localStorage of {origin}"))
                })?;
            if !items.is_empty() {
                local_storage.push((origin, items));
            }
        }
    }
    Ok(SiteData {
        cookies,
        local_storage,
    })
}

/// Writes what [`save`] read into `context`, a fresh one, and notes its
/// origins there so the next sleep carries them again. A cookie or origin
/// the browser refuses is left out, so one bad entry cannot keep the session
/// from waking on every call after. Fails only when the browser went away
/// or the whole restore took longer than [`SAVE_WITHIN`]: the caller keeps
/// the saved copy for its next try.
pub(crate) async fn restore(
    cdp: &Arc<Cdp>,
    context: &str,
    origins: &Origins,
    data: &SiteData,
) -> Result<()> {
    tokio::time::timeout(SAVE_WITHIN, write(cdp, context, origins, data))
        .await
        .map_err(|_| EngineError::Timeout("restoring cookies and storage".into()))?
}

async fn write(cdp: &Arc<Cdp>, context: &str, origins: &Origins, data: &SiteData) -> Result<()> {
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
    if data.local_storage.is_empty() {
        return Ok(());
    }
    let page = Scratch::open(cdp, context).await?;
    for (origin, items) in &data.local_storage {
        let items = serde_json::to_string(items).expect("serializable");
        let expression =
            format!("{items}.forEach(([k, v]) => localStorage.setItem(k, v)), \"done\"");
        match page.run_at(origin, &expression).await {
            Ok(_) => origins.note(origin),
            // Another error can hide an exit that came while it ran.
            Err(e @ (EngineError::Crashed(_) | EngineError::Timeout(_))) => return Err(e),
            Err(e) if cdp.exited() => return Err(e),
            Err(_) => {}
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
/// read.
pub(crate) fn forget(data: &mut SiteData, keys: &[CookieKey]) {
    data.cookies.retain(|c| {
        let owned = read_cookie(c).is_some_and(|c| keys.contains(&c.key()));
        c.get("partitionKey").is_some() || !owned
    });
}

/// Sets one cookie; false when Chromium refused it. Fails only when the
/// browser went away or stopped answering.
async fn set_cookie(cdp: &Arc<Cdp>, context: &str, cookie: Value) -> Result<bool> {
    let params = json!({ "cookies": [cookie], "browserContextId": context });
    match cdp.call(None, "Storage.setCookies", params).await {
        Ok(_) => Ok(true),
        Err(e) if e.exited || e.timed_out || cdp.exited() => Err(engine(e)),
        Err(_) => Ok(false),
    }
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

/// A page in the context, never registered as a tab, whose navigations the
/// engine answers itself with an empty document. Closed when dropped.
struct Scratch {
    cdp: Arc<Cdp>,
    target: String,
    session: String,
}

impl Scratch {
    async fn open(cdp: &Arc<Cdp>, context: &str) -> Result<Self> {
        // A page made after the call gave up is closed when it comes.
        let late = cdp.clone();
        let close_late: crate::cdp::Late = Box::new(move |reply| {
            if let Some(target) = reply.get("targetId").and_then(Value::as_str) {
                late.send_and_forget(None, "Target.closeTarget", json!({ "targetId": target }));
            }
        });
        let reply = cdp
            .call_creating(
                None,
                "Target.createTarget",
                json!({ "url": "about:blank", "browserContextId": context }),
                close_late,
            )
            .await
            .map_err(engine)?;
        let target = str_field(&reply, "targetId")?;
        // Closes the page from here on, also when attaching fails.
        let mut page = Scratch {
            cdp: cdp.clone(),
            target,
            session: String::new(),
        };
        let attached = cdp
            .call(
                None,
                "Target.attachToTarget",
                json!({ "targetId": page.target, "flatten": true }),
            )
            .await
            .map_err(engine)?;
        page.session = str_field(&attached, "sessionId")?;
        // A service worker of the site would answer the navigation itself
        // and could run the site's scripts in this page.
        page.call("Network.setBypassServiceWorker", json!({ "bypass": true }))
            .await?;
        page.call(
            "Fetch.enable",
            json!({ "patterns": [{ "urlPattern": "*" }] }),
        )
        .await?;
        Ok(page)
    }

    async fn call(&self, method: &str, params: Value) -> Result<Value> {
        self.cdp
            .call(Some(&self.session), method, params)
            .await
            .map_err(engine)
    }

    /// Opens `origin` with an empty document the engine serves, then runs
    /// `expression` there; its value.
    async fn run_at(&self, origin: &str, expression: &str) -> Result<Value> {
        let mut events = self.cdp.subscribe();
        let navigate = self.call("Page.navigate", json!({ "url": format!("{origin}/") }));
        let fulfil = async {
            loop {
                let event = match events.recv().await {
                    Ok(e) => e,
                    Err(broadcast::error::RecvError::Lagged(_)) => continue,
                    Err(broadcast::error::RecvError::Closed) => {
                        return Err(EngineError::Crashed("browser exited".into()));
                    }
                };
                if event.session.as_deref() != Some(&self.session)
                    || event.method != "Fetch.requestPaused"
                {
                    continue;
                }
                let id = str_field(&event.params, "requestId")?;
                let html = json!([{ "name": "content-type", "value": "text/html" }]);
                return self
                    .call(
                        "Fetch.fulfillRequest",
                        json!({ "requestId": id, "responseCode": 200, "responseHeaders": html, "body": "" }),
                    )
                    .await;
            }
        };
        let within = tokio::time::timeout(COMMIT_WITHIN, async {
            let (navigated, fulfilled) = tokio::join!(navigate, fulfil);
            navigated.and(fulfilled)
        });
        within
            .await
            .map_err(|_| EngineError::Timeout(format!("opening {origin} for its storage")))??;
        // The commit can trail the navigation's reply: run only once the
        // page is on the origin.
        let guarded = format!(
            "location.origin === {} ? ({expression}) : undefined",
            json!(origin)
        );
        let deadline = tokio::time::Instant::now() + COMMIT_WITHIN;
        loop {
            let reply = self
                .call(
                    "Runtime.evaluate",
                    json!({ "expression": guarded, "returnByValue": true }),
                )
                .await?;
            if let Some(e) = reply.get("exceptionDetails") {
                return Err(EngineError::Engine(format!("storage of {origin}: {e}")));
            }
            if let Some(v) = reply.pointer("/result/value") {
                return Ok(v.clone());
            }
            if tokio::time::Instant::now() >= deadline {
                return Err(EngineError::Timeout(format!(
                    "opening {origin} for its storage"
                )));
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        self.cdp.send_and_forget(
            None,
            "Target.closeTarget",
            json!({ "targetId": self.target }),
        );
    }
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
    fn origins_keep_the_most_recent() {
        let o = Origins::default();
        for i in 0..MAX_ORIGINS + 2 {
            o.note(&format!("https://{i}.test/"));
        }
        o.note("https://2.test/again");
        let list = o.list();
        assert_eq!(list.len(), MAX_ORIGINS);
        assert_eq!(list.first().unwrap(), "https://3.test");
        assert_eq!(list.last().unwrap(), "https://2.test");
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
            local_storage: Vec::new(),
        };
        let key = CookieKey {
            name: "sid".into(),
            domain: "a.test".into(),
            host_only: true,
            path: "/".into(),
        };
        forget(&mut data, &[key]);
        assert_eq!(
            data.cookies,
            [cookie("a.test", true), cookie(".a.test", false)]
        );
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
