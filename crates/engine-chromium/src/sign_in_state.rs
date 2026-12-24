//! A test sign-in as Chromium holds it (#619): the cookies chosen origins
//! are sent, and their localStorage.
//!
//! localStorage is read and written in a page of its own on the origin. The
//! service answers that page's one request itself with an empty document, so
//! nothing reaches the site and none of its scripts run.

use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::Duration;

use base64::Engine as _;
use clast_browser_engine::{Cookie, EngineError, Result as Answer, SignInState, StorageItems};
use serde_json::{Value, json};
use tokio::time::{Instant, timeout, timeout_at};

use crate::cdp::{Cdp, Routed};
use crate::shared::Shared;
use crate::{TargetGuard, engine, site_data, str_field};

/// How long checking the context and writing to it may take before what was
/// written is undone.
const RESTORE_WITHIN: Duration = Duration::from_secs(60);

/// How long that may take. The workspace waits for it, and a browser that
/// stopped answering would take its time for every origin.
const UNDO_WITHIN: Duration = Duration::from_secs(30);

/// Ends the page's reads and writes when it is not on `origin`.
const ON_ORIGIN: &str = "if (location.origin !== origin) throw new Error('another origin');";

pub(crate) async fn save(shared: &Shared, origins: &[String]) -> Answer<SignInState> {
    let mut state = SignInState::default();
    let held = site_data::unpartitioned(&shared.cdp, &shared.context).await?;
    state.cookies = held
        .into_iter()
        .filter(|c| origins.iter().any(|o| is_sent_to(c, o)))
        .collect();
    for origin in origins {
        let items = OriginPage::open(shared, origin).await?.items().await?;
        state.local_storage.push((origin.clone(), items));
    }
    Ok(state)
}

/// Writes `state` whole or not at all; the inner error says why not. After
/// any other error a part of it may be left.
pub(crate) async fn restore(shared: &Shared, state: &SignInState) -> Answer<Result<(), String>> {
    let (check, write) = (check_free(shared, state), write(shared, state));
    whole_or_nothing(check, write, undo(shared, state)).await
}

async fn whole_or_nothing(
    check: impl Future<Output = Answer<Result<(), String>>>,
    write: impl Future<Output = Answer<Result<(), String>>>,
    undo: impl Future<Output = Answer<()>>,
) -> Answer<Result<(), String>> {
    let late = || "it took too long".to_owned();
    let deadline = Instant::now() + RESTORE_WITHIN;
    // Nothing is written before the context proved to be free.
    if let Err(why) = timeout_at(deadline, check)
        .await
        .unwrap_or_else(|_| Ok(Err(late())))
        .unwrap_or_else(|e| Err(e.to_string()))
    {
        return Ok(Err(why));
    }
    let why = match timeout_at(deadline, write).await {
        Ok(Ok(Ok(()))) => return Ok(Ok(())),
        Ok(Ok(Err(why))) => why,
        // The error itself can name a cookie.
        Ok(Err(_)) => "the browser failed while it was written".to_owned(),
        Err(_) => late(),
    };
    match timeout(UNDO_WITHIN, undo).await {
        Ok(Ok(())) => Ok(Err(why)),
        _ => Err(EngineError::Engine(format!("{why}, and it was not undone"))),
    }
}

async fn check_free(shared: &Shared, state: &SignInState) -> Answer<Result<(), String>> {
    // Also when it is closed: a page of it may still be on its way out, and
    // write as it goes.
    if shared.next_tab.load(Ordering::Relaxed) != 1 {
        return Ok(Err("the workspace has or had a tab".into()));
    }
    let held = site_data::save(&shared.cdp, &shared.context).await?;
    if !held.cookies.is_empty() {
        let why = "the workspace has cookies already, maybe from an earlier restore";
        return Ok(Err(why.into()));
    }
    for (origin, _) in &state.local_storage {
        let page = OriginPage::open(shared, origin).await?;
        if !page.items().await?.is_empty() {
            let why = format!("the workspace has localStorage of {origin} already");
            return Ok(Err(why));
        }
    }
    Ok(Ok(()))
}

async fn write(shared: &Shared, state: &SignInState) -> Answer<Result<(), String>> {
    for (origin, items) in stored(state) {
        if !OriginPage::open(shared, origin).await?.write(items).await? {
            return Ok(Err(format!("the browser refused localStorage of {origin}")));
        }
    }
    // From new pages: what the next tab will find.
    for (origin, items) in stored(state) {
        let mut held = OriginPage::open(shared, origin).await?.items().await?;
        let mut items = items.clone();
        held.sort();
        items.sort();
        if held != items {
            return Ok(Err(format!("the browser changed localStorage of {origin}")));
        }
    }
    let copied = site_data::copy(&shared.cdp, &shared.context, &state.cookies).await?;
    Ok(match copied.refused.len() {
        0 => Ok(()),
        // Not their names: the caller did not ask what is in the file.
        n => Err(format!("the browser refused {n} of its cookies")),
    })
}

/// Takes out what [`write`] may have written. All of it was missing before.
/// One part that fails does not keep the others in.
async fn undo(shared: &Shared, state: &SignInState) -> Answer<()> {
    let keys: Vec<_> = state.cookies.iter().map(Cookie::key).collect();
    let mut undone = site_data::delete(&shared.cdp, &shared.context, &keys).await;
    for (origin, _) in stored(state) {
        let cleared = async { OriginPage::open(shared, origin).await?.clear().await };
        undone = undone.and(cleared.await);
    }
    undone
}

/// The origins that have items.
fn stored(state: &SignInState) -> impl Iterator<Item = &(String, StorageItems)> {
    (state.local_storage.iter()).filter(|(_, items)| !items.is_empty())
}

/// Whether a page on `origin` gets `cookie`, on some path.
fn is_sent_to(cookie: &Cookie, origin: &str) -> bool {
    let Some((scheme, host)) = origin.split_once("://") else {
        return false;
    };
    let host = match host.rsplit_once(':') {
        Some((host, port)) if !port.ends_with(']') => host,
        _ => host,
    };
    let loopback = host == "localhost"
        || host.ends_with(".localhost")
        || host == "[::1]"
        || (host.parse::<std::net::Ipv4Addr>()).is_ok_and(|a| a.is_loopback());
    if cookie.secure && scheme != "https" && !loopback {
        return false;
    }
    match cookie.domain.strip_prefix('.') {
        Some(domain) => host
            .strip_suffix(domain)
            .is_some_and(|sub| sub.is_empty() || sub.ends_with('.')),
        None => host == cookie.domain,
    }
}

/// An empty page on an origin, closed when dropped.
struct OriginPage {
    cdp: Arc<Cdp>,
    session: String,
    origin: String,
    /// Holds what the page would still ask the site for.
    _held: Option<Routed>,
    _close: TargetGuard,
}

impl OriginPage {
    async fn open(shared: &Shared, origin: &str) -> Answer<Self> {
        let cdp = shared.cdp.clone();
        let target = shared.create_target().await?;
        let close = TargetGuard {
            cdp: cdp.clone(),
            target: Some(target.clone()),
        };
        let attach = json!({ "targetId": target, "flatten": true });
        let attached = cdp.call(None, "Target.attachToTarget", attach).await;
        let mut page = Self {
            session: str_field(&attached.map_err(engine)?, "sessionId")?,
            origin: origin.to_owned(),
            cdp,
            _held: None,
            _close: close,
        };
        page._held = Some(page.load().await?);
        Ok(page)
    }

    async fn load(&self) -> Answer<Routed> {
        let mut requests = self.cdp.route(&self.session, "Fetch.requestPaused");
        // A service worker of the site would answer in the service's place.
        self.call("Network.enable", json!({})).await?;
        let bypass = json!({ "bypass": true });
        self.call("Network.setBypassServiceWorker", bypass).await?;
        self.call("Fetch.enable", json!({})).await?;
        let url = json!({ "url": format!("{}/", self.origin) });
        let answer = async {
            while let Some(request) = requests.rx.recv().await {
                // No icon either, which the browser would ask the site for.
                let page = "<!doctype html><link rel=icon href=data:,>";
                let response = json!({
                    "requestId": request["requestId"],
                    "responseCode": 200,
                    "responseHeaders": [
                        { "name": "content-type", "value": "text/html" },
                        { "name": "cache-control", "value": "no-store" },
                    ],
                    "body": base64::engine::general_purpose::STANDARD.encode(page),
                });
                self.call("Fetch.fulfillRequest", response).await?;
            }
            Err(EngineError::Engine("the browser stopped".into()))
        };
        let loaded = tokio::select! {
            loaded = self.call("Page.navigate", url) => loaded,
            failed = answer => failed,
        }?;
        match loaded["errorText"].as_str() {
            Some(why) => Err(EngineError::NavigationFailed(format!(
                "{}: {why}",
                self.origin
            ))),
            None => Ok(requests),
        }
    }

    async fn items(&self) -> Answer<StorageItems> {
        let read = self
            .run(
                "const items = [];
                 for (let i = 0; i < localStorage.length; i++) {
                   const key = localStorage.key(i);
                   items.push([key, localStorage.getItem(key)]);
                 }
                 return items.flat().every(text => text.isWellFormed()) ? items : null;",
            )
            .await?
            .ok_or_else(|| self.failed("could not be read"))?;
        // Half a surrogate pair would come back as another character.
        if read.is_null() {
            return Err(self.failed("holds text that is not valid Unicode"));
        }
        serde_json::from_value(read).map_err(|_| self.failed("could not be read"))
    }

    /// False when the browser refused an item, as for one over the quota.
    async fn write(&self, items: &StorageItems) -> Answer<bool> {
        let items = json!(items);
        let script = format!(
            "for (const [key, value] of {items}) localStorage.setItem(key, value); return true;"
        );
        Ok(self.run(&script).await?.is_some())
    }

    async fn clear(&self) -> Answer<()> {
        let cleared = self.run("localStorage.clear(); return true;").await?;
        cleared
            .map(drop)
            .ok_or_else(|| self.failed("could not be cleared"))
    }

    fn failed(&self, what: &str) -> EngineError {
        EngineError::Engine(format!("localStorage of {} {what}", self.origin))
    }

    /// What `body` returns, or `None` when it throws: the browser's own
    /// words could quote a value.
    async fn run(&self, body: &str) -> Answer<Option<Value>> {
        let origin = json!(self.origin);
        let expression = format!("(origin => {{ {ON_ORIGIN} {body} }})({origin})");
        let params = json!({ "expression": expression, "returnByValue": true });
        let mut reply = self.call("Runtime.evaluate", params).await?;
        if reply.get("exceptionDetails").is_some() {
            return Ok(None);
        }
        Ok(Some(reply["result"]["value"].take()))
    }

    async fn call(&self, method: &str, params: Value) -> Answer<Value> {
        (self.cdp.call(Some(&self.session), method, params))
            .await
            .map_err(engine)
    }
}

#[cfg(test)]
mod tests {
    use std::future::{pending, ready};

    use super::*;

    /// Opening a tab waits for a restore, also in a browser that stopped
    /// answering.
    #[tokio::test(start_paused = true)]
    async fn a_restore_ends_in_time_whatever_part_of_it_stalls() {
        let began = Instant::now();
        let refused = whole_or_nothing(pending(), async { panic!("written") }, pending()).await;
        assert!(refused.unwrap().is_err(), "nothing was written");
        assert_eq!(began.elapsed().as_secs(), RESTORE_WITHIN.as_secs());

        // The write gets what the check left.
        let slow = async || {
            tokio::time::sleep(RESTORE_WITHIN / 2).await;
            Ok(Ok(()))
        };
        let began = Instant::now();
        let undone = whole_or_nothing(slow(), pending(), ready(Ok(()))).await;
        assert!(undone.unwrap().is_err(), "it was undone");
        assert_eq!(began.elapsed().as_secs(), RESTORE_WITHIN.as_secs());

        let began = Instant::now();
        let left = whole_or_nothing(slow(), pending(), pending());
        let left = timeout(2 * RESTORE_WITHIN, left).await;
        assert!(left.expect("no end").is_err(), "a part may be left");
        let most = RESTORE_WITHIN + UNDO_WITHIN;
        assert_eq!(began.elapsed().as_secs(), most.as_secs());
    }

    /// The browser's own words could quote a cookie.
    #[tokio::test]
    async fn a_failed_write_does_not_say_what_it_wrote() {
        let failed = || async { Err(EngineError::Engine("sid=fixture-key".into())) };
        for undone in [Ok(()), Err(EngineError::Engine("sid=fixture-key".into()))] {
            let said = whole_or_nothing(ready(Ok(Ok(()))), failed(), ready(undone)).await;
            let said = format!("{said:?}");
            assert!(!said.contains("fixture-key"), "{said}");
        }
    }

    #[test]
    fn an_origin_gets_its_own_cookies_and_those_of_its_parents() {
        let cookie = |domain: &str, secure: bool| Cookie {
            name: "sid".into(),
            value: "1".into(),
            domain: domain.into(),
            path: "/".into(),
            expires: None,
            secure,
            http_only: true,
            same_site: None,
        };
        for (domain, secure, origin, sent) in [
            ("127.0.0.1", false, "http://127.0.0.1:3000", true),
            ("127.0.0.1", true, "http://127.0.0.1:3000", true),
            ("[::1]", false, "http://[::1]:3000", true),
            ("[::1]", false, "http://[::1]", true),
            ("localhost", false, "http://127.0.0.1:3000", false),
            ("a.test", false, "https://a.test", true),
            ("a.test", false, "https://b.a.test", false),
            (".a.test", false, "https://b.a.test:8443", true),
            (".a.test", false, "https://a.test", true),
            (".a.test", false, "https://ba.test", false),
            ("a.test", true, "http://a.test", false),
            ("b.a.test", false, "https://a.test", false),
        ] {
            let cookie = cookie(domain, secure);
            assert_eq!(is_sent_to(&cookie, origin), sent, "{domain} {origin}");
        }
    }
}
