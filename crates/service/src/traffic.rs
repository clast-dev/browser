//! Replies about a tab's traffic: the request list, one connection's
//! messages, one request's details and response bodies. [`list`],
//! [`messages`] and [`details`] shape what the engine recorded; [`show`]
//! hides credentials in all of them and only then filters and cuts, so that
//! neither a search nor a size can be used to guess a hidden value.

use clast_browser_engine::{self as engine, TrafficPoint};
use clast_browser_protocol::{
    FormField, FormFile, NamedValue, NetworkLog, NetworkMessage, NetworkMessages, NetworkRequest,
    Reply, RequestBody, RequestDetails, RequestRule, RequestStep, RequestTiming, ScriptPosition,
};

use crate::{redact, secrets};

/// What the request asked of the reply that [`finish`] applies.
#[derive(Default)]
pub(crate) struct Asked {
    pub url_contains: Option<String>,
    /// For bodies and messages.
    pub max_bytes: usize,
}

/// A point as clients hold it. Its dots tell it from an action id, which
/// has none.
pub(crate) fn cursor(p: TrafficPoint) -> String {
    let TrafficPoint {
        log,
        documents,
        requests,
        messages,
    } = p;
    format!("{log:x}.{documents}.{requests}.{messages}")
}

/// The point of a [`cursor`]; `None` for any other text.
pub(crate) fn point(cursor: &str) -> Option<TrafficPoint> {
    let mut parts = cursor.split('.');
    let log = u32::from_str_radix(parts.next()?, 16).ok()?;
    let mut count = || parts.next()?.parse::<u64>().ok();
    let point = TrafficPoint {
        log,
        documents: count()?,
        requests: count()?,
        messages: count()?,
    };
    parts.next().is_none().then_some(point)
}

pub(crate) fn list(traffic: engine::Traffic, failed_only: bool) -> NetworkLog {
    let requests = traffic.recorded.entries.into_iter();
    let failed = |r: &engine::NetworkRequest| {
        r.failure.is_some() || r.status.is_some_and(|status| status >= 400)
    };
    NetworkLog {
        requests: requests
            .filter(|r| !failed_only || failed(r))
            .map(|r| NetworkRequest {
                id: r.id,
                method: r.method,
                url: r.url,
                resource_type: r.resource_type,
                status: r.status,
                mime_type: r.mime_type,
                failure: r.failure,
                script: r.script.map(position),
                messages: r.messages,
            })
            .collect(),
        missed_events: traffic.recorded.missed_events,
        cursor: traffic.now.map(cursor),
        dropped: traffic.dropped,
        navigated: traffic.navigated,
    }
}

/// The newest `limit` of them, and no more than [`crate::MAX_BODY`] bytes of
/// text: hiding credentials costs time for each byte.
pub(crate) fn messages(
    request: String,
    nonce: String,
    mut m: engine::Messages,
    limit: usize,
) -> NetworkMessages {
    let mut bytes = 0;
    let fits = m.entries.iter().rev().take(limit).take_while(|m| {
        bytes += m.text.as_ref().map_or(0, String::len);
        bytes <= crate::MAX_BODY as usize
    });
    let left_out = m.entries.len() - fits.count();
    let shown = m.entries.drain(left_out..);
    NetworkMessages {
        request,
        origin: String::new(),
        nonce,
        messages: shown
            .map(|m| NetworkMessage {
                sent: m.sent,
                event: m.event,
                truncated: m.text.as_ref().is_some_and(|t| (t.len() as u64) < m.size),
                text: m.text,
                size: m.size,
            })
            .collect(),
        url: m.url,
        open: m.open,
        left_out: left_out as u64,
        dropped: m.dropped,
        cursor: cursor(m.now),
        missed_events: m.missed_events,
    }
}

/// The rule with its URL as the browser sends it, or why it is refused. A
/// `*` in the host leaves nothing to look up.
pub(crate) fn sent_form(rule: RequestRule) -> Result<RequestRule, String> {
    let mut rule = rule.checked()?;
    let host = rule.url.split('/').nth(2).unwrap_or_default();
    if !rule.url.starts_with('*') && !host.contains('*') {
        let url = url::Url::parse(&rule.url).map_err(|e| format!("url: {e}"))?;
        rule.url = url.into();
    }
    Ok(rule)
}

fn position(s: engine::ScriptPosition) -> ScriptPosition {
    ScriptPosition {
        url: s.url,
        function: s.function,
        line: s.line,
        column: s.column,
    }
}

pub(crate) fn details(id: String, nonce: String, d: engine::RequestDetails) -> RequestDetails {
    let pairs = |headers: Vec<(String, String)>| {
        let pair = |(name, value)| NamedValue { name, value };
        headers.into_iter().map(pair).collect::<Vec<_>>()
    };
    let steps: Vec<_> = d
        .steps
        .into_iter()
        .map(|s| {
            let (path, query) = match url::Url::parse(&s.url) {
                Ok(url) => (url.path().to_owned(), named(url.query_pairs())),
                Err(_) => (s.url.clone(), Vec::new()),
            };
            let body = s.body.map(|mut sent| {
                const REQUEST_BODY_LIMIT: usize = 64 << 10;
                if let Some(bytes) = &mut sent.bytes
                    && bytes.len() > REQUEST_BODY_LIMIT
                {
                    bytes.truncate(REQUEST_BODY_LIMIT);
                    sent.truncated = true;
                }
                body(sent, &s.request_headers)
            });
            RequestStep {
                method: s.method,
                path,
                query,
                body,
                request_headers: pairs(s.request_headers),
                status: s.status,
                response_headers: pairs(s.response_headers),
                url: s.url,
            }
        })
        .collect();
    RequestDetails {
        id,
        origin: String::new(),
        nonce,
        steps,
        resource_type: d.resource_type,
        mime_type: d.mime_type,
        failure: d.failure,
        script: d.script.map(position),
        timing: RequestTiming {
            started_at_ms: d.started_at_ms,
            response_ms: d.response_ms,
            finished_ms: d.finished_ms,
        },
        missed_events: d.missed_events,
    }
}

fn named<'a>(
    pairs: impl Iterator<Item = (std::borrow::Cow<'a, str>, std::borrow::Cow<'a, str>)>,
) -> Vec<NamedValue> {
    pairs
        .map(|(name, value)| NamedValue {
            name: name.into_owned(),
            value: value.into_owned(),
        })
        .collect()
}

pub(crate) fn body(sent: engine::SentBody, headers: &[(String, String)]) -> RequestBody {
    let content_type = headers
        .iter()
        .find(|(name, _)| name.eq_ignore_ascii_case("content-type"))
        .map(|(_, value)| value.clone());
    let kind = content_type.as_deref().unwrap_or("").to_ascii_lowercase();
    let (mut text, mut fields) = (None, None);
    if let Some(bytes) = sent.bytes {
        // Some scripts send JSON under a form's type, which is their default.
        let json = matches!(bytes.trim_ascii_start(), [b'{' | b'[', ..]);
        if kind.starts_with("application/x-www-form-urlencoded") && !json {
            let field = |p: NamedValue| FormField {
                name: p.name,
                value: p.value,
                file: None,
            };
            let pairs = named(url::form_urlencoded::parse(&bytes));
            fields = Some(pairs.into_iter().map(field).collect());
        } else if kind.starts_with("multipart/form-data") {
            // The boundary's case matters.
            let boundary = content_type.as_deref().and_then(boundary);
            fields = boundary.map(|b| multipart(&bytes, b));
        } else {
            text = plain_text(bytes).ok();
        }
    }
    RequestBody {
        truncated: sent.truncated && (text.is_some() || fields.is_some()),
        content_type,
        size: sent.size,
        text,
        fields,
    }
}

/// `bytes` as text, without a character cut off at their end; the bytes
/// back when they are binary.
pub(crate) fn plain_text(mut bytes: Vec<u8>) -> Result<String, Vec<u8>> {
    let control = |b: &u8| b.is_ascii_control() && !b"\t\n\r\x0c".contains(b);
    if bytes.iter().any(control) {
        return Err(bytes);
    }
    if let Err(e) = std::str::from_utf8(&bytes) {
        if e.error_len().is_some() {
            return Err(bytes);
        }
        bytes.truncate(e.valid_up_to());
    }
    String::from_utf8(bytes).map_err(|e| e.into_bytes())
}

fn boundary(content_type: &str) -> Option<&str> {
    let at = content_type.to_ascii_lowercase().find("boundary=")? + "boundary=".len();
    let value = content_type[at..]
        .split(';')
        .next()?
        .trim()
        .trim_matches('"');
    (!value.is_empty()).then_some(value)
}

fn find(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    haystack.windows(needle.len()).position(|w| w == needle)
}

fn multipart(bytes: &[u8], boundary: &str) -> Vec<FormField> {
    let mark = format!("--{boundary}");
    let next = format!("\r\n{mark}");
    let mut fields = Vec::new();
    let mut rest = match find(bytes, mark.as_bytes()) {
        Some(at) => &bytes[at + mark.len()..],
        None => return fields,
    };
    // A part's head follows the boundary's line end; `--` ends the form.
    while let Some(part) = rest.strip_prefix(b"\r\n") {
        let Some(head) = find(part, b"\r\n\r\n") else {
            break;
        };
        let content = &part[head + 4..];
        let end = find(content, next.as_bytes());
        let value = &content[..end.unwrap_or(content.len())];
        fields.extend(form_part(&String::from_utf8_lossy(&part[..head]), value));
        let Some(end) = end else {
            break;
        };
        rest = &content[end + next.len()..];
    }
    fields
}

fn form_part(head: &str, value: &[u8]) -> Option<FormField> {
    let header = |name: &str| {
        head.lines()
            .filter_map(|l| l.split_once(':'))
            .find(|(n, _)| n.trim().eq_ignore_ascii_case(name))
            .map(|(_, v)| v.trim())
    };
    let disposition = header("content-disposition")?;
    let (_, name) = disposition.split_once(" name=\"")?;
    let name = name.split('"').next()?.to_owned();
    let content_type = header("content-type").map(str::to_owned);
    let text = plain_text(value.to_vec()).ok();
    match text {
        Some(value) if !disposition.contains("; filename") => Some(FormField {
            name,
            value,
            file: None,
        }),
        _ => Some(FormField {
            name,
            value: String::new(),
            file: Some(FormFile {
                content_type,
                size: value.len() as u64,
            }),
        }),
    }
}

/// Every string of a listed request the page or the server chose.
pub(crate) fn each_listed(r: &mut NetworkRequest, f: &mut dyn FnMut(&mut String)) {
    for s in [&mut r.method, &mut r.url, &mut r.resource_type] {
        f(s);
    }
    if let Some(s) = &mut r.script {
        f(&mut s.url);
        f(&mut s.function);
    }
    r.mime_type.iter_mut().chain(&mut r.failure).for_each(f);
}

/// The same for a connection's messages.
pub(crate) fn each_message(m: &mut NetworkMessages, f: &mut dyn FnMut(&mut String)) {
    f(&mut m.url);
    for m in &mut m.messages {
        m.event.iter_mut().chain(&mut m.text).for_each(&mut *f);
    }
}

/// Every string of `d` the page or the server chose, names included.
pub(crate) fn each_string(d: &mut RequestDetails, f: &mut dyn FnMut(&mut String)) {
    f(&mut d.resource_type);
    d.mime_type
        .iter_mut()
        .chain(&mut d.failure)
        .for_each(&mut *f);
    if let Some(s) = &mut d.script {
        f(&mut s.url);
        f(&mut s.function);
    }
    for step in &mut d.steps {
        for s in [&mut step.method, &mut step.url, &mut step.path] {
            f(s);
        }
        let headers = step.request_headers.iter_mut();
        for pair in headers
            .chain(&mut step.response_headers)
            .chain(&mut step.query)
        {
            f(&mut pair.name);
            f(&mut pair.value);
        }
        if let Some(body) = &mut step.body {
            let strings = body.content_type.iter_mut();
            strings.chain(&mut body.text).for_each(&mut *f);
            for field in body.fields.iter_mut().flatten() {
                f(&mut field.name);
                f(&mut field.value);
                let file = field.file.iter_mut();
                file.flat_map(|file| &mut file.content_type)
                    .for_each(&mut *f);
            }
        }
    }
}

/// `reply` as `tab`'s client may see it. `passwords` are what the tab's
/// password fields held, read after what the reply shows: then it has every
/// value that can be in it.
pub(crate) fn show(
    mut reply: Reply,
    (secrets, tab): (&secrets::Tabs, &str),
    passwords: Vec<String>,
    asked: &Asked,
) -> Reply {
    secrets.hide(tab, &passwords, &mut reply);
    finish(&mut reply, asked);
    reply
}

/// Hides credentials in a traffic reply, then applies what was asked of it.
fn finish(reply: &mut Reply, asked: &Asked) {
    match reply {
        Reply::Network(log) => {
            for r in &mut log.requests {
                each_listed(r, &mut redact::text);
            }
            if let Some(text) = &asked.url_contains {
                log.requests.retain(|r| r.url.contains(text));
            }
        }
        // A rule's URL can name a credential in its query.
        Reply::RequestRules(rules) => {
            rules
                .rules
                .iter_mut()
                .for_each(|r| redact::text(&mut r.url));
        }
        Reply::NetworkMessages(m) => {
            each_message(m, &mut redact::text);
            m.origin = crate::origin(&m.url);
            cut_messages(m, asked.max_bytes);
        }
        Reply::ResponseBody(body) => {
            if let Some(text) = &mut body.text {
                redact::text(&mut text.text);
                redact::text(&mut text.origin);
                body.truncated |= cut_text(&mut text.text, asked.max_bytes);
            }
        }
        Reply::RequestDetails(d) => {
            hide_details(d);
            d.origin = crate::origin(&d.steps[0].url);
            let bodies = d.steps.iter_mut().filter_map(|s| s.body.as_mut());
            bodies.for_each(|b| cut(b, asked.max_bytes));
        }
        _ => {}
    }
}

/// Values split off from their names hide by them first; then every string
/// goes through the rules for text.
fn hide_details(d: &mut RequestDetails) {
    for step in &mut d.steps {
        for h in (step.request_headers.iter_mut()).chain(&mut step.response_headers) {
            redact::header(&h.name, &mut h.value);
        }
        let oauth = redact::is_oauth(step.query.iter().map(|q| q.name.as_str()));
        for q in &mut step.query {
            redact::parameter(&q.name, &mut q.value, oauth);
        }
        if let Some(fields) = step.body.as_mut().and_then(|b| b.fields.as_mut()) {
            let oauth = redact::is_oauth(fields.iter().map(|f| f.name.as_str()));
            for f in fields {
                redact::parameter(&f.name, &mut f.value, oauth);
            }
        }
    }
    each_string(d, &mut redact::text);
}

/// Cuts a body's text, or its fields' names and values together, to `max`.
fn cut(body: &mut RequestBody, max: usize) {
    if let Some(text) = &mut body.text {
        body.truncated |= cut_text(text, max);
    }
    if let Some(fields) = &mut body.fields {
        let mut left = max;
        let mut kept = 0;
        for field in fields.iter_mut() {
            if field.name.len() > left {
                break;
            }
            left -= field.name.len();
            kept += 1;
            if cut_text(&mut field.value, left) {
                body.truncated = true;
                break;
            }
            left -= field.value.len();
        }
        body.truncated |= kept < fields.len();
        fields.truncate(kept);
    }
}

/// Keeps the newest messages whose names and texts fit in `max` together;
/// the newest text is cut if it does not fit alone.
fn cut_messages(m: &mut NetworkMessages, max: usize) {
    let mut left = max;
    let mut kept = 0;
    for message in m.messages.iter_mut().rev() {
        let event = message.event.as_ref().map_or(0, String::len);
        let text = message.text.as_ref().map_or(0, String::len);
        if event + text > left {
            if kept == 0
                && let Some(room) = left.checked_sub(event)
            {
                message.truncated |= message.text.as_mut().is_some_and(|t| cut_text(t, room));
                kept = 1;
            }
            break;
        }
        left -= event + text;
        kept += 1;
    }
    let cut = m.messages.len() - kept;
    m.messages.drain(..cut);
    m.left_out += cut as u64;
}

pub(crate) fn cut_text(text: &mut String, max: usize) -> bool {
    let longer = text.len() > max;
    if longer {
        let mut end = max;
        while !text.is_char_boundary(end) {
            end -= 1;
        }
        text.truncate(end);
    }
    longer
}

#[cfg(test)]
mod tests {
    use super::*;

    fn step(url: &str, content_type: &str, sent: &[u8]) -> engine::RequestStep {
        engine::RequestStep {
            method: "POST".into(),
            url: url.into(),
            request_headers: vec![("content-type".into(), content_type.into())],
            body: Some(engine::SentBody {
                bytes: Some(sent.to_vec()),
                size: Some(sent.len() as u64),
                truncated: false,
            }),
            ..Default::default()
        }
    }

    fn reply(
        step: engine::RequestStep,
        passwords: &[String],
        max_bytes: Option<usize>,
    ) -> RequestStep {
        let d = engine::RequestDetails {
            steps: vec![step],
            resource_type: "Fetch".into(),
            mime_type: None,
            failure: None,
            script: None,
            started_at_ms: None,
            response_ms: None,
            finished_ms: None,
            missed_events: false,
        };
        let reply = Reply::RequestDetails(Box::new(details("1".into(), "n".into(), d)));
        let asked = Asked {
            max_bytes: max_bytes.unwrap_or(usize::MAX),
            ..Default::default()
        };
        let tabs = secrets::Tabs::default();
        let reply = show(reply, (&tabs, "t1"), passwords.to_vec(), &asked);
        match reply {
            Reply::RequestDetails(mut d) => {
                assert_eq!(d.origin, "http://a.example");
                d.steps.remove(0)
            }
            _ => unreachable!(),
        }
    }

    const POINT: TrafficPoint = TrafficPoint {
        log: 0xbeef,
        documents: 1,
        requests: 20,
        messages: 3,
    };

    #[test]
    fn a_cursor_is_no_action_id_and_names_its_point() {
        assert_eq!(cursor(POINT), "beef.1.20.3");
        assert_eq!(point("beef.1.20.3"), Some(POINT));
        for other in [
            "",
            "beef",
            "beef.1.20",
            "beef.1.20.3.4",
            "beef.1.-2.3",
            "x.1.2.3",
        ] {
            assert_eq!(point(other), None, "{other}");
        }
    }

    #[test]
    fn the_newest_messages_fit_and_the_rest_is_counted() {
        let read = |texts: &[&str], limit, max_bytes| {
            let message = |text: &&str| engine::Message {
                sent: false,
                event: None,
                text: Some(text.to_string()),
                size: text.len() as u64,
            };
            let all = engine::Messages {
                url: "ws://a.example/?token=abc".into(),
                entries: texts.iter().map(message).collect(),
                dropped: 0,
                open: true,
                now: POINT,
                missed_events: false,
            };
            let mut reply = Reply::NetworkMessages(messages("1".into(), "n".into(), all, limit));
            let asked = Asked {
                max_bytes,
                ..Default::default()
            };
            finish(&mut reply, &asked);
            let Reply::NetworkMessages(m) = reply else {
                unreachable!()
            };
            assert_eq!(m.url, "ws://a.example/?token=[redacted]");
            assert_eq!(m.origin, "ws://a.example");
            let text = |m: NetworkMessage| (m.text.unwrap(), m.truncated);
            let shown: Vec<_> = m.messages.into_iter().map(text).collect();
            (shown, m.left_out)
        };
        let whole = |t: &str| (t.to_owned(), false);
        let texts = ["one", "two", "three"];
        assert_eq!(
            read(&texts, 2, 100),
            (vec![whole("two"), whole("three")], 1)
        );
        assert_eq!(read(&texts, 9, 8), (vec![whole("two"), whole("three")], 1));
        assert_eq!(read(&texts, 9, 2), (vec![("th".into(), true)], 2));
        assert_eq!(read(&texts, 0, 100), (vec![], 3));
        let long = "- ".repeat(32 << 10);
        let (shown, left_out) = read(&[&*long; 20], 20, usize::MAX);
        assert_eq!((shown.len(), left_out), (16, 4));
    }

    #[test]
    fn an_event_name_counts_and_is_never_cut() {
        for (max, shown, left_out) in [(10, 1, 0), (6, 1, 0), (4, 0, 1)] {
            let event = NetworkMessage {
                sent: false,
                event: Some("price".into()),
                text: Some("12345".into()),
                size: 5,
                truncated: false,
            };
            let mut m = NetworkMessages {
                request: "1".into(),
                origin: String::new(),
                nonce: String::new(),
                url: String::new(),
                open: true,
                messages: vec![event],
                left_out: 0,
                dropped: 0,
                cursor: String::new(),
                missed_events: false,
            };
            cut_messages(&mut m, max);
            assert_eq!((m.messages.len(), m.left_out), (shown, left_out), "{max}");
            let text = m.messages.first().and_then(|m| m.text.as_deref());
            assert_eq!(text.map(str::len), m.messages.first().map(|_| max - 5));
        }
    }

    #[test]
    fn a_list_passes_on_what_it_lacks() {
        let log = list(
            engine::Traffic {
                recorded: engine::Recorded {
                    entries: Vec::new(),
                    missed_events: true,
                },
                now: Some(POINT),
                dropped: 7,
                navigated: true,
            },
            false,
        );
        assert_eq!((log.dropped, log.navigated), (7, true));
        assert!(log.missed_events && log.cursor == Some(cursor(POINT)));
    }

    fn fields(step: &RequestStep) -> Vec<(&str, &str)> {
        let fields = step.body.as_ref().unwrap().fields.as_ref().unwrap();
        fields.iter().map(|f| (&*f.name, &*f.value)).collect()
    }

    #[test]
    fn a_rules_url_is_matched_as_the_browser_sends_it() {
        let sent = |url: &str| {
            let rule = serde_json::json!({ "url": url, "action": "block" });
            sent_form(serde_json::from_value(rule).unwrap()).map(|r| r.url)
        };
        for (given, kept) in [
            ("http://127.1:80", "http://127.0.0.1/"),
            (
                "https://Shop.Example:443/A?b=*",
                "https://shop.example/A?b=*",
            ),
            ("http://a.3m/a/../b*", "http://a.3m/b*"),
            ("http://[0:0::1]:3000/", "http://[::1]:3000/"),
            ("http://a.example/{id}", "http://a.example/%7Bid%7D"),
            ("http://a.example*", "http://a.example*"),
            ("http://localhost:*/x", "http://localhost:*/x"),
            ("*/a/../b", "*/a/../b"),
        ] {
            assert_eq!(sent(given).as_deref(), Ok(kept));
        }
        for bad in ["http://a:99999/", "http://a:x/", "http://1.2.3.999/"] {
            assert!(sent(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn a_url_is_split_and_its_credentials_hidden_in_every_part() {
        let s = step(
            "http://a.example/p/1?q=a%20b&api_key=k1&code=c&state=s",
            "text/plain",
            b"",
        );
        let s = reply(s, &[], None);
        assert_eq!(
            s.url,
            "http://a.example/p/1?q=a%20b&api_key=[redacted]&code=[redacted]&state=s"
        );
        assert_eq!(s.path, "/p/1");
        let query: Vec<_> = s.query.iter().map(|q| (&*q.name, &*q.value)).collect();
        assert_eq!(
            query,
            [
                ("q", "a b"),
                ("api_key", "[redacted]"),
                ("code", "[redacted]"),
                ("state", "s")
            ]
        );
    }

    #[test]
    fn forms_become_fields_and_a_file_only_its_type_and_size() {
        let form = "application/x-www-form-urlencoded";
        let s = reply(
            step("http://a.example/", form, b"user=ada&pw=x+1&n=%C3%A9"),
            &[],
            None,
        );
        assert_eq!(fields(&s), [("user", "ada"), ("pw", "x 1"), ("n", "é")]);

        let multi = "multipart/form-data; boundary=XbY";
        let sent = b"--XbY\r\nContent-Disposition: form-data; name=\"csrf\"\r\n\r\nt1\r\n\
            --XbY\r\nContent-Disposition: form-data; name=\"note\"\r\n\r\ntwo\r\nlines\r\n\
            --XbY\r\nContent-Disposition: form-data; name=\"up\"; filename=\"a.txt\"\r\nContent-Type: text/plain\r\n\r\nfile text\r\n--XbY--\r\n";
        let s = reply(step("http://a.example/", multi, sent), &[], None);
        assert_eq!(
            fields(&s),
            [("csrf", "[redacted]"), ("note", "two\r\nlines"), ("up", "")]
        );
        let file = s.body.unwrap().fields.unwrap().remove(2).file.unwrap();
        assert_eq!(
            (file.content_type.as_deref(), file.size),
            (Some("text/plain"), 9)
        );
    }

    #[test]
    fn a_binary_body_has_only_its_type_and_size() {
        let s = reply(
            step("http://a.example/", "image/png", b"\x89PNG\0\xff"),
            &[],
            None,
        );
        let body = s.body.unwrap();
        assert_eq!((body.text, body.fields, body.size), (None, None, Some(6)));
        assert_eq!(body.content_type.as_deref(), Some("image/png"));
    }

    /// Cut first, a size could end a value where the rules no longer see it.
    #[test]
    fn bodies_are_cut_after_credentials_are_hidden() {
        let json = br#"{"password":"hunter2","q":"shoes"}"#;
        let s = step("http://a.example/", "application/json", json);
        let body = reply(s, &[], Some(16)).body.unwrap();
        assert_eq!(body.text.as_deref(), Some(r#"{"password":"[re"#));
        assert!(body.truncated);
        let form = "application/x-www-form-urlencoded";
        let s = reply(
            step("http://a.example/", form, b"a=12&b=345&c=6"),
            &[],
            Some(5),
        );
        assert_eq!(fields(&s), [("a", "12"), ("b", "3")]);
        assert!(s.body.unwrap().truncated);
        assert_eq!(plain_text(b"caf\xc3".to_vec()).as_deref(), Ok("caf"));
    }

    #[test]
    fn json_under_a_forms_type_and_names_hide_like_the_rest() {
        let form = "application/x-www-form-urlencoded; x=https://a:b@c/?token=t1";
        let json = br#"{"user":"ada","password":"pw1"}"#;
        let s = step("http://a.example/?%7B%22token%22%3A%22t1%22%7D", form, json);
        let s = reply(s, &[], None);
        assert_eq!(
            s.url,
            "http://a.example/?%7B%22token%22%3A%22[redacted]%22%7D"
        );
        assert_eq!(s.query[0].name, r#"{"token":"[redacted]"}"#);
        let body = s.body.unwrap();
        let hidden = r#"{"user":"ada","password":"[redacted]"}"#;
        assert_eq!(body.text.as_deref(), Some(hidden));
        assert!(!body.content_type.unwrap().contains("t1"));

        let multi = "multipart/form-data; boundary=b";
        let sent =
            b"--b\r\nContent-Disposition: form-data; name=\"filename\"\r\n\r\nreport\r\n--b--";
        let s = reply(step("http://a.example/", multi, sent), &[], None);
        assert_eq!(fields(&s), [("filename", "report")]);
    }

    #[test]
    fn a_short_password_hides_where_it_is_a_whole_value() {
        let short = ["123".to_owned()];
        let json = br#"{"x":"123","y":"1234","in":"{\"z\":\"123\"}"}"#;
        let s = step("http://a.example/?a=123&b=1234", "application/json", json);
        let mut s = s;
        let referer = ("Referer".to_owned(), "http://a/?a=123&b=1".to_owned());
        s.request_headers.push(referer);
        let s = reply(s, &short, None);
        assert_eq!(s.request_headers[1].value, "http://a/?a=[secret]&b=1");
        assert_eq!(s.url, "http://a.example/?a=[secret]&b=1234");
        assert_eq!(s.query[0].value, "[secret]");
        assert_eq!(
            s.body.unwrap().text.unwrap(),
            r#"{"x":"[secret]","y":"1234","in":"{\"z\":\"[secret]\"}"}"#
        );
    }
}
