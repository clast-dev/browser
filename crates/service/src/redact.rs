//! Credentials in what a reply shows of a page's traffic: values whose name
//! says they are one, and text with a known token's shape, read
//! [`REDACTED`]. Names stay. Values the service knows (workflow secrets,
//! password fields) are [`crate::secrets`]'s, which runs first.
//!
//! The rules look at each `name: value` and `name=value` on its own instead
//! of parsing a document, so a body that was cut or is a script with JSON in
//! it is covered the same way. They look at the text with its escapes decoded
//! too ([`View`]): JSON in a string, a URL in a parameter.

use std::borrow::Cow;
use std::ops::Range;

use base64::Engine as _;
use clast_browser_protocol::{REDACTED, SECRET_MARK};

use crate::decoded::View;

/// Longest name looked at.
const MAX_NAME: usize = 256;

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

/// Hides the header `name`'s value if the name says so. What else is in a
/// value is [`text`]'s, here and in [`parameter`].
pub(crate) fn header(name: &str, value: &mut String) {
    if is_secret(name) && hides(value) {
        *value = REDACTED.to_owned();
    }
}

/// Values a credential header can expose if the page copies them somewhere
/// without the header name. The flag identifies values with a credential name,
/// including cookies whose own name suggests a credential.
pub(crate) fn header_values<'a>(name: &str, value: &'a str) -> Vec<(Cow<'a, str>, bool)> {
    let value = value.trim();
    if !is_secret(name) || !hides(value) {
        return Vec::new();
    }
    let cookie = |pair: &'a str| {
        let (key, value) = pair.trim().split_once('=')?;
        Some((
            Cow::Borrowed(value.trim().trim_matches('"')),
            is_secret(key.trim()),
        ))
    };
    if name.eq_ignore_ascii_case("cookie") {
        return value.split([';', '\n']).filter_map(cookie).collect();
    }
    if name.eq_ignore_ascii_case("set-cookie") {
        return value
            .lines()
            .filter_map(|line| cookie(line.split(';').next()?))
            .collect();
    }
    let mut values = vec![Cow::Borrowed(value)];
    if let Some((scheme, credential)) = value.split_once(char::is_whitespace)
        && scheme
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"!#$%&'*+-.^_`|~".contains(&b))
    {
        let credential = credential.trim();
        values.push(Cow::Borrowed(credential));
        if scheme.eq_ignore_ascii_case("basic") {
            use base64::engine::general_purpose::{STANDARD, STANDARD_NO_PAD};
            if let Ok(decoded) = STANDARD
                .decode(credential)
                .or_else(|_| STANDARD_NO_PAD.decode(credential))
                && let Some(colon) = decoded.iter().position(|&b| b == b':')
            {
                let password = &decoded[colon + 1..];
                let secret = if password.is_empty() {
                    &decoded[..colon]
                } else {
                    password
                };
                values.push(Cow::Owned(String::from_utf8_lossy(secret).into_owned()));
            }
        } else {
            values.extend(auth_parameters(credential).map(Cow::Borrowed));
        }
    }
    values.into_iter().map(|value| (value, true)).collect()
}

fn auth_parameters(mut rest: &str) -> impl Iterator<Item = &str> {
    std::iter::from_fn(move || {
        rest = rest.trim_start();
        let key = rest.find(|c: char| !c.is_ascii_alphanumeric() && !matches!(c, '_' | '-'))?;
        let param = rest[key..].trim_start().strip_prefix('=')?.trim_start();
        let (value, tail) = if let Some((at, end)) = string(param, 0) {
            (&param[at], &param[end..])
        } else {
            param.split_at(param.find(',').unwrap_or(param.len()))
        };
        let name = &rest[..key];
        rest = tail.trim_start().strip_prefix(',').unwrap_or_default();
        Some((name, value.trim()))
    })
    .filter_map(|(name, value)| {
        let name = name.to_ascii_lowercase();
        (matches!(name.as_str(), "response" | "nonce" | "cnonce" | "opaque") || is_secret(&name))
            .then_some(value)
    })
}

/// The same for the decoded query parameter or form field `name`. `oauth`:
/// [`is_oauth`] of all the names it came with.
pub(crate) fn parameter(name: &str, value: &mut String, oauth: bool) {
    if is_secret_parameter(&decoded(name), oauth) && hides(value) {
        *value = REDACTED.to_owned();
    }
}

/// Whether parameters with these names are part of an OAuth exchange, whose
/// `code` is short-lived but signs in. Other codes are no secret.
pub(crate) fn is_oauth<'a>(mut names: impl Iterator<Item = &'a str>) -> bool {
    names.any(|n| matches!(n, "state" | "grant_type" | "code_verifier" | "client_id"))
}

pub(crate) fn is_secret_parameter(name: &str, oauth: bool) -> bool {
    is_secret(name) || name == "key" || (oauth && name == "code")
}

/// Any text: a URL, a body, a script.
pub(crate) fn text(s: &mut String) {
    let spans = spans(s);
    replace(s, spans);
}

/// What [`text`] replaces in `s`, in no order; spans can overlap.
pub(crate) fn spans(s: &str) -> Vec<Span> {
    let views = View::all(s);
    let oauth = (views.iter()).any(|v| is_oauth(v.text.split(['?', '&', '#', '='])));
    // `state` and `client_id` are ordinary members, and so is an error's
    // `code`: JSON needs a name that only a token request has.
    let token_request = ["\"grant_type\"", "\"code_verifier\""];
    let token_request = (views.iter()).any(|v| token_request.iter().any(|n| v.text.contains(n)));
    let mut spans = Vec::new();
    for view in &views {
        members(view, s, token_request, &mut spans);
        let text = view.text.as_str();
        let found = parameters(text, oauth).into_iter();
        let found = found.chain(logins(text)).chain(tokens(text));
        spans.extend(found.map(|at| Span::new(view.original(at))));
    }
    spans
}

/// Whether a value has anything to hide: a flag or an empty value has not,
/// and a mark already there stays the one it is.
pub(crate) fn hides(value: &str) -> bool {
    !matches!(
        value,
        "" | "true" | "false" | "null" | "undefined" | REDACTED | SECRET_MARK
    )
}

pub(crate) fn is_secret(name: &str) -> bool {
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

/// A part of the text and what replaces it.
pub(crate) struct Span {
    pub at: Range<usize>,
    pub with: String,
}

impl Span {
    fn new(at: Range<usize>) -> Self {
        Span {
            at,
            with: REDACTED.to_owned(),
        }
    }
}

/// Replaces each span, overlapping ones together.
fn replace(s: &mut String, mut spans: Vec<Span>) {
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
        }
        done = done.max(at.end);
    }
    out += &s[done..];
    *s = out;
}

/// Adds the values of secret `name: value` members of `view`, as JSON,
/// JavaScript and GraphQL write them. `original` is the text `view` is of.
fn members(view: &View, original: &str, oauth: bool, spans: &mut Vec<Span>) {
    let s = view.text.as_str();
    let mut from = 0;
    // Where the last container of token counts ends.
    let mut counted = 0;
    while let Some(colon) = s[from..].find(':').map(|at| from + at) {
        from = colon + 1;
        let Some((name_at, quote)) = name_before(s, colon) else {
            continue;
        };
        let name = decoded(&s[name_at.clone()]);
        if !is_secret(&name) && !(oauth && name == "code") {
            continue;
        }
        let at = skip_space(s.as_bytes(), colon + 1);
        // What reads the same one decoding earlier was found there, where
        // quotes inside its value were still escaped.
        if !view.is_new(name_at.start.saturating_sub(1)..(at + 1).min(s.len())) {
            continue;
        }
        let mut found = Vec::new();
        // A count of tokens is no token; other numbers beside it may be
        // secret by their own names.
        let counts = !is_secret(&name) || words(&name).iter().any(|w| w == "tokens");
        match s.as_bytes().get(at) {
            // Its strings were found with the container's around it.
            Some(b'{' | b'[') if counts && at < counted => continue,
            Some(b'{' | b'[') if counts => counted = inside(s, at, &mut found),
            Some(b'{' | b'[') => from = inside(s, at, &mut found),
            _ => from = scalar(s, at, &mut found).unwrap_or(from),
        }
        // A number becomes a string, so that JSON stays JSON.
        let quote = quote.map_or("", |at| &original[view.original(at)]);
        for (at, kind) in found {
            let at = view.original(at);
            spans.extend(match kind {
                Kind::String => Some(Span::new(at)),
                Kind::Number if counts => None,
                Kind::Number => Some(Span {
                    at,
                    with: format!("{quote}{REDACTED}{quote}"),
                }),
            });
        }
    }
}

enum Kind {
    String,
    Number,
}

/// `name` with every escape in it decoded.
fn decoded(name: &str) -> Cow<'_, str> {
    if !name.contains(['\\', '&', '%']) {
        return Cow::Borrowed(name);
    }
    let decoded = View::all(name).pop().map(|v| v.text);
    Cow::Owned(decoded.unwrap_or_default())
}

/// The name that ends at `colon`, and its closing `"` if it has one.
fn name_before(s: &str, colon: usize) -> Option<(Range<usize>, Option<Range<usize>>)> {
    let b = s.as_bytes();
    let mut end = colon;
    while end > 0 && b[end - 1].is_ascii_whitespace() && colon - end < MAX_NAME {
        end -= 1;
    }
    let first = end.saturating_sub(MAX_NAME);
    let last = end.checked_sub(1)?;
    let quote = b[last];
    let (name, quote) = if matches!(quote, b'"' | b'\'') {
        // An escaped quote is one once it is decoded.
        if last > 0 && b[last - 1] == b'\\' {
            return None;
        }
        let start = (first..last).rev().find(|&i| b[i] == quote)? + 1;
        (start..last, (quote == b'"').then_some(last..end))
    } else {
        let part = |c: u8| c.is_ascii_alphanumeric() || matches!(c, b'_' | b'$' | b'-');
        let start = (first..end).rev().find(|&i| !part(b[i]));
        (start.map_or(first, |i| i + 1)..end, None)
    };
    (!name.is_empty() && s.is_char_boundary(name.start)).then_some((name, quote))
}

fn skip_space(b: &[u8], mut at: usize) -> usize {
    while b.get(at).is_some_and(u8::is_ascii_whitespace) {
        at += 1;
    }
    at
}

/// The string or number at `at`, added to `found` if there is something to
/// hide, and where it ends. `None` when neither is there.
fn scalar(s: &str, at: usize, found: &mut Vec<(Range<usize>, Kind)>) -> Option<usize> {
    let b = s.as_bytes();
    if let Some((content, end)) = string(s, at) {
        if hides(&s[content.clone()]) {
            found.push((content, Kind::String));
        }
        return Some(end);
    }
    let first = at + usize::from(b.get(at) == Some(&b'-'));
    if !b.get(first).is_some_and(u8::is_ascii_digit) {
        return None;
    }
    let part = |c: &u8| c.is_ascii_digit() || matches!(c, b'-' | b'+' | b'.' | b'e' | b'E');
    let end = first + b[first..].iter().take_while(|c| part(c)).count();
    found.push((at..end, Kind::Number));
    Some(end)
}

/// The content of the string literal at `at`, and where the literal ends:
/// the end of the text when it was cut.
fn string(s: &str, at: usize) -> Option<(Range<usize>, usize)> {
    let b = s.as_bytes();
    let quote = *b.get(at)?;
    if !matches!(quote, b'"' | b'\'' | b'`') {
        return None;
    }
    // A GraphQL block string.
    if let Some(block) = s[at..].strip_prefix("\"\"\"") {
        let start = at + 3;
        let len = block.find("\"\"\"");
        return Some(match len {
            Some(len) => (start..start + len, start + len + 3),
            None => (start..s.len(), s.len()),
        });
    }
    let mut i = at + 1;
    while i < b.len() && b[i] != quote {
        i += if b[i] == b'\\' { 2 } else { 1 };
    }
    let end = i.min(b.len());
    // Past an escaped character of several bytes, or a text cut in an escape.
    let end = (end..=b.len()).find(|&i| s.is_char_boundary(i))?;
    Some((at + 1..end, (end + 1).min(b.len())))
}

/// Every value inside the object or array at `at`; returns where it ends.
fn inside(s: &str, at: usize, found: &mut Vec<(Range<usize>, Kind)>) -> usize {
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
            b'"' | b'\'' | b'`' | b'-' | b'0'..=b'9' => {
                let before = found.len();
                if let Some(end) = scalar(s, i, found) {
                    // A name, not a value.
                    if b.get(skip_space(b, end)) == Some(&b':') {
                        found.truncate(before);
                    }
                    i = end;
                    continue;
                }
            }
            _ => {}
        }
        i += 1;
    }
    b.len()
}

/// Values of secret `name=value` parameters of URLs and form bodies.
fn parameters(s: &str, oauth: bool) -> Vec<Range<usize>> {
    let b = s.as_bytes();
    let mut found = Vec::new();
    let mut from = 0;
    // Where the current value ends. It stays valid for later names in the
    // same value (`next=/a?token=b`), so each byte is looked at once.
    let mut end = 0;
    while let Some(eq) = s[from..].find('=').map(|at| from + at) {
        from = eq + 1;
        let first = eq.saturating_sub(MAX_NAME);
        // Without `(`, `)` and `,`, a name would run across a script's
        // expressions: `a&&(b.token=c`.
        let part = |c: u8| !c.is_ascii_whitespace() && !b"?&#;=\"'<>\\`(),".contains(&c);
        let start = (first..eq)
            .rev()
            .find(|&i| !part(b[i]))
            .map_or(first, |i| i + 1);
        if start == eq || !s.is_char_boundary(start) {
            continue;
        }
        let name = decoded(&s[start..eq]);
        let secret = match start.checked_sub(1).map(|i| b[i]) {
            None | Some(b'?' | b'&' | b'#') => is_secret_parameter(&name, oauth),
            // `/page;jsessionid=1`. In a script, a statement ends there.
            Some(b';') => words(&name).concat().ends_with("sessionid"),
            _ => false,
        };
        if !secret {
            continue;
        }
        if end <= eq {
            let stops = |&i: &usize| b[i].is_ascii_whitespace() || is_around(b, i, b"&#\"<>");
            end = (eq + 1..b.len()).find(stops).unwrap_or(b.len());
        }
        if hides(&s[eq + 1..end]) {
            found.push(eq + 1..end);
            from = end;
        }
    }
    found
}

/// Whether the byte at `i` is one of `delimiters`, or belongs to the string
/// around a URL: a quote that may be part of a URL as well ends one before
/// what follows a string in a script or markup, and a backslash where it is
/// an escape.
fn is_around(b: &[u8], i: usize, delimiters: &[u8]) -> bool {
    let next = b.get(i + 1);
    match b[i] {
        b'\'' | b'`' => next.is_none_or(|c| c.is_ascii_whitespace() || b"),;:+]}>".contains(c)),
        b'\\' => next.is_none_or(|c| b"\"'`\\/nrtbfux".contains(c)),
        c => delimiters.contains(&c),
    }
}

/// `user:password` in `scheme://user:password@host`.
fn logins(s: &str) -> impl Iterator<Item = Range<usize>> + '_ {
    let b = s.as_bytes();
    s.match_indices("://").filter_map(move |(at, sep)| {
        let start = at + sep.len();
        let ends = |&i: &usize| b[i].is_ascii_whitespace() || is_around(b, i, b"/?#\"<>");
        let end = (start..b.len()).find(ends).unwrap_or(b.len());
        let login = start + s[start..end].rfind('@')?;
        hides(&s[start..login]).then_some(start..login)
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
            // A form writes the space as `+`.
            let rest = s[run.end..].strip_prefix([' ', '+'])?;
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
    use crate::secrets::{cost_ratio, percent_decode};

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
        for (sent, expected) in [
            (
                r#"{"user":"ada","password":"a\"b","n":[{"deep":{"accessToken" : "t-1"}}],"pin":1234,"token_type":"bearer"}"#,
                r#"{"user":"ada","password":"[redacted]","n":[{"deep":{"accessToken" : "[redacted]"}}],"pin":"[redacted]","token_type":"bearer"}"#,
            ),
            (
                r#"{"in":"{\"pin\": 12,\"n\":3}"}"#,
                r#"{"in":"{\"pin\": \"[redacted]\",\"n\":3}"}"#,
            ),
            // Everything under a secret name, but its names and flags, and
            // nothing after it.
            (
                r#"{"auth":{"id":7,"v":["a\"b","c"],"ok":true,"x":null},"after":"stays"}"#,
                r#"{"auth":{"id":"[redacted]","v":["[redacted]","[redacted]"],"ok":true,"x":null},"after":"stays"}"#,
            ),
            (
                r#"{"max_tokens":100,"tokens":["a1"]}"#,
                r#"{"max_tokens":100,"tokens":["[redacted]"]}"#,
            ),
            (
                r#"{"grant_type":"authorization_code","code":"4/0Ab"}"#,
                r#"{"grant_type":"authorization_code","code":"[redacted]"}"#,
            ),
            (
                r#"{"tokens":{"pin":123,"total":5},"tokens_used":7,"input_tokens_details":{"cached":2}}"#,
                r#"{"tokens":{"pin":"[redacted]","total":5},"tokens_used":7,"input_tokens_details":{"cached":2}}"#,
            ),
            (
                "{auth: {v: `hunter2`}, q: `stays`}",
                "{auth: {v: `[redacted]`}, q: `stays`}",
            ),
        ] {
            assert_eq!(shown(sent), expected);
        }
        for harmless in [
            r#"{"code":"DE","state":"BY"}"#,
            r#"{"client_id":"app","error":{"code":401,"type":"x"},"code":"invalid_request"}"#,
            r#"{"grant_type":"x","code":401}"#,
            ";key=f(e);x=y;token=e.data;g(function(){return a})",
            "e&&(r.token=n.value,o(r),c.x=1,d(function(){return 5}));",
        ] {
            assert_eq!(shown(harmless), harmless);
        }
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
        for (sent, expected) in [
            (
                r#"a 5" tv; it's {token: 'x9', q: "y"}"#,
                r#"a 5" tv; it's {token: '[redacted]', q: "y"}"#,
            ),
            (
                r#"mutation { login(user: "ada", password: "pw1") { id } }"#,
                r#"mutation { login(user: "ada", password: "[redacted]") { id } }"#,
            ),
            (
                r#"{"query":"{ login(password: \"\"\"pw1\"\"\", pin: 1234) }"}"#,
                r#"{"query":"{ login(password: \"\"\"[redacted]\"\"\", pin: [redacted]) }"}"#,
            ),
            (
                r#"{"a":1,"secret":"half a val"#,
                r#"{"a":1,"secret":"[redacted]"#,
            ),
            (
                r#"{"auth":{"a":"b","c":"d"#,
                r#"{"auth":{"a":"[redacted]","c":"[redacted]"#,
            ),
            (r#"{"secret":"é\é"#, r#"{"secret":"[redacted]"#),
            (
                "<a data-x='{&quot;token&quot;:&quot;t1&quot;}'>",
                "<a data-x='{&quot;token&quot;:&quot;[redacted]&quot;}'>",
            ),
        ] {
            assert_eq!(shown(sent), expected);
        }
    }

    /// What servers escape though JSON does not ask for it. `~` stands for a
    /// backslash.
    #[test]
    fn escapes_hide_nothing_from_the_rules() {
        for (sent, expected) in [
            (
                r#"{"p~u0061ssword":"x~"1"}"#,
                r#"{"p~u0061ssword":"[redacted]"}"#,
            ),
            (
                r#"{"n":"http://x/cb?x=1~u0026access_token=c1~u0026y=2"}"#,
                r#"{"n":"http://x/cb?x=1~u0026access_token=[redacted]~u0026y=2"}"#,
            ),
            (
                r#"{"n":"https://a/cb?access_token~u003dabc"}"#,
                r#"{"n":"https://a/cb?access_token~u003d[redacted]"}"#,
            ),
            (
                r#"{"n":"/cb?token=ab~/cd","u":"https:~/~/ada:pw@db~/x"}"#,
                r#"{"n":"/cb?token=[redacted]","u":"https:~/~/[redacted]@db~/x"}"#,
            ),
            // The value's own percent-encoding is part of it.
            (
                r#"{"s":"{~"auth~":~"%7B%22a%22%3A%22abc%22%7D~"}","q":"stays"}"#,
                r#"{"s":"{~"auth~":~"[redacted]~"}","q":"stays"}"#,
            ),
            (
                r#"{"dsn":"postgres:~/~/ada:pa%2Fs%23s9@db~/x"}"#,
                r#"{"dsn":"postgres:~/~/[redacted]@db~/x"}"#,
            ),
            (
                "/x?a=1~u0026password=ab%26cd%20ef~u0026b=2",
                "/x?a=1~u0026password=[redacted]~u0026b=2",
            ),
            ("?token=ab~cd&b=2", "?token=[redacted]&b=2"),
            (
                r#"{"log":"got:~nBearer abc123~nghp_a1a1a1a1a1a1a1a1a1a1"}"#,
                r#"{"log":"got:~nBearer [redacted]~n[redacted]"}"#,
            ),
        ] {
            let (sent, expected) = (sent.replace('~', "\\"), expected.replace('~', "\\"));
            assert_eq!(shown(&sent), expected);
        }
    }

    #[test]
    fn url_and_form_parameters_are_hidden() {
        for (sent, expected) in [
            (
                "https://a.example/p?q=shoes&access_token=t%201&page=2#id_token=x",
                "https://a.example/p?q=shoes&access_token=[redacted]&page=2#id_token=[redacted]",
            ),
            (
                "user=ada&user%5Bpassword%5D=p%26w&ok=1",
                "user=ada&user%5Bpassword%5D=[redacted]&ok=1",
            ),
            ("a=1&password=o'brien1&b=2", "a=1&password=[redacted]&b=2"),
            ("f('/a?token=b1')", "f('/a?token=[redacted]')"),
            ("?form:password=pw", "?form:password=[redacted]"),
            (
                "?my/token=a1&user{password}=b`c&a@token=d1",
                "?my/token=[redacted]&user{password}=[redacted]&a@token=[redacted]",
            ),
            ("/p;jsessionid=A1?q=1", "/p;jsessionid=[redacted]"),
            ("https://ada:o'b9@db/x", "https://[redacted]@db/x"),
            (
                "?%7B%22token%22%3A%22t1%22%7D",
                "?%7B%22token%22%3A%22[redacted]%22%7D",
            ),
            (
                "https://ada:pw@a.example/x",
                "https://[redacted]@a.example/x",
            ),
            ("/a?next=/b?token=c1", "/a?next=/b?token=[redacted]"),
            ("/x%3Aghp_a1a1a1a1a1a1a1a1a1a1", "/x%3A[redacted]"),
            ("?h=Bearer+abc123", "?h=Bearer+[redacted]"),
            // An OAuth code, and codes and flags that are none.
            ("/cb?code=c1&state=s", "/cb?code=[redacted]&state=s"),
            ("/cb?code=c1&amp;state=s", "/cb?code=[redacted]&amp;state=s"),
            ("/p?code=DE&token=", "/p?code=DE&token="),
            ("/p?t=a%20b+c", "/p?t=a%20b+c"),
        ] {
            assert_eq!(shown(sent), expected);
        }
        // A URL and JSON inside a parameter, as a GraphQL GET sends it.
        let out = shown(
            "/g?variables=%7B%22password%22%3A%22pw1%22%2C%22pin%22%3A2%7D&next=https%3A%2F%2Fb%2F%3Fsig%3Dabc",
        );
        assert_eq!(
            percent_decode(&out),
            r#"/g?variables={"password":"[redacted]","pin":"[redacted]"}&next=https://b/?sig=[redacted]"#
        );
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
        let size = 1 << 18;
        let line = "- link \"Next page\" /url: \"/next?a=1+2\"\n";
        let plain = line.repeat(size / line.len());
        let units = [
            "\"token\":{",
            "\"tokens\":{",
            "\"tokens\":{\"pin\":[",
            "\"token\":[\"",
            "\"token\":\"\"\"",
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
        ];
        let after = [
            ("a=", "%25"),
            ("\"token\":{", "\\"),
            ("\"token\":[", "-"),
            ("%", "25"),
            ("?token=", "'a"),
        ];
        for (start, unit) in units.map(|unit| ("", unit)).into_iter().chain(after) {
            let s = format!("{start}{}", unit.repeat(size / unit.len()));
            let ratio = cost_ratio(|| text(&mut s.clone()), || text(&mut plain.clone()));
            assert!(ratio < 20.0, "{start}{unit}: {ratio:.1} times the cost");
        }
    }
}
