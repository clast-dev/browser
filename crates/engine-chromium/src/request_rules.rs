//! A tab's request rules (#617) in Chromium's terms. The browser holds each
//! request of a tab with rules, and the pipe reader answers it.

use std::collections::HashMap;
use std::hash::{BuildHasher, Hasher, RandomState};
use std::sync::LazyLock;

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use clast_browser_engine::request_rules::Rules;
use clast_browser_engine::{ModifyRequest, RequestAction};
use serde_json::{Value, json};

/// What makes a session hold its requests, or stop holding them. `page` for
/// a tab's own session, which records its traffic anyway.
pub(crate) fn hold(on: bool, page: bool) -> Vec<(&'static str, Value)> {
    let mut commands = vec![match on {
        true => hold_all(),
        false => ("Fetch.disable", json!({})),
    }];
    match (page, on) {
        (true, _) => {}
        (false, true) => commands.push(report()),
        (false, false) => commands.push(("Network.disable", json!({}))),
    }
    commands
}

/// Holds the requests of the documents the session shows, and of those it
/// loads from now on.
pub(crate) fn hold_all() -> (&'static str, Value) {
    let patterns = json!({ "patterns": [{ "urlPattern": "*" }] });
    ("Fetch.enable", patterns)
}

/// Has a frame's or a worker's session say when its requests end
/// ([`Replaced`]). [`bypass`] works only with the domain enabled, too.
pub(crate) fn report() -> (&'static str, Value) {
    let keep_nothing = json!({ "maxTotalBufferSize": 0, "maxResourceBufferSize": 0 });
    ("Network.enable", keep_nothing)
}

/// A request to no server, which the reader stops. Once it is held, so are those
/// the page made before: Chromium holds one only some time after the page made
/// it. No page knows the address, so none ends that wait early.
static PROBE: LazyLock<String> = LazyLock::new(|| {
    let name = RandomState::new().build_hasher().finish();
    format!("http://{name:x}.invalid/")
});

/// Has the page make the probe, the way a page makes its last requests.
pub(crate) fn probe() -> (&'static str, Value) {
    let ask = format!(
        "void fetch({}, {{ mode: 'no-cors', keepalive: true }}).catch(() => {{}})",
        json!(*PROBE)
    );
    ("Runtime.evaluate", json!({ "expression": ask }))
}

/// Whether a request event is about the probe.
pub(crate) fn is_probe(params: &Value) -> bool {
    params["request"]["url"] == PROBE.as_str()
}

/// A service worker would answer the page before any rule could.
pub(crate) fn bypass(on: bool) -> (&'static str, Value) {
    ("Network.setBypassServiceWorker", json!({ "bypass": on }))
}

/// Requests under way with a body from a rule, by network id, which the
/// redirects of a request share.
pub(crate) type Replaced = HashMap<String, Meant>;

/// Where such a body may go.
pub(crate) struct Meant {
    origin: String,
    /// The session the request is held in.
    pub(crate) session: String,
}

/// The answer to a `Fetch.requestPaused` event, without its request id;
/// `None` lets the request go on as it is.
pub(crate) fn answer(
    rules: &mut Rules,
    replaced: &mut Replaced,
    session: &str,
    paused: &Value,
) -> Option<(&'static str, Value)> {
    let request = &paused["request"];
    let url = request["url"].as_str()?;
    if !(url.starts_with("http://") || url.starts_with("https://")) {
        return None;
    }
    let blocked = || {
        let why = json!({ "errorReason": "BlockedByClient" });
        Some(("Fetch.failRequest", why))
    };
    let network = paused["networkId"].as_str();
    // The browser sends the same body again after some redirects. What a
    // rule put there is for the origin the rule names.
    let meant = network.and_then(|id| replaced.get(id));
    let strays = meant.is_some_and(|to| to.origin != origin(url)) && request["hasPostData"] == true;
    let action = rules.apply(request["method"].as_str()?, url);
    match action {
        Some(RequestAction::Block) => blocked(),
        Some(RequestAction::Mock(mock)) => {
            let headers = mock.headers.iter().map(|(name, value)| entry(name, value));
            let mut answer = json!({
                "responseCode": mock.status,
                "responseHeaders": headers.collect::<Vec<_>>(),
                "body": STANDARD.encode(&mock.body),
            });
            // Chromium wants a phrase for a status it has none for.
            if !is_registered(mock.status) {
                answer["responsePhrase"] = json!("Mocked");
            }
            Some(("Fetch.fulfillRequest", answer))
        }
        Some(RequestAction::Modify(modify)) => {
            if strays && modify.body.is_none() {
                return blocked();
            }
            let mut answer = json!({});
            if !(modify.set_headers.is_empty() && modify.remove_headers.is_empty()) {
                answer["headers"] = headers(modify, request);
            }
            if let Some(body) = &modify.body {
                // Without an id its redirects could not be followed.
                let Some(network) = network else {
                    return blocked();
                };
                answer["postData"] = json!(STANDARD.encode(body));
                // With the URL named, the browser sends a redirect's request
                // anew; without, it drops the new body.
                if paused["redirectedRequestId"].is_string() {
                    answer["url"] = json!(url);
                }
                let meant = Meant {
                    origin: origin(url).to_owned(),
                    session: session.to_owned(),
                };
                replaced.insert(network.to_owned(), meant);
            }
            Some(("Fetch.continueRequest", answer))
        }
        None if strays => blocked(),
        None => None,
    }
}

/// The statuses `net::GetHttpReasonPhrase` knows.
fn is_registered(status: u16) -> bool {
    matches!(
        status,
        200..=208 | 226 | 300..=305 | 307 | 308 | 400..=418 | 421..=426 | 428 | 429 | 431 | 451
            | 500..=508 | 510 | 511
    )
}

/// All headers of `request` after the change: they replace the page's own.
/// Cookies and the referrer stay the browser's: given back, they would go out
/// past its rules for them.
fn headers(modify: &ModifyRequest, request: &Value) -> Value {
    let changed = |name: &str| {
        let mut names = modify.set_headers.keys().chain(&modify.remove_headers);
        names.any(|n| n.eq_ignore_ascii_case(name))
    };
    let sent = request["headers"].as_object();
    let kept = sent
        .into_iter()
        .flatten()
        .filter(|(name, _)| {
            let own = ["cookie", "referer"];
            !own.iter().any(|o| o.eq_ignore_ascii_case(name)) && !changed(name)
        })
        .map(|(name, value)| entry(name, value.as_str().unwrap_or_default()));
    let set = modify.set_headers.iter().map(|(n, v)| entry(n, v));
    kept.chain(set).collect()
}

fn origin(url: &str) -> &str {
    let host = url.find("://").map_or(0, |at| at + 3);
    let end = url[host..].find(['/', '?']);
    end.map_or(url, |end| &url[..host + end])
}

fn entry(name: &str, value: &str) -> Value {
    json!({ "name": name, "value": value })
}

#[cfg(test)]
mod tests {
    use super::*;
    use clast_browser_engine::request_rules::RuleChange;

    fn rules(rule: Value) -> Rules {
        let mut rules = Rules::default();
        let rule = serde_json::from_value(rule).unwrap();
        rules.change(RuleChange::Add(rule)).unwrap();
        rules
    }

    fn paused(method: &str, url: &str) -> Value {
        let headers = json!({
            "Accept": "*/*", "X-Old": "1", "x-gone": "2", "Cookie": "a=b", "Referer": "http://a/"
        });
        json!({ "requestId": "1", "networkId": "N1", "request": { "method": method, "url": url, "headers": headers } })
    }

    #[test]
    fn a_changed_request_keeps_its_other_headers() {
        let mut rules = rules(json!({
            "url": "http://a/*", "method": "POST",
            "action": { "modify": {
                "set_headers": { "x-old": "new" }, "remove_headers": ["X-Gone"], "body": "hi"
            } }
        }));
        let (method, answer) = answer(
            &mut rules,
            &mut HashMap::new(),
            "S1",
            &paused("POST", "http://a/x"),
        )
        .unwrap();
        assert_eq!(method, "Fetch.continueRequest");
        assert_eq!(
            answer,
            json!({
                "headers": [{ "name": "Accept", "value": "*/*" }, { "name": "x-old", "value": "new" }],
                "postData": "aGk=",
            })
        );
        assert_eq!(
            super::answer(
                &mut rules,
                &mut HashMap::new(),
                "S1",
                &paused("GET", "http://a/x")
            ),
            None
        );
    }

    #[test]
    fn a_replaced_body_never_leaves_its_origin() {
        let mut rules = rules(json!({
            "url": "http://a/*", "method": "POST", "action": { "modify": { "body": "hi" } }
        }));
        let mut replaced = HashMap::new();
        let mut hop = |url: &str, body: bool| {
            let mut hop = paused("POST", url);
            hop["networkId"] = json!("N1");
            hop["redirectedRequestId"] = json!("0");
            hop["request"]["hasPostData"] = json!(body);
            answer(&mut rules, &mut replaced, "S1", &hop)
        };
        let first = hop("http://a/x", true).unwrap().1;
        assert!(first.get("headers").is_none(), "only the body: {first}");
        assert_eq!(first["url"], "http://a/x");
        for (url, body, blocked) in [
            ("http://b/x", false, false),
            ("http://a:81/x", true, true),
            ("http://b/x", true, true),
        ] {
            let failed = hop(url, body).map(|(method, _)| method);
            assert_eq!(failed == Some("Fetch.failRequest"), blocked, "{url} {body}");
        }
    }

    #[test]
    fn only_http_requests_are_answered() {
        let mut rules = rules(json!({ "url": "*", "action": "block" }));
        for url in [
            "data:text/html,x",
            "blob:http://a/1",
            "file:///x",
            "chrome://gpu/",
        ] {
            assert_eq!(
                answer(&mut rules, &mut HashMap::new(), "S1", &paused("GET", url)),
                None,
                "{url}"
            );
        }
        let blocked = answer(
            &mut rules,
            &mut HashMap::new(),
            "S1",
            &paused("GET", "https://a/"),
        )
        .unwrap();
        assert_eq!(blocked.0, "Fetch.failRequest");
    }
}
