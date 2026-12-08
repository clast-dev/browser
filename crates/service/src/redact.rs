//! Credentials in what a reply shows of a page's traffic: values whose name
//! says they are one, and text with a known token's shape, read
//! [`REDACTED`]. Names stay. Values the service knows (workflow secrets,
//! password fields) are [`crate::secrets`]'s, which runs first.
//!
//! The rules look at each `name: value` and `name=value` on its own instead
//! of parsing a document, so a body that was cut, holds JSON in a string, or
//! is a script with JSON in it is covered the same way.

use std::ops::Range;

use base64::Engine as _;
use clast_browser_protocol::{REDACTED, SECRET_MARK};

use crate::secrets::percent_decode;

/// Longest name looked at.
const MAX_NAME: usize = 256;
/// How often a percent-encoded value is decoded to look inside.
const MAX_NESTING: usize = 4;

/// Words that make a name a credential's.
const WORDS: &[&str] = &[
    "auth",
    "authorization",
    "bearer",
    "cookie",
    "cookies",
    "credential",
    "credentials",
    "creds",
    "csrf",
    "cvc",
    "cvv",
    "hmac",
    "jwt",
    "oauth",
    "otp",
    "pass",
    "passcode",
    "passphrase",
    "passwd",
    "password",
    "passwords",
    "pin",
    "pwd",
    "secret",
    "secrets",
    "session",
    "sid",
    "sig",
    "signature",
    "token",
    "tokens",
    "totp",
    "xsrf",
];

/// The same for names written as one word, matched anywhere in the name
/// with its separators removed.
const PARTS: &[&str] = &[
    "accesskey",
    "apikey",
    "authkey",
    "authtoken",
    "clientassertion",
    "codeverifier",
    "csrf",
    "encryptionkey",
    "passwd",
    "password",
    "privatekey",
    "recoverycode",
    "samlresponse",
    "secretkey",
    "securitycode",
    "sessid",
    "sessionid",
    "signingkey",
    "subscriptionkey",
    "verificationcode",
    "xsrf",
];

/// A name that ends in one of these describes a credential and is none.
const ABOUT: &[&str] = &["at", "count", "expires", "expiry", "ttl", "type"];

/// Starts of tokens that services issue, for tokens under any name.
const ISSUED: &[&str] = &[
    "AIza",
    "AKIA",
    "ASIA",
    "github_pat_",
    "ghp_",
    "gho_",
    "ghr_",
    "ghs_",
    "ghu_",
    "glpat-",
    "hf_",
    "npm_",
    "rk_live_",
    "rk_test_",
    "sk-",
    "sk_live_",
    "sk_test_",
    "xoxa-",
    "xoxb-",
    "xoxp-",
    "xoxs-",
    "ya29.",
];

/// The header `name`'s value as a reply shows it.
pub(crate) fn header(name: &str, value: &mut String) {
    named(is_secret(name), value);
}

/// The decoded value of the query parameter or form field `name`. `oauth`:
/// [`is_oauth`] of all the names it came with.
pub(crate) fn parameter(name: &str, value: &mut String, oauth: bool) {
    named(is_secret_parameter(name, oauth), value);
}

fn named(secret: bool, value: &mut String) {
    if secret && hides(value) {
        *value = REDACTED.to_owned();
    } else {
        text(value);
    }
}

/// Whether parameters with these names are part of an OAuth exchange, whose
/// `code` is short-lived but signs in. Other codes are no secret.
pub(crate) fn is_oauth<'a>(mut names: impl Iterator<Item = &'a str>) -> bool {
    names.any(|n| matches!(n, "state" | "grant_type" | "code_verifier" | "client_id"))
}

fn is_secret_parameter(name: &str, oauth: bool) -> bool {
    is_secret(name) || name == "key" || (oauth && name == "code")
}

/// Any text: a URL, a body, a script.
pub(crate) fn text(s: &mut String) {
    nested_text(s, 0);
}

fn nested_text(s: &mut String, depth: usize) {
    replace(s, members(s));
    let found = parameters(s, depth);
    replace(s, found);
    let found: Vec<_> = logins(s).chain(tokens(s)).collect();
    replace(s, found);
}

/// Whether a value has anything to hide: a flag or an empty value has not,
/// and a mark already there stays the one it is.
fn hides(value: &str) -> bool {
    !matches!(
        value,
        "" | "true" | "false" | "null" | "undefined" | REDACTED | SECRET_MARK
    )
}

fn is_secret(name: &str) -> bool {
    let words = words(name);
    if words.last().is_some_and(|w| ABOUT.contains(&w.as_str())) {
        return false;
    }
    let joined = words.concat();
    words.iter().any(|w| WORDS.contains(&w.as_str()))
        || PARTS.iter().any(|p| joined.contains(p))
        || ["token", "secret"].iter().any(|end| joined.ends_with(end))
}

/// `accessToken`, `X-Access-Token` and `access_token` as lowercase words.
fn words(name: &str) -> Vec<String> {
    let chars: Vec<char> = name.chars().collect();
    let mut words = vec![String::new()];
    for (i, &c) in chars.iter().enumerate() {
        let before = i.checked_sub(1).map(|b| chars[b]);
        // A new word starts at a capital after a small letter or digit, and
        // at the last capital of a run: `XSRFToken`.
        let starts = c.is_uppercase()
            && (before.is_some_and(|b| b.is_lowercase() || b.is_numeric())
                || (before.is_some_and(char::is_uppercase)
                    && chars.get(i + 1).is_some_and(|n| n.is_lowercase())));
        if starts || !c.is_alphanumeric() {
            words.push(String::new());
        }
        if c.is_alphanumeric()
            && let Some(word) = words.last_mut()
        {
            word.extend(c.to_lowercase());
        }
    }
    words.retain(|w| !w.is_empty());
    words
}

/// Replaces each range with [`REDACTED`], overlapping ones together.
fn replace<R: Into<Span>>(s: &mut String, spans: impl IntoIterator<Item = R>) {
    let mut spans: Vec<Span> = spans.into_iter().map(Into::into).collect();
    if spans.is_empty() {
        return;
    }
    spans.sort_by_key(|span| span.at.start);
    let mut out = String::with_capacity(s.len());
    let mut done = 0;
    for Span { at, with } in spans {
        if at.start >= done {
            out += &s[done..at.start];
            out += &with;
            done = at.end;
        } else if at.end > done {
            done = at.end;
        }
    }
    out += &s[done..];
    *s = out;
}

struct Span {
    at: Range<usize>,
    with: String,
}

impl From<Range<usize>> for Span {
    fn from(at: Range<usize>) -> Self {
        Span {
            at,
            with: REDACTED.to_owned(),
        }
    }
}

/// Values of secret `name: value` members, as JSON, JavaScript and GraphQL
/// write them, also inside a JSON string (`\"name\":\"value\"`).
fn members(s: &str) -> Vec<Span> {
    let b = s.as_bytes();
    let mut found = Vec::new();
    let mut from = 0;
    while let Some(colon) = s[from..].find(':').map(|at| from + at) {
        from = colon + 1;
        let Some(name) = name_before(s, colon) else {
            continue;
        };
        if !is_secret(&name) {
            continue;
        }
        let at = skip_space(b, colon + 1);
        // A count of tokens is no token.
        let counts = words(&name).last().is_some_and(|w| w == "tokens");
        let number = (!counts).then(|| {
            let quote = quote_before(s, colon);
            format!("{quote}{REDACTED}{quote}")
        });
        from = match b.get(at) {
            Some(b'{' | b'[') => inside(s, at, number.as_deref(), &mut found),
            _ => scalar(s, at, number.as_deref(), &mut found).unwrap_or(from),
        };
    }
    found
}

/// The quote that closes the name before `colon`, with the backslashes it
/// has inside another string: what a string there is quoted with.
fn quote_before(s: &str, colon: usize) -> &str {
    let name = s[..colon].trim_ascii_end();
    let Some(open) = name.strip_suffix('"') else {
        return "\"";
    };
    &name[open.trim_end_matches('\\').len()..]
}

/// The name that ends at `colon`, unescaped.
fn name_before(s: &str, colon: usize) -> Option<String> {
    let b = s.as_bytes();
    let mut end = colon;
    while end > 0 && b[end - 1].is_ascii_whitespace() && colon - end < MAX_NAME {
        end -= 1;
    }
    let first = end.saturating_sub(MAX_NAME);
    let quote = *b.get(end.checked_sub(1)?)?;
    let name = if matches!(quote, b'"' | b'\'') {
        end -= 1;
        while end > first && b[end - 1] == b'\\' {
            end -= 1;
        }
        let start = (first..end).rev().find(|&i| b[i] == quote)? + 1;
        s.get(start..end)?
    } else {
        let part = |c: u8| c.is_ascii_alphanumeric() || matches!(c, b'_' | b'$' | b'-');
        let start = (first..end).rev().find(|&i| !part(b[i]));
        s.get(start.map_or(first, |i| i + 1)..end)?
    };
    (!name.is_empty()).then(|| unescape(name))
}

/// `name` with its `\uXXXX` escapes decoded.
fn unescape(name: &str) -> String {
    if !name.contains("\\u") {
        return name.to_owned();
    }
    let one = name.replace("\\\\", "\\");
    serde_json::from_str(&format!("\"{one}\"")).unwrap_or(one)
}

fn skip_space(b: &[u8], mut at: usize) -> usize {
    while b.get(at).is_some_and(u8::is_ascii_whitespace) {
        at += 1;
    }
    at
}

/// The string or number at `at`, added to `found` if there is something to
/// hide, and where it ends. `None` when neither is there. A number becomes
/// `number`, a string literal so that JSON stays JSON, or stays without one.
fn scalar(s: &str, at: usize, number: Option<&str>, found: &mut Vec<Span>) -> Option<usize> {
    let b = s.as_bytes();
    if let Some((content, end)) = string(b, at) {
        if hides(&s[content.clone()]) {
            found.push(content.into());
        }
        return Some(end);
    }
    let first = at + usize::from(b.get(at) == Some(&b'-'));
    if !b.get(first).is_some_and(u8::is_ascii_digit) {
        return None;
    }
    let part = |c: &u8| c.is_ascii_digit() || matches!(c, b'-' | b'+' | b'.' | b'e' | b'E');
    let end = first + b[first..].iter().take_while(|c| part(c)).count();
    found.extend(number.map(|with| Span {
        at: at..end,
        with: with.to_owned(),
    }));
    Some(end)
}

/// The content of the string literal at `at`, and where the literal ends:
/// the end of the text when it was cut. Its quotes may be escaped, for a
/// literal inside another one.
fn string(b: &[u8], at: usize) -> Option<(Range<usize>, usize)> {
    let level = b[at..].iter().take_while(|c| **c == b'\\').count();
    let quote = *b.get(at + level)?;
    if !matches!(quote, b'"' | b'\'' | b'`') {
        return None;
    }
    let start = at + level + 1;
    let mut slashes = 0;
    for (i, &c) in b.iter().enumerate().skip(start) {
        if c == quote && closes(slashes, level) {
            return Some((start..i - slashes.min(level), i + 1));
        }
        slashes = if c == b'\\' { slashes + 1 } else { 0 };
    }
    Some((start..b.len(), b.len()))
}

/// Whether a quote after this many backslashes ends a literal that opened
/// after `level` of them. Each enclosing literal doubles the backslashes
/// and adds one for the quote.
fn closes(slashes: usize, level: usize) -> bool {
    if level == 0 || slashes.is_multiple_of(2) {
        // At an inner level an unescaped quote ends an enclosing literal.
        return slashes.is_multiple_of(2);
    }
    closes((slashes - 1) / 2, (level - 1) / 2)
}

/// Every value inside the object or array at `at`; returns where it ends.
fn inside(s: &str, at: usize, number: Option<&str>, found: &mut Vec<Span>) -> usize {
    let b = s.as_bytes();
    let (mut i, mut open) = (at, 0);
    while i < b.len() {
        match b[i] {
            b'{' | b'[' => open += 1,
            b'}' | b']' => {
                open -= 1;
                if open == 0 {
                    return i + 1;
                }
            }
            b'"' | b'\'' | b'\\' | b'-' | b'0'..=b'9' => {
                let before = found.len();
                if let Some(end) = scalar(s, i, number, found) {
                    // A name, not a value.
                    if b.get(skip_space(b, end)) == Some(&b':') {
                        found.truncate(before);
                    }
                    i = end;
                    continue;
                }
                // Backslashes with no quote after them: past all of them.
                i += b[i..].iter().take_while(|c| **c == b'\\').count().max(1);
                continue;
            }
            _ => {}
        }
        i += 1;
    }
    b.len()
}

/// Values of secret `name=value` parameters of URLs and form bodies, and
/// secrets inside percent-encoded values (a URL or JSON as a parameter).
fn parameters(s: &str, depth: usize) -> Vec<Span> {
    let b = s.as_bytes();
    let oauth = is_oauth(s.split(['?', '&', '#', '=']));
    let mut found = Vec::new();
    let mut from = 0;
    // Where the current value ends, and the next `%`.
    let (mut end, mut percent) = (0, 0);
    while let Some(eq) = s[from..].find('=').map(|at| from + at) {
        from = eq + 1;
        let first = eq.saturating_sub(MAX_NAME);
        let part = |c: u8| c.is_ascii_alphanumeric() || b"_-.$%+[]~*".contains(&c);
        let start = (first..eq)
            .rev()
            .find(|&i| !part(b[i]))
            .map_or(first, |i| i + 1);
        let follows = start == 0 || b"?&#;".contains(&b[start - 1]);
        if !follows || start == eq {
            continue;
        }
        // Both stay valid for later names in the same value, so each byte
        // is looked at once.
        if end <= eq {
            let stops = |c: &u8| c.is_ascii_whitespace() || b"&#\"'<>\\`".contains(c);
            end = eq + 1 + b[eq + 1..].iter().take_while(|c| !stops(c)).count();
        }
        if percent <= eq {
            percent = s[eq..].find('%').map_or(s.len(), |at| eq + at);
        }
        let value = &s[eq + 1..end];
        let name = percent_decode(&s[start..eq]);
        if is_secret_parameter(&name, oauth) && hides(value) {
            found.push((eq + 1..end).into());
        } else if percent < end {
            let decoded = percent_decode(&value.replace('+', " "));
            let mut shown = decoded.clone();
            if depth < MAX_NESTING {
                nested_text(&mut shown, depth + 1);
            } else if decoded.contains('%') {
                shown = REDACTED.to_owned();
            }
            if shown != decoded {
                found.push(Span {
                    at: eq + 1..end,
                    with: url::form_urlencoded::byte_serialize(shown.as_bytes()).collect(),
                });
            }
        } else {
            // It may hold parameters itself: `next=/a?token=b`.
            continue;
        }
        from = end;
    }
    found
}

/// `user:password` in `scheme://user:password@host`.
fn logins(s: &str) -> impl Iterator<Item = Range<usize>> + '_ {
    s.match_indices("://").filter_map(|(at, sep)| {
        let start = at + sep.len();
        let ends = |c: char| c.is_whitespace() || "/?#\"'<>\\`".contains(c);
        let len = s[start..].find(ends).unwrap_or(s.len() - start);
        let login = s[start..start + len].rfind('@')?;
        Some(start..start + login)
    })
}

/// Text with the shape of a token: a JSON Web Token, a known service's
/// token, and what follows `Bearer` and `Basic`.
fn tokens(s: &str) -> impl Iterator<Item = Range<usize>> + '_ {
    let part = |c: char| c.is_ascii_alphanumeric() || "_-.".contains(c);
    let mut from = 0;
    let runs = std::iter::from_fn(move || {
        let start = from + s[from..].find(part)?;
        let end = s[start..].find(|c| !part(c)).map_or(s.len(), |n| start + n);
        from = end;
        Some(start..end)
    });
    runs.filter_map(move |run| {
        let word = &s[run.clone()];
        if word.eq_ignore_ascii_case("bearer") || word.eq_ignore_ascii_case("basic") {
            let rest = s[run.end..].strip_prefix(' ')?;
            let ends = |c: char| !(c.is_ascii_alphanumeric() || "_-.~+/=".contains(c));
            let value = &rest[..rest.find(ends).unwrap_or(rest.len())];
            let credential = if word.eq_ignore_ascii_case("basic") {
                let decoded = base64::engine::general_purpose::STANDARD.decode(value);
                decoded.is_ok_and(|d| d.contains(&b':'))
            } else {
                value.len() >= 20 || value.bytes().any(|c| c.is_ascii_digit())
            };
            return credential.then(|| run.end + 1..run.end + 1 + value.len());
        }
        let digit = word.bytes().any(|c| c.is_ascii_digit());
        let issued =
            word.len() >= 20 && digit && ISSUED.iter().any(|start| word.starts_with(start));
        let web_token = word.len() >= 20 && word.starts_with("eyJ") && word.contains('.');
        (issued || web_token).then_some(run)
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{Duration, Instant};

    fn shown(s: &str) -> String {
        let mut out = s.to_owned();
        text(&mut out);
        let once = out.clone();
        text(&mut out);
        assert_eq!(out, once, "redacting twice changes nothing");
        out
    }

    #[test]
    fn names_of_credentials_are_known_however_they_are_written() {
        for name in [
            "Authorization",
            "Proxy-Authorization",
            "Cookie",
            "Set-Cookie",
            "X-Api-Key",
            "x-csrf-token",
            "XSRFToken",
            "access_token",
            "accessToken",
            "accesstoken",
            "refreshToken",
            "client_secret",
            "user[password]",
            "newPassword2",
            "PHPSESSID",
            "JSESSIONID",
            "X-Amz-Signature",
            "X-Amz-Credential",
            "code_verifier",
            "api key",
        ] {
            assert!(is_secret(name), "{name}");
        }
        for name in [
            "author",
            "token_type",
            "tokenExpiresAt",
            "keyword",
            "passenger",
            "compass",
            "WWW-Authenticate",
            "Content-Type",
            "sort",
            "spinner",
            "design",
            "query",
        ] {
            assert!(!is_secret(name), "{name}");
        }
    }

    #[test]
    fn json_members_are_hidden_at_any_depth_and_names_stay() {
        assert_eq!(
            shown(
                r#"{"user":"ada","password":"a\"b","n":[{"deep":{"accessToken" : "t-1"}}],"pin":1234,"token_type":"bearer"}"#
            ),
            r#"{"user":"ada","password":"[redacted]","n":[{"deep":{"accessToken" : "[redacted]"}}],"pin":"[redacted]","token_type":"bearer"}"#
        );
        assert_eq!(
            shown(r#"{"in":"{\"pin\": 12,\"n\":3}"}"#),
            r#"{"in":"{\"pin\": \"[redacted]\",\"n\":3}"}"#
        );
        // Everything under a secret name, but its names and flags.
        assert_eq!(
            shown(r#"{"auth":{"id":7,"v":["a","b"],"ok":true,"x":null},"after":"stays"}"#),
            r#"{"auth":{"id":"[redacted]","v":["[redacted]","[redacted]"],"ok":true,"x":null},"after":"stays"}"#
        );
        assert_eq!(
            shown(r#"{"max_tokens":100,"tokens":["a1"]}"#),
            r#"{"max_tokens":100,"tokens":["[redacted]"]}"#
        );
        assert_eq!(
            shown(r#"{"password":"x1"}"#),
            r#"{"password":"[redacted]"}"#
        );
    }

    #[test]
    fn json_in_strings_scripts_and_cut_text_is_covered() {
        let inner = r#"{"token":"a\"b\\","q":"stays"}"#;
        let once = serde_json::json!({ "body": inner }).to_string();
        let twice = serde_json::json!({ "outer": once }).to_string();
        for (nested, levels) in [(once, 1), (twice, 2)] {
            let out = shown(&nested);
            let mut v: serde_json::Value = serde_json::from_str(&out).unwrap();
            for name in ["outer", "body"].iter().skip(2 - levels) {
                v = serde_json::from_str(v[name].as_str().unwrap()).unwrap();
            }
            assert_eq!(v["token"], "[redacted]", "{out}");
            assert_eq!(v["q"], "stays", "{out}");
        }
        assert_eq!(
            shown(r#"a 5" tv; it's {token: 'x9', q: "y"}"#),
            r#"a 5" tv; it's {token: '[redacted]', q: "y"}"#
        );
        assert_eq!(
            shown(r#"mutation { login(user: "ada", password: "pw1") { id } }"#),
            r#"mutation { login(user: "ada", password: "[redacted]") { id } }"#
        );
        assert_eq!(
            shown(r#"{"a":1,"secret":"half a val"#),
            r#"{"a":1,"secret":"[redacted]"#
        );
        assert_eq!(
            shown(r#"{"auth":{"a":"b","c":"d"#),
            r#"{"auth":{"a":"[redacted]","c":"[redacted]"#
        );
    }

    #[test]
    fn url_and_form_parameters_are_hidden() {
        assert_eq!(
            shown("https://a.example/p?q=shoes&access_token=t%201&page=2#id_token=x"),
            "https://a.example/p?q=shoes&access_token=[redacted]&page=2#id_token=[redacted]"
        );
        assert_eq!(
            shown("user=ada&user%5Bpassword%5D=pw&ok=1"),
            "user=ada&user%5Bpassword%5D=[redacted]&ok=1"
        );
        assert_eq!(
            shown("https://ada:pw@a.example/x"),
            "https://[redacted]@a.example/x"
        );
        // A URL and JSON inside a parameter, as a GraphQL GET sends it.
        let out = shown(
            "/g?variables=%7B%22password%22%3A%22pw1%22%2C%22n%22%3A2%7D&next=https%3A%2F%2Fb%2F%3Fsig%3Dabc",
        );
        assert_eq!(
            percent_decode(&out),
            r#"/g?variables={"password":"[redacted]","n":2}&next=https://b/?sig=[redacted]"#
        );
        assert_eq!(shown("/a?next=/b?token=c1"), "/a?next=/b?token=[redacted]");
        // An OAuth code, and codes and flags that are none.
        assert_eq!(shown("/cb?code=c1&state=s"), "/cb?code=[redacted]&state=s");
        assert_eq!(shown("/p?code=DE&token="), "/p?code=DE&token=");
        assert_eq!(shown("/p?t=a%20b+c"), "/p?t=a%20b+c");
    }

    #[test]
    fn tokens_are_known_by_their_shape_under_any_name() {
        let web_token = format!("eyJ{}.eyJ{}.c2ln", "a".repeat(12), "b".repeat(12));
        let issued = format!("ghp_{}", "a1".repeat(18));
        assert_eq!(
            shown(&format!(r#"{{"v":"{web_token}","w":"x {issued}"}}"#)),
            r#"{"v":"[redacted]","w":"x [redacted]"}"#
        );
        assert_eq!(shown("use Bearer abc123/+="), "use Bearer [redacted]");
        assert_eq!(shown("Basic YWRhOnB3"), "Basic [redacted]");
        let prose = "Basic information for the bearer of sk-learn";
        assert_eq!(shown(prose), prose);
    }

    #[test]
    fn a_mark_and_a_flag_stay_as_they_are() {
        let s = r#"{"password":"[secret]","credentials":"true","u":"/?token=[secret]"}"#;
        assert_eq!(shown(s), s);
        let mut value = "true".to_owned();
        header("Access-Control-Allow-Credentials", &mut value);
        assert_eq!(value, "true");
        let mut value = "a=1; b=2".to_owned();
        header("cookie", &mut value);
        assert_eq!(value, REDACTED);
    }

    /// A page chooses this text, so no shape of it may take long.
    #[test]
    fn hostile_text_is_matched_quickly() {
        let mib = 1 << 20;
        let started = Instant::now();
        for unit in [
            "\"token\":{",
            "\"token\":[\"",
            ":",
            "\":",
            "token:'",
            "=",
            "?a=",
            "a=%25",
            "?token=",
            "://",
            "\\",
            "\\\"a\\\":",
            "eyJ",
            "Bearer ",
            "é:é=",
        ] {
            let mut s = unit.repeat(mib / unit.len());
            text(&mut s);
        }
        for (start, unit) in [("a=", "%25"), ("\"token\":{", "\\"), ("\"token\":[", "-")] {
            let mut s = format!("{start}{}", unit.repeat(mib / unit.len()));
            text(&mut s);
        }
        let took = started.elapsed();
        assert!(took < Duration::from_secs(20), "{took:?}");
    }
}
