//! Rules that answer, stop or change a tab's requests in a private test
//! workspace (#617).

use std::collections::BTreeMap;
use std::fmt;

use serde::{Deserialize, Serialize};

/// Most rules one tab has at a time.
pub const MAX_REQUEST_RULES: usize = 32;
/// Longest URL pattern of a rule, in bytes.
pub const MAX_RULE_URL: usize = 2048;
/// Most headers one rule names.
pub const MAX_RULE_HEADERS: usize = 32;
/// Longest header value of a rule, in bytes.
pub const MAX_RULE_HEADER_VALUE: usize = 4096;
/// Largest body of a rule, in bytes.
pub const MAX_RULE_BODY: usize = 256 << 10;

/// What a [`RequestRule`] looks like, for a client that got something else.
pub const REQUEST_RULE_FORM: &str = r#"one JSON object {url, method?, action} (? is optional, other names are refused), its action "block", {"mock": {status, headers?, body?}} or {"modify": {set_headers?, remove_headers?, body?}}. headers and set_headers are {"name": "text"}, remove_headers is ["name"], a body is text: JSON goes into it as a string. For example {"url":"*/api/users","action":{"mock":{"status":200,"body":"[]"}}}"#;

/// What happens to the requests of one tab that match `url` and `method`.
/// Of several rules that match, the one added last applies, alone.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RequestRule {
    /// The whole `http` or `https` URL without its fragment, as the browser
    /// sends it. `*` stands for any text, also none; `?` is itself.
    pub url: String,
    /// Any method when unset. Case does not matter.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub method: Option<String>,
    pub action: RequestAction,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RequestAction {
    /// The page gets this response; the server gets nothing.
    Mock(MockResponse),
    /// The request fails; the server gets nothing.
    Block,
    /// The server gets the request with these changes.
    Modify(ModifyRequest),
}

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MockResponse {
    pub status: u16,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub headers: BTreeMap<String, String>,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub body: String,
}

/// Changes to what a request sends. A redirect's next request is a new one:
/// it carries them only if a rule matches it too.
#[derive(Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ModifyRequest {
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub set_headers: BTreeMap<String, String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub remove_headers: Vec<String>,
    /// Replaces the whole body. The rule then names a method that has one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub body: Option<String>,
}

// Header values and bodies can be credentials, so no log shows them.
impl fmt::Debug for MockResponse {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("MockResponse")
            .field("status", &self.status)
            .field("headers", &self.headers.keys())
            .field("body_bytes", &self.body.len())
            .finish()
    }
}

impl fmt::Debug for ModifyRequest {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ModifyRequest")
            .field("set_headers", &self.set_headers.keys())
            .field("remove_headers", &self.remove_headers)
            .field("body_bytes", &self.body.as_ref().map(String::len))
            .finish()
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RuleKind {
    Mock,
    Block,
    Modify,
    /// A kind this client does not know yet, from a newer service.
    #[serde(other)]
    Unknown,
}

/// A rule as replies show it: header names and sizes, never a value.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RuleInfo {
    /// Never reused within a tab.
    pub id: String,
    pub url: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub method: Option<String>,
    pub kind: RuleKind,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub status: Option<u16>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub set_headers: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub remove_headers: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub body_bytes: Option<u64>,
    /// Requests it was chosen for, also one that then failed because it would
    /// have carried another rule's body to another origin.
    pub matched: u64,
}

/// A tab's rules, in the order they are tried.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct RequestRules {
    pub rules: Vec<RuleInfo>,
    /// The id of the rule this call added.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub added: Option<String>,
}

const METHODS: &[&str] = &["GET", "HEAD", "POST", "PUT", "PATCH", "DELETE", "OPTIONS"];

/// Headers of a request that the browser alone sets, besides `proxy-*` and
/// `sec-*`: those the Fetch standard forbids to scripts, and one Chromium
/// takes from nobody.
const BROWSER_HEADERS: &[&str] = &[
    "accept-charset",
    "accept-encoding",
    "available-dictionary",
    "access-control-request-headers",
    "access-control-request-method",
    "access-control-request-private-network",
    "connection",
    "content-length",
    "cookie",
    "cookie2",
    "date",
    "dnt",
    "expect",
    "host",
    "keep-alive",
    "origin",
    "referer",
    "set-cookie",
    "te",
    "trailer",
    "transfer-encoding",
    "upgrade",
    "via",
];

/// Headers that name another method, in which the Fetch standard refuses
/// some.
const METHOD_HEADERS: &[&str] = &[
    "x-http-method",
    "x-http-method-override",
    "x-method-override",
];

/// Headers a mocked response cannot carry: cookies, and those that say how
/// the bytes of a real one travelled.
const TRANSPORT_HEADERS: &[&str] = &[
    "connection",
    "content-encoding",
    "content-length",
    "keep-alive",
    "set-cookie",
    "set-cookie2",
    "trailer",
    "transfer-encoding",
    "upgrade",
];

impl RequestRule {
    /// The rule in the form requests are matched against, or why it is
    /// refused. Checking a checked rule changes nothing.
    pub fn checked(mut self) -> Result<Self, String> {
        self.url = pattern(&self.url)?;
        if let Some(method) = &mut self.method {
            if !is_token(method) || method.len() > 32 {
                return Err("method must be an HTTP method such as POST".into());
            }
            // Another name stays as given: replies look for secrets in it.
            let usual = METHODS.iter().find(|m| m.eq_ignore_ascii_case(method));
            if let Some(usual) = usual {
                *method = (*usual).to_owned();
            }
        }
        match &self.action {
            RequestAction::Block => {}
            RequestAction::Mock(mock) => {
                if !(200..=599).contains(&mock.status) {
                    return Err("a mocked status must be 200 to 599".into());
                }
                if matches!(mock.status, 204 | 205 | 304) && !mock.body.is_empty() {
                    return Err(format!("a {} response has no body", mock.status));
                }
                check_body(&mock.body)?;
                check_headers(mock.headers.keys(), |name| {
                    TRANSPORT_HEADERS.contains(&name)
                })?;
                check_values(&mock.headers)?;
            }
            RequestAction::Modify(modify) => {
                if modify == &ModifyRequest::default() {
                    return Err("a modify rule needs a header or a body to change".into());
                }
                // What it sends would otherwise reach servers nobody named.
                if origin(&self.url).is_none() {
                    return Err(
                        "a modify rule must name its origin without `*`, such as http://127.0.0.1:3000/api/*"
                            .into(),
                    );
                }
                let names = modify.set_headers.keys().chain(&modify.remove_headers);
                check_headers(names, |name| {
                    BROWSER_HEADERS.contains(&name)
                        || name.starts_with("proxy-")
                        || name.starts_with("sec-")
                })?;
                check_values(&modify.set_headers)?;
                for (name, value) in &modify.set_headers {
                    let mut methods = value.split(',').map(str::trim);
                    let unsafe_method = |m: &str| {
                        let refused = ["CONNECT", "TRACE", "TRACK"];
                        refused.iter().any(|r| r.eq_ignore_ascii_case(m))
                    };
                    let names = METHOD_HEADERS.iter();
                    if names.clone().any(|n| n.eq_ignore_ascii_case(name))
                        && methods.any(unsafe_method)
                    {
                        return Err(format!("{name} cannot name CONNECT, TRACE or TRACK"));
                    }
                }
                if let Some(body) = &modify.body {
                    check_body(body)?;
                    if matches!(self.method.as_deref(), None | Some("GET" | "HEAD")) {
                        return Err(
                            "a modify rule with a body must name a method that has one, such as POST"
                                .into(),
                        );
                    }
                }
            }
        }
        Ok(self)
    }
}

/// The URL pattern with its origin as the browser writes it.
fn pattern(url: &str) -> Result<String, String> {
    let bad = |why: &str| Err(format!("url {why}"));
    if url.is_empty() || url.len() > MAX_RULE_URL {
        return bad(&format!("must be 1 to {MAX_RULE_URL} bytes"));
    }
    if !url.bytes().all(|b| b.is_ascii_graphic()) {
        return bad("must be ASCII without spaces, as the browser sends it");
    }
    if url.contains('#') {
        return bad("cannot have a fragment; requests are sent without one");
    }
    // Only a scheme and host at the start: a URL can hold another one later.
    let (scheme, rest) = match url.split_once("://") {
        Some((scheme, rest)) if !scheme.contains(['/', '?']) => (scheme, rest),
        _ if url.starts_with('*') => return Ok(url.to_owned()),
        _ => return bad("must start with http://, https:// or *"),
    };
    let scheme = scheme.to_ascii_lowercase();
    if !matches!(scheme.as_str(), "http" | "https" | "*") {
        return bad("must be http or https; other requests cannot be changed");
    }
    let end = rest.find(['/', '?']).unwrap_or(rest.len());
    let (host, path) = rest.split_at(end);
    let host = host.to_ascii_lowercase();
    let slash = if path.starts_with('/') { "" } else { "/" };
    if host.contains('@') {
        return bad("cannot have a user name or a password");
    }
    if host.contains('*') {
        // The `*` can stand for the rest of the URL.
        let slash = if path.is_empty() { "" } else { slash };
        return Ok(format!("{scheme}://{host}{slash}{path}"));
    }
    if host.is_empty() {
        return bad("has no host");
    }
    Ok(format!("{scheme}://{host}{slash}{path}"))
}

/// The origin a checked pattern names without `*`.
fn origin(pattern: &str) -> Option<&str> {
    let (scheme, rest) = pattern.split_once("://")?;
    let end = rest.find('/')?;
    let origin = &pattern[..scheme.len() + 3 + end];
    (!origin.contains('*')).then_some(origin)
}

fn is_token(s: &str) -> bool {
    let token = |b: u8| b.is_ascii_alphanumeric() || b"!#$%&'*+-.^_`|~".contains(&b);
    !s.is_empty() && s.bytes().all(token)
}

fn check_headers<'a>(
    names: impl Iterator<Item = &'a String>,
    refused: impl Fn(&str) -> bool,
) -> Result<(), String> {
    let mut seen = Vec::new();
    for name in names {
        if !is_token(name) || name.len() > 128 {
            return Err("a header name must be 1 to 128 letters, digits or dashes".into());
        }
        let lower = name.to_ascii_lowercase();
        if refused(&lower) {
            return Err(format!("the header {lower} cannot be changed by a rule"));
        }
        if seen.contains(&lower) {
            return Err(format!("the header {lower} is named twice"));
        }
        seen.push(lower);
        if seen.len() > MAX_RULE_HEADERS {
            return Err(format!("a rule names at most {MAX_RULE_HEADERS} headers"));
        }
    }
    Ok(())
}

fn check_values(headers: &BTreeMap<String, String>) -> Result<(), String> {
    let shown = |b: u8| b == b'\t' || (b' '..=b'~').contains(&b);
    let bad = headers
        .iter()
        .find(|(_, v)| v.len() > MAX_RULE_HEADER_VALUE || !v.bytes().all(shown));
    match bad {
        Some((name, _)) => Err(format!(
            "the value of {name} must be at most {MAX_RULE_HEADER_VALUE} bytes of ASCII text on one line"
        )),
        None => Ok(()),
    }
}

fn check_body(body: &str) -> Result<(), String> {
    match body.len() > MAX_RULE_BODY {
        true => Err(format!("a body has at most {MAX_RULE_BODY} bytes")),
        false => Ok(()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn rule(value: serde_json::Value) -> Result<RequestRule, String> {
        let rule: RequestRule = serde_json::from_value(value).map_err(|e| e.to_string())?;
        rule.checked()
    }

    fn blocks(url: &str) -> Result<String, String> {
        rule(json!({ "url": url, "action": "block" })).map(|r| r.url)
    }

    #[test]
    fn the_form_names_every_field_and_its_example_is_a_rule() {
        for value in [
            json!({ "url": "*", "method": "GET", "action": { "mock":
                { "status": 200, "headers": { "a": "b" }, "body": "x" } } }),
            json!({ "url": "http://a.example/", "method": "POST", "action": { "modify":
                { "set_headers": { "a": "b" }, "remove_headers": ["c"], "body": "x" } } }),
        ] {
            let shown = serde_json::to_value(rule(value).unwrap()).unwrap();
            let (action, fields) = shown["action"].as_object().unwrap().iter().next().unwrap();
            let fields = fields.as_object().unwrap().keys();
            for name in shown
                .as_object()
                .unwrap()
                .keys()
                .chain([action])
                .chain(fields)
            {
                assert!(REQUEST_RULE_FORM.contains(name), "{name}");
            }
        }
        let (_, example) = REQUEST_RULE_FORM.split_once("For example ").unwrap();
        rule(serde_json::from_str(example).unwrap()).unwrap();
    }

    /// Otherwise one new kind would cost an older client the whole list, and
    /// with it the ids to remove rules by.
    #[test]
    fn a_list_with_a_kind_from_a_newer_service_is_still_read() {
        let reply = json!({ "rules": [
            { "id": "r2", "url": "*", "kind": "rewrite", "factor": 2, "matched": 1 },
            { "id": "r1", "url": "*", "kind": "block", "matched": 0 },
        ] });
        let rules: RequestRules = serde_json::from_value(reply).unwrap();
        let read: Vec<_> = rules.rules.iter().map(|r| (&*r.id, r.kind)).collect();
        assert_eq!(read, [("r2", RuleKind::Unknown), ("r1", RuleKind::Block)]);
    }

    #[test]
    fn a_pattern_is_kept_as_the_browser_writes_the_url() {
        for (given, kept) in [
            ("http://127.0.0.1:3000", "http://127.0.0.1:3000/"),
            (
                "HTTPS://Shop.Example:443/A?b=C",
                "https://shop.example:443/A?b=C",
            ),
            ("http://shop.example?q=1", "http://shop.example/?q=1"),
            ("http://localhost:*/api", "http://localhost:*/api"),
            ("https://*.example/x", "https://*.example/x"),
            ("*://shop.example/x", "*://shop.example/x"),
            ("*/api/users", "*/api/users"),
            (
                "*/Api?next=http://A.example/B",
                "*/Api?next=http://A.example/B",
            ),
            ("https://*?q=1", "https://*/?q=1"),
            ("http://[::1]:3000/x", "http://[::1]:3000/x"),
            ("http://localhost.:8080/", "http://localhost.:8080/"),
            ("*", "*"),
        ] {
            assert_eq!(blocks(given).as_deref(), Ok(kept));
            assert_eq!(blocks(kept).as_deref(), Ok(kept), "checked twice");
        }
    }

    #[test]
    fn a_target_that_is_no_http_url_is_refused() {
        for url in [
            "",
            "/api",
            "file:///etc/hosts",
            "chrome://settings/",
            "ws://127.0.0.1/",
            "data:text/html,x",
            "http://",
            "http:///x",
            "http://user:pw@shop.example/",
            "http://shop.example/#a",
            "http*://shop.example/",
            "/api?next=http://a.example/",
            "http://shop.example/a b",
            "http://b\u{fc}cher.example/",
        ] {
            assert!(blocks(url).is_err(), "{url:?}");
        }
        assert!(blocks(&format!("*{}", "a".repeat(MAX_RULE_URL))).is_err());
    }

    #[test]
    fn protected_and_malformed_headers_are_refused() {
        let modify = |name: &str, value: &str| {
            rule(json!({
                "url": "http://127.0.0.1/*",
                "action": { "modify": { "set_headers": { name: value } } }
            }))
        };
        assert!(modify("X-Test", "1").is_ok());
        assert!(modify("Authorization", "Bearer fixture").is_ok());
        for name in [
            "Host",
            "cookie",
            "Content-Length",
            "Origin",
            "Sec-Fetch-Site",
            "Proxy-Auth",
            "Available-Dictionary",
        ] {
            assert!(modify(name, "1").is_err(), "{name}");
        }
        for (name, value) in [
            ("", "1"),
            ("a b", "1"),
            ("x", "1\r\nhost: b"),
            ("x", "\u{fc}"),
        ] {
            assert!(modify(name, value).is_err(), "{name:?} {value:?}");
        }
        assert!(modify("x", &"a".repeat(MAX_RULE_HEADER_VALUE + 1)).is_err());
        assert!(modify("X-HTTP-Method-Override", "PATCH").is_ok());
        assert!(modify("X-HTTP-Method-Override", "PATCH, trace").is_err());
        let removed = |names: serde_json::Value| {
            rule(json!({
                "url": "http://127.0.0.1/",
                "action": { "modify": { "remove_headers": names, "set_headers": { "x": "1" } } }
            }))
        };
        assert!(removed(json!(["y"])).is_ok());
        assert!(removed(json!(["Cookie"])).is_err());
        assert!(removed(json!(["X"])).is_err(), "set and removed");
        let many: Vec<_> = (0..MAX_RULE_HEADERS).map(|i| format!("y{i}")).collect();
        assert!(removed(json!(many)).is_err());
        let mock = |name: &str| {
            rule(json!({
                "url": "*", "action": { "mock": { "status": 200, "headers": { name: "a=b" } } }
            }))
        };
        assert!(mock("location").is_ok());
        assert!(mock("Set-Cookie").is_err());
        assert!(mock("content-encoding").is_err());
    }

    #[test]
    fn a_modify_rule_names_its_origin_and_a_body_its_method() {
        let modify = |url: &str, method: Option<&str>, action: serde_json::Value| {
            rule(json!({ "url": url, "method": method, "action": { "modify": action } }))
        };
        let header = json!({ "set_headers": { "x": "1" } });
        for url in [
            "*/api",
            "http://*/api",
            "http://127.0.0.1:*/",
            "http://a.example*",
            "*://a.example/",
        ] {
            assert!(modify(url, None, header.clone()).is_err(), "{url}");
        }
        assert!(modify("http://127.0.0.1:3000/*", None, header).is_ok());
        assert!(modify("http://a.example/", None, json!({})).is_err());
        let body = json!({ "body": "{}" });
        for method in [None, Some("GET"), Some("head")] {
            assert!(modify("http://a.example/", method, body.clone()).is_err());
        }
        let post = modify("http://a.example/", Some("post"), body).unwrap();
        assert_eq!(post.method.as_deref(), Some("POST"));
    }

    #[test]
    fn a_mock_has_a_final_status_and_a_bounded_body() {
        let mock = |status: u16, body: &str| {
            rule(json!({ "url": "*", "action": { "mock": { "status": status, "body": body } } }))
        };
        assert!(mock(503, "down").is_ok());
        assert!(mock(204, "").is_ok());
        for (status, body) in [(101, ""), (600, ""), (204, "x"), (304, "x")] {
            assert!(mock(status, body).is_err(), "{status}");
        }
        assert!(mock(200, &"a".repeat(MAX_RULE_BODY)).is_ok());
        assert!(mock(200, &"a".repeat(MAX_RULE_BODY + 1)).is_err());
    }

    #[test]
    fn an_unknown_field_is_refused_and_debug_shows_no_value() {
        for value in [
            json!({ "url": "*" }),
            json!({ "url": "*", "action": "drop" }),
            json!({ "url": "*", "action": "block", "times": 1 }),
            json!({ "url": "*", "action": { "mock": { "status": 200, "delay": 1 } } }),
        ] {
            assert!(rule(value.clone()).is_err(), "{value}");
        }
        let modify = rule(json!({
            "url": "http://a.example/", "method": "POST",
            "action": { "modify": { "set_headers": { "authorization": "fixture-key" }, "body": "fixture-body" } }
        }));
        let mock = rule(json!({
            "url": "*",
            "action": { "mock": { "status": 200, "headers": { "x": "fixture-key" }, "body": "fixture-body" } }
        }));
        let shown = format!("{modify:?} {mock:?}");
        assert!(!shown.contains("fixture"), "{shown}");
        assert!(shown.contains("authorization"), "{shown}");
    }
}
