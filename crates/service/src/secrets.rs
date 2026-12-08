//! Secret workflow values (#812 R18): a workflow that names secrets has
//! each value replaced with [`SECRET_MARK`] in everything it returns, in
//! the evidence it keeps, and in its workspace's events while it runs.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::Arc;
use std::time::{Duration, Instant};

use clast_browser_protocol::{
    Dialog, ErrorBody, ErrorCode, Event, Notice, Reply, SECRET_MARK, SecretValue, Untrusted,
    WorkflowReport,
};

use crate::lock;

/// How long a finished workflow's values stay redacted in events: the
/// engine reports a step's navigation or dialog a moment after the step.
const EVENT_GRACE: Duration = Duration::from_secs(2);

/// The shortest start of a value that is redacted where a snapshot string
/// ends. Shorter, it would take letters off ordinary text.
const MIN_CUT: usize = 4;

/// The shortest password field value that is redacted in any text. Shorter,
/// it would take letters off ordinary text: see [`crate::traffic::finish`].
const MIN_PASSWORD: usize = 4;

/// How deep JSON in JSON strings is decoded to look for a value.
const MAX_NESTED: usize = 4;

/// The values one workflow's results must not show, longest first, so a
/// value containing another is replaced whole. Each value is also matched
/// as snapshots render it: with whitespace runs collapsed and trimmed, and
/// JSON-escaped, as they quote names and values. Snapshots cut long names
/// and values (WebKit's `page_dom.js` at 256 UTF-16 units, surrounding text
/// included), so a start of a value of [`MIN_CUT`] characters or more that
/// ends a quoted string, a line (extracts) or the text, is redacted too.
pub(crate) struct Redactor(Vec<String>);

impl Redactor {
    /// `None` for a workflow that names no secrets.
    pub(crate) fn new(secrets: &BTreeMap<String, SecretValue>) -> Option<Arc<Self>> {
        Self::from_values(secrets.values().map(|SecretValue(v)| v.as_str()))
    }

    pub(crate) fn from_values<'a>(values: impl Iterator<Item = &'a str>) -> Option<Arc<Self>> {
        let values = values
            .flat_map(|v| [norm(v), v.to_owned()])
            .flat_map(|v| {
                // A string always serializes, quoted.
                let quoted = serde_json::to_string(&v).unwrap_or_else(|_| "\"\"".into());
                [quoted[1..quoted.len() - 1].to_owned(), v]
            })
            .filter(|v| !v.is_empty());
        Self::of(values)
    }

    /// One redactor for the values of several, so their matches are found
    /// together: applied one after another, a shorter value's replacement
    /// would leave the rest of a longer one.
    pub(crate) fn combined<'a>(redactors: impl IntoIterator<Item = &'a Self>) -> Option<Arc<Self>> {
        Self::of(redactors.into_iter().flat_map(|r| r.0.iter().cloned()))
    }

    fn of(values: impl Iterator<Item = String>) -> Option<Arc<Self>> {
        let mut values: Vec<String> = values.collect();
        values.sort();
        values.sort_by_key(|v| std::cmp::Reverse(v.len()));
        values.dedup();
        (!values.is_empty()).then(|| Arc::new(Self(values)))
    }

    /// Every match is found in the text as it is, then each run of
    /// overlapping matches is replaced once, so one value's replacement
    /// never hides another's encoded form, and markers already there stay
    /// as they are: redacting twice changes nothing.
    pub(crate) fn str(&self, s: &mut String) {
        let work = Work::for_text(s.len());
        let mut spans = self.plain(s, &work);
        spans.extend(self.encoded(s, &work));
        spans.extend(self.escaped(s, &work));
        if work.exhausted() {
            // Text that keeps repeating the start of a value: rather than
            // match it for seconds, none of it is shown.
            *s = SECRET_MARK.to_owned();
            return;
        }
        if spans.is_empty() {
            return;
        }
        spans.extend(occurrences(s, SECRET_MARK).map(|at| (at, at + SECRET_MARK.len())));
        spans.sort_unstable();
        let mut out = String::with_capacity(s.len());
        let mut done = 0;
        let mut spans = spans.into_iter().peekable();
        while let Some((start, mut end)) = spans.next() {
            while let Some(&(next, next_end)) = spans.peek()
                && next < end
            {
                end = end.max(next_end);
                spans.next();
            }
            // Sorted and merged: a run starts at or after the last one's end.
            out += &s[done..start];
            out += SECRET_MARK;
            done = end;
        }
        out += &s[done..];
        *s = out;
    }

    /// Where the values are, as they are and as starts a snapshot cut off.
    fn plain(&self, s: &str, work: &Work) -> Vec<(usize, usize)> {
        let mut spans = Vec::new();
        for value in &self.0 {
            for at in occurrences(s, value) {
                if !work.spend(value.len()) {
                    return spans;
                }
                spans.push((at, at + value.len()));
            }
            cut_starts(s, value, &mut spans, work);
        }
        spans
    }

    /// The values percent- or form-encoded, as a GET form puts them in a
    /// URL: each piece between URL delimiters, quotes and whitespace that
    /// has a `%` or `+` is decoded, and is replaced whole if it shows one.
    fn encoded(&self, s: &str, work: &Work) -> Vec<(usize, usize)> {
        if !s.contains(['%', '+']) {
            return Vec::new();
        }
        let shows = |piece: &str| {
            let found = |p: &str| !self.plain(&percent_decode(p), work).is_empty();
            found(piece) || (piece.contains('+') && found(&piece.replace('+', " ")))
        };
        let mut spans = Vec::new();
        let mut at = 0;
        for piece in s.split(is_url_delimiter) {
            if piece.contains(['%', '+']) && shows(piece) {
                spans.push((at, at + piece.len()));
            }
            // The delimiter is one character; the last piece has none.
            at += piece.len()
                + s[at + piece.len()..]
                    .chars()
                    .next()
                    .map_or(0, char::len_utf8);
        }
        spans
    }

    /// The values with the JSON escapes that are optional, as some servers
    /// and scripts write them (`é`, `\/`): each string literal that has
    /// one is decoded, as often as it is nested, and is replaced whole if
    /// that shows a value the literal itself does not.
    fn escaped(&self, s: &str, work: &Work) -> Vec<(usize, usize)> {
        let mut spans = Vec::new();
        if !s.contains("\\u") && !s.contains("\\/") {
            return spans;
        }
        let (mut start, mut slashes) = (0, 0);
        for (i, c) in s.bytes().chain(*b"\"").enumerate() {
            if c == b'\\' {
                slashes += 1;
                continue;
            }
            let ends = i == s.len() || (c == b'"' && slashes % 2 == 0);
            slashes = 0;
            if !ends {
                continue;
            }
            let literal = &s[start..i];
            if literal.contains("\\u") || literal.contains("\\/") {
                let shown = self.plain(literal, work).len();
                let mut decoded = literal.to_owned();
                for _ in 0..MAX_NESTED {
                    decoded = json_decode(&decoded);
                    if self.plain(&decoded, work).len() > shown {
                        spans.push((start, i));
                        break;
                    }
                    if !decoded.contains('\\') {
                        break;
                    }
                }
            }
            start = i + 1;
        }
        spans
    }

    fn untrusted(&self, u: &mut Untrusted) {
        self.str(&mut u.origin);
        self.str(&mut u.text);
    }

    fn error(&self, e: &mut ErrorBody) {
        self.str(&mut e.message);
    }

    fn dialog(&self, d: &mut Dialog) {
        self.untrusted(&mut d.message);
        if let Some(prompt) = &mut d.default_prompt {
            self.untrusted(prompt);
        }
    }

    fn report(&self, r: &mut WorkflowReport) {
        let failed = r.failed.iter_mut().chain(&mut r.skipped);
        failed.for_each(|f| self.error(&mut f.error));
        r.extracted
            .iter_mut()
            .for_each(|x| self.untrusted(&mut x.text));
        r.url.iter_mut().for_each(|u| self.str(u));
        r.title.iter_mut().for_each(|t| self.untrusted(t));
    }

    /// A workflow's answer, whether it ran or was refused, and the notice
    /// that goes with it.
    pub(crate) fn answer(
        &self,
        result: &mut Result<Reply, ErrorBody>,
        notice: &mut Option<Notice>,
    ) {
        match result {
            Ok(Reply::Workflow(report)) => self.report(report),
            // A dialog the page opened may echo a value.
            Ok(Reply::DialogOpen { dialog }) => self.dialog(dialog),
            Ok(reply) => self.diagnostics(reply),
            Err(e) => self.error(e),
        }
        if let Some(Notice::Reloaded { url, .. }) = notice {
            self.str(url);
        }
    }

    /// A snapshot kept as evidence. Other replies carry no page text.
    pub(crate) fn evidence(&self, reply: &mut Reply) {
        if let Reply::Snapshot(s) = reply {
            self.str(&mut s.url);
            self.untrusted(&mut s.content);
        }
    }

    /// A console, network, request or response body reply: the tab keeps
    /// what a workflow typed in it there, after the workflow.
    fn diagnostics(&self, reply: &mut Reply) {
        match reply {
            Reply::Console(log) => log.messages.iter_mut().for_each(|m| {
                self.untrusted(&mut m.text);
                m.url.iter_mut().for_each(|u| self.str(u));
            }),
            Reply::Network(log) => log.requests.iter_mut().for_each(|r| {
                self.str(&mut r.url);
                r.failure.iter_mut().for_each(|f| self.str(f));
            }),
            Reply::ResponseBody(body) => body.text.iter_mut().for_each(|t| self.untrusted(t)),
            Reply::RequestDetails(d) => crate::traffic::each_string(d, &mut |s| self.str(s)),
            _ => {}
        }
    }

    fn event(&self, e: &mut Event) {
        match e {
            Event::NavigationStarted { url, .. }
            | Event::NavigationCommitted { url, .. }
            | Event::NavigationFailed { url, .. }
            | Event::UrlChanged { url, .. }
            | Event::Notice {
                notice: Notice::Reloaded { url, .. },
            } => self.str(url),
            Event::TitleChanged { url, title, .. } => {
                self.str(url);
                self.untrusted(title);
            }
            Event::DialogOpened { dialog, .. } => self.dialog(dialog),
            _ => {}
        }
    }
}

/// Where `needle` starts in `s`, overlapping occurrences included.
pub(crate) fn occurrences<'a>(s: &'a str, needle: &'a str) -> impl Iterator<Item = usize> + 'a {
    // A searcher costs the needle's length to set up: none for a needle
    // longer than the text, as for the many short pieces of a URL.
    let mut from = if needle.len() > s.len() {
        s.len() + 1
    } else {
        0
    };
    std::iter::from_fn(move || {
        let at = from + s.get(from..)?.find(needle)?;
        // On to the next character, not past the match.
        from = at + s[at..].chars().next().map_or(1, char::len_utf8);
        Some(at)
    })
}

/// Where a start of `value`, of [`MIN_CUT`] characters or more and short of
/// all of it, ends a string: a `"`, a line's end, the end of `s`, or the
/// ` …` an engine puts where it clipped text follows. That is where a
/// snapshot or an engine cut the value off.
fn cut_starts(s: &str, value: &str, spans: &mut Vec<(usize, usize)>, work: &Work) {
    let Some((head, _)) = value.char_indices().nth(MIN_CUT) else {
        return;
    };
    for at in occurrences(s, &value[..head]) {
        let matched: usize = s[at..]
            .chars()
            .zip(value.chars())
            .take_while(|(a, b)| a == b)
            .map(|(a, _)| a.len_utf8())
            .sum();
        if !work.spend(matched) {
            return;
        }
        let after = &s[at + matched..];
        let ends = after.is_empty() || after.starts_with(['"', '\n']) || after.starts_with(" …");
        if ends && matched < value.len() {
            spans.push((at, at + matched));
        }
    }
}

/// How many bytes one redaction may compare against the values: enough for
/// any page that does not keep repeating a value's start, and bounded so a
/// page that does cannot hold a thread for seconds.
struct Work {
    left: std::cell::Cell<usize>,
    out: std::cell::Cell<bool>,
}

impl Work {
    fn for_text(len: usize) -> Self {
        Self {
            left: std::cell::Cell::new((len * 16 + (1 << 20)).min(64 << 20)),
            out: std::cell::Cell::new(false),
        }
    }

    /// `false` once the budget is spent: stop matching.
    fn spend(&self, bytes: usize) -> bool {
        match self.left.get().checked_sub(bytes) {
            Some(left) if !self.out.get() => {
                self.left.set(left);
                true
            }
            _ => {
                self.out.set(true);
                false
            }
        }
    }

    fn exhausted(&self) -> bool {
        self.out.get()
    }
}

fn is_url_delimiter(c: char) -> bool {
    c.is_whitespace() || "\"'<>/?#&;=".contains(c)
}

/// `s` with each `%XX` made its byte; invalid UTF-8 is replaced.
pub(crate) fn percent_decode(s: &str) -> String {
    let out: Vec<_> = percent_bytes(s).map(|(_, byte)| byte).collect();
    String::from_utf8_lossy(&out).into_owned()
}

/// Decoded bytes and the offset of each byte in the original string.
pub(crate) fn percent_bytes(s: &str) -> impl Iterator<Item = (usize, u8)> + '_ {
    let bytes = s.as_bytes();
    let mut i = 0;
    std::iter::from_fn(move || {
        let at = i;
        let byte = *bytes.get(at)?;
        if byte == b'%'
            && let Some(decoded) = bytes
                .get(at + 1..at + 3)
                .and_then(|h| std::str::from_utf8(h).ok())
                .and_then(|h| u8::from_str_radix(h, 16).ok())
        {
            i += 3;
            return Some((at, decoded));
        }
        i += 1;
        Some((at, byte))
    })
}

/// `s` with its JSON escapes decoded; anything else stays.
fn json_decode(s: &str) -> String {
    let mut units: Vec<u16> = Vec::with_capacity(s.len());
    let mut rest = s;
    while let Some(at) = rest.find('\\') {
        units.extend(rest[..at].encode_utf16());
        rest = &rest[at + 1..];
        let unit = rest
            .strip_prefix('u')
            .and_then(|hex| hex.get(..4))
            .filter(|hex| hex.bytes().all(|b| b.is_ascii_hexdigit()))
            .and_then(|hex| u16::from_str_radix(hex, 16).ok());
        let (unit, len) = match (unit, rest.bytes().next()) {
            (Some(unit), _) => (unit, 5),
            (None, Some(b'n')) => (u16::from(b'\n'), 1),
            (None, Some(b't')) => (u16::from(b'\t'), 1),
            (None, Some(b'r')) => (u16::from(b'\r'), 1),
            (None, Some(c @ (b'"' | b'\\' | b'/'))) => (u16::from(c), 1),
            (None, _) => (u16::from(b'\\'), 0),
        };
        units.push(unit);
        rest = &rest[len..];
    }
    units.extend(rest.encode_utf16());
    String::from_utf16_lossy(&units)
}

/// `v` with whitespace runs made one space, and trimmed.
pub(crate) fn norm(v: &str) -> String {
    v.split(is_js_space)
        .filter(|w| !w.is_empty())
        .collect::<Vec<_>>()
        .join(" ")
}

/// Whitespace as JavaScript's `\s` has it, which `page_dom.js` collapses:
/// Unicode's, without U+0085 and with U+FEFF.
fn is_js_space(c: char) -> bool {
    (c.is_whitespace() && c != '\u{85}') || c == '\u{FEFF}'
}

/// What a workspace's tabs hold of secret workflows, by client tab id, as
/// its event stream names them: a tab's close there releases them.
#[derive(Default)]
pub(crate) struct Tabs {
    state: std::sync::Mutex<TabState>,
    /// Held across each recording start and stop, which run to the end in
    /// their own tasks, and by a secret workflow while it checks for one:
    /// a recording's state changes one step at a time, and only after the
    /// engine's step is done.
    pub(crate) recording: tokio::sync::Mutex<()>,
}

#[derive(Default)]
struct TabState {
    /// The values workflows typed in each tab, as one redactor: its
    /// console and network logs and response bodies may keep them until
    /// it closes.
    typed: HashMap<String, Arc<Redactor>>,
    /// Tabs being recorded, whose video would show what is typed.
    recording: HashSet<String>,
    /// Secret workflows running on each tab.
    running: HashMap<String, usize>,
}

impl Tabs {
    /// A secret workflow starts on `tab`: refused while it is recorded.
    /// Called holding [`Tabs::recording`].
    pub(crate) fn run(
        &self,
        tab: &str,
        redactor: &Arc<Redactor>,
    ) -> Result<Running<'_>, ErrorBody> {
        let mut state = lock(&self.state);
        if state.recording.contains(tab) {
            return Err(ErrorBody {
                code: ErrorCode::Busy,
                message: "the tab is being recorded, and its video would show the secrets: \
                          stop the recording with chromium_record_stop first"
                    .into(),
            });
        }
        *state.running.entry(tab.to_owned()).or_default() += 1;
        let typed = state.typed.get(tab).map(|r| &**r);
        let combined = Redactor::combined(typed.into_iter().chain([&**redactor]));
        if let Some(combined) = combined {
            state.typed.insert(tab.to_owned(), combined);
        }
        Ok(Running {
            tabs: self,
            tab: tab.to_owned(),
        })
    }

    /// A recording may start on `tab`: not while a secret workflow runs
    /// there. Called holding [`Tabs::recording`], as are the next two.
    pub(crate) fn may_record(&self, tab: &str) -> Result<(), ErrorBody> {
        if lock(&self.state).running.get(tab).is_some_and(|n| *n > 0) {
            return Err(ErrorBody {
                code: ErrorCode::Busy,
                message: "a workflow with secrets is running on this tab; record it after".into(),
            });
        }
        Ok(())
    }

    /// The engine started recording `tab`.
    pub(crate) fn started(&self, tab: &str) {
        lock(&self.state).recording.insert(tab.to_owned());
    }

    /// Whether any tab is being recorded.
    pub(crate) fn any_recording(&self) -> bool {
        !lock(&self.state).recording.is_empty()
    }

    /// The engine ended `tab`'s recording, saved or not.
    pub(crate) fn stopped(&self, tab: &str) {
        lock(&self.state).recording.remove(tab);
    }

    pub(crate) fn close(&self, tab: &str) {
        let mut state = lock(&self.state);
        state.typed.remove(tab);
        state.recording.remove(tab);
    }

    /// Its browser ended, and every tab with it.
    pub(crate) fn clear(&self) {
        let mut state = lock(&self.state);
        state.typed.clear();
        state.recording.clear();
    }

    /// Hides in a reply about `tab`'s traffic what workflows typed there and
    /// what its password fields held, `passwords`. Returns those too short
    /// to look for in any text.
    pub(crate) fn hide(&self, tab: &str, passwords: Vec<String>, reply: &mut Reply) -> Vec<String> {
        let (long, short): (Vec<_>, Vec<_>) = passwords
            .into_iter()
            .partition(|v| v.chars().nth(MIN_PASSWORD - 1).is_some());
        let fields = Redactor::from_values(long.iter().map(String::as_str));
        let typed = self.typed(tab);
        if let Some(r) = Redactor::combined(fields.iter().chain(&typed).map(|r| &**r)) {
            r.diagnostics(reply);
        }
        short
    }

    /// The values secret workflows typed in `tab`, for any answer about it
    /// ([`Redactor::answer`]): its errors and dialogs, and its console,
    /// network and response body replies.
    pub(crate) fn typed(&self, tab: &str) -> Option<Arc<Redactor>> {
        lock(&self.state).typed.get(tab).cloned()
    }
}

pub(crate) struct Running<'a> {
    tabs: &'a Tabs,
    tab: String,
}

impl Drop for Running<'_> {
    fn drop(&mut self) {
        let mut state = lock(&self.tabs.state);
        if let Some(n) = state.running.get_mut(&self.tab) {
            *n -= 1;
            if *n == 0 {
                state.running.remove(&self.tab);
            }
        }
    }
}

/// The redactors of a workspace's running workflows, and of those that
/// ended within [`EVENT_GRACE`].
#[derive(Default)]
pub(crate) struct Live(std::sync::Mutex<Vec<Held>>);

/// A redactor, and when it stops applying: `None` while its workflow runs.
type Held = (Arc<Redactor>, Option<Instant>);

impl Live {
    /// Redacts the workspace's events until the guard drops, and for
    /// [`EVENT_GRACE`] after.
    pub(crate) fn hold(&self, redactor: Arc<Redactor>) -> Hold<'_> {
        let mut live = lock(&self.0);
        // Pruned here as well, so a workspace without events keeps no
        // expired values.
        let now = Instant::now();
        live.retain(|(_, until)| until.is_none_or(|t| t > now));
        live.push((redactor.clone(), None));
        drop(live);
        Hold {
            live: self,
            redactor,
        }
    }

    pub(crate) fn event(&self, e: &mut Event) {
        let mut live = lock(&self.0);
        let now = Instant::now();
        live.retain(|(_, until)| until.is_none_or(|t| t > now));
        if let Some(r) = Redactor::combined(live.iter().map(|(r, _)| &**r)) {
            r.event(e);
        }
    }
}

pub(crate) struct Hold<'a> {
    live: &'a Live,
    redactor: Arc<Redactor>,
}

impl Drop for Hold<'_> {
    fn drop(&mut self) {
        let mut live = lock(&self.live.0);
        if let Some(held) = live
            .iter_mut()
            .find(|(r, _)| Arc::ptr_eq(r, &self.redactor))
        {
            held.1 = Some(Instant::now() + EVENT_GRACE);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn redactor(values: &[&str]) -> Arc<Redactor> {
        let secrets = values
            .iter()
            .enumerate()
            .map(|(i, v)| (format!("s{i}"), SecretValue((*v).to_owned())))
            .collect();
        Redactor::new(&secrets).unwrap()
    }

    #[test]
    fn a_value_containing_another_is_replaced_whole() {
        let r = redactor(&["pass", "password1"]);
        let mut s = "password1 and pass".to_owned();
        r.str(&mut s);
        assert_eq!(s, "[secret] and [secret]");
        assert!(Redactor::new(&BTreeMap::new()).is_none());
    }

    /// Snapshots JSON-quote names and values, so `a"b\c` reads `a\"b\\c`.
    #[test]
    fn a_value_is_replaced_in_its_json_escaped_form_too() {
        let r = redactor(&["a\"b\\c\n"]);
        let mut s = format!(
            "- textbox {} and raw a\"b\\c\n",
            serde_json::to_string("a\"b\\c\n").unwrap()
        );
        r.str(&mut s);
        assert_eq!(s, "- textbox \"[secret]\" and raw [secret]");
    }

    /// WebKit shows the first 256 UTF-16 units of a value, and names with
    /// whitespace collapsed.
    #[test]
    fn a_value_is_replaced_as_snapshots_cut_and_collapse_it() {
        // JavaScript's \s, which page_dom.js collapses, has U+FEFF.
        let r = redactor(&["alpha\u{FEFF}omega"]);
        let mut s = "- text \"alpha omega\"".to_owned();
        r.str(&mut s);
        assert_eq!(s, "- text \"[secret]\"");
        let long = format!("{}END", "a".repeat(256));
        let r = redactor(&[&long, "  two   words "]);
        let mut s = format!("- textbox \"{}\"\n- text \"two words\"", "a".repeat(256));
        r.str(&mut s);
        assert_eq!(s, "- textbox \"[secret]\"\n- text \"[secret]\"");
        // Cut inside surrounding text: "Saved " and 250 of the value's a's.
        let mut s = format!("- text \"Saved {}\"", "a".repeat(250));
        r.str(&mut s);
        assert_eq!(s, "- text \"Saved [secret]\"");
        let mut s = format!("Saved {}\nnext", "a".repeat(250));
        r.str(&mut s);
        assert_eq!(s, "Saved [secret]\nnext", "an extract's line");
        // A start that does not end the string, or is under MIN_CUT long,
        // stays: the first four letters of "secret value" are ordinary text.
        let r = redactor(&["secret value"]);
        let mut s = "- text \"secrets\" \"a sec\" \"secr\"".to_owned();
        r.str(&mut s);
        assert_eq!(s, "- text \"secrets\" \"a sec\" \"[secret]\"");
    }

    /// Council findings on #887: a failed start must not skip the real one,
    /// redacting twice changes nothing, one value's match must not break
    /// another's encoded form, and Chromium's clip mark ends a start.
    #[test]
    fn matches_are_found_in_the_text_as_it_is_and_replaced_once() {
        // The text before the value repeats its start: the candidate at 0
        // fails, and the real start at 2 overlaps it.
        let r = redactor(&["abab-key"]);
        let mut s = "- text \"ababab\"".to_owned();
        r.str(&mut s);
        assert_eq!(s, "- text \"ab[secret]\"");

        let r = redactor(&["e"]);
        let mut s = "ee e".to_owned();
        r.str(&mut s);
        assert_eq!(s, "[secret][secret] [secret]");
        let once = s.clone();
        r.str(&mut s);
        assert_eq!(s, once, "markers are not redacted again");

        let r = redactor(&["northstar/eyJhb-secret-tail", "2Fey"]);
        let mut s = "http://a/?t=northstar%2FeyJhb-secret-tail&u=2Fey".to_owned();
        r.str(&mut s);
        assert_eq!(s, "http://a/?t=[secret]&u=[secret]");

        let r = redactor(&["review-fixture-long-token"]);
        let mut s = "review-fixture-long-toke …".to_owned();
        r.str(&mut s);
        assert_eq!(s, "[secret] …");
    }

    /// Codex on #887: text that keeps repeating long values' start took
    /// seconds; past the work budget, none of it is shown.
    #[test]
    fn text_that_repeats_a_values_start_is_redacted_whole_and_quickly() {
        let values: Vec<String> = (0..16)
            .map(|i| format!("{}{i:04}", "a".repeat(4092)))
            .collect();
        let r = redactor(&values.iter().map(String::as_str).collect::<Vec<_>>());
        let mut s = "a".repeat(64 << 10);
        let started = Instant::now();
        r.str(&mut s);
        assert_eq!(s, "[secret]");
        assert!(
            started.elapsed() < Duration::from_secs(1),
            "{:?}",
            started.elapsed()
        );
        // Ordinary text stays within it.
        let mut s = "- link \"Next page\" /url: \"/next?a=1+2\"\n".repeat(1 << 14);
        let before = s.clone();
        r.str(&mut s);
        assert_eq!(s, before);
    }

    /// A GET form submit puts the value percent- and form-encoded in the
    /// URL; the piece that decodes to it is replaced, and the rest stays.
    #[test]
    fn a_value_is_replaced_url_encoded() {
        let r = redactor(&["s3cr@t+value", "two words"]);
        let mut s =
            "http://a/login?user=ada&password=s3cr%40t%2Bvalue&q=two+words#two%20words".to_owned();
        r.str(&mut s);
        assert_eq!(
            s,
            "http://a/login?user=ada&password=[secret]&q=[secret]#[secret]"
        );
        let mut s = "- link \"Next\" /url: \"/next?q=a%20b&n=1+2\"".to_owned();
        let before = s.clone();
        r.str(&mut s);
        assert_eq!(s, before, "other encoded text stays");
        assert_eq!(percent_decode("%zz%4"), "%zz%4");
    }

    /// PHP and others escape `/` and non-ASCII letters, which JSON leaves
    /// open; a body can be JSON in a JSON string.
    #[test]
    fn a_value_is_replaced_with_optional_json_escapes() {
        let r = redactor(&["pä/ss😀1"]);
        let inner = r#"{"a":"pä\/ss😀1","b":"stays"}"#;
        let mut s = inner.to_owned();
        r.str(&mut s);
        assert_eq!(s, r#"{"a":"[secret]","b":"stays"}"#);
        let mut s = serde_json::json!({ "body": inner, "c": "stays" }).to_string();
        r.str(&mut s);
        assert_eq!(s, r#"{"body":"[secret]","c":"stays"}"#);
        let mut s = r#"{"u":"http:\/\/a\/","v":"ä \x"}"#.to_owned();
        let before = s.clone();
        r.str(&mut s);
        assert_eq!(s, before, "other escaped text stays");
    }

    /// A recorded tab refuses secret workflows, and a running one refuses
    /// recordings. The service orders the steps under `Tabs::recording`.
    #[test]
    fn recordings_and_secret_workflows_refuse_each_other() {
        let tabs = Tabs::default();
        let secret = redactor(&["pw"]);
        tabs.started("t1");
        let err = tabs.run("t1", &secret).err().unwrap();
        assert_eq!(err.code, ErrorCode::Busy);
        tabs.stopped("t1");
        let running = tabs.run("t1", &secret).unwrap();
        assert_eq!(tabs.may_record("t1").unwrap_err().code, ErrorCode::Busy);
        drop(running);
        tabs.may_record("t1").unwrap();
    }

    /// Successive workflows' values are matched together, and a tab's
    /// close releases them.
    #[test]
    fn a_tabs_secrets_redact_together_until_it_closes() {
        let tabs = Tabs::default();
        drop(tabs.run("t1", &redactor(&["password1"])).unwrap());
        drop(tabs.run("t1", &redactor(&["other"])).unwrap());
        let reply = || {
            Reply::Network(clast_browser_protocol::NetworkLog {
                requests: vec![clast_browser_protocol::NetworkRequest {
                    id: "r1".into(),
                    method: "GET".into(),
                    url: "http://a/?p=password1".into(),
                    resource_type: "document".into(),
                    status: None,
                    mime_type: None,
                    failure: None,
                }],
                missed_events: false,
            })
        };
        let url = |r: Result<Reply, ErrorBody>| match r {
            Ok(Reply::Network(log)) => log.requests[0].url.clone(),
            _ => unreachable!(),
        };
        // As Service::run answers: the tab's values with the workflow's.
        let answer = |workflow: Option<Arc<Redactor>>, r: &mut Result<Reply, ErrorBody>| {
            let retained = tabs.typed("t1");
            if let Some(c) = Redactor::combined(workflow.iter().chain(&retained).map(|r| &**r)) {
                c.answer(r, &mut None);
            }
        };
        let mut r = Ok(reply());
        answer(None, &mut r);
        assert_eq!(url(r), "http://a/?p=[secret]");
        // A refusal naming a dialog that echoes an earlier value, answering
        // a workflow whose own value is a start of it.
        let refusal = || {
            Err(ErrorBody {
                code: ErrorCode::DialogOpen,
                message: "a alert dialog is open: password1".into(),
            })
        };
        let mut r = refusal();
        answer(Some(redactor(&["pass"])), &mut r);
        assert_eq!(r.unwrap_err().message, "a alert dialog is open: [secret]");
        tabs.close("t1");
        let mut r = Ok(reply());
        answer(None, &mut r);
        assert_eq!(url(r), "http://a/?p=password1");
        assert!(lock(&tabs.state).typed.is_empty());
    }

    #[test]
    fn holding_prunes_expired_redactors_without_an_event() {
        let live = Live::default();
        for _ in 0..3 {
            drop(live.hold(redactor(&["x"])));
            lock(&live.0)
                .iter_mut()
                .for_each(|h| h.1 = Some(Instant::now()));
        }
        assert_eq!(lock(&live.0).len(), 1, "only the last one is left");
    }

    #[test]
    fn events_are_redacted_until_the_grace_after_the_workflow() {
        let live = Live::default();
        let nav = || Event::UrlChanged {
            tab: "t1".into(),
            url: "http://a/?pw=hunter2".into(),
        };
        let url = |e: Event| match e {
            Event::UrlChanged { url, .. } => url,
            _ => unreachable!(),
        };
        let hold = live.hold(redactor(&["hunter2"]));
        let mut e = nav();
        live.event(&mut e);
        assert_eq!(url(e), "http://a/?pw=[secret]");
        drop(hold);
        let mut e = nav();
        live.event(&mut e);
        assert_eq!(url(e), "http://a/?pw=[secret]", "within the grace");
        lock(&live.0)[0].1 = Some(Instant::now());
        let mut e = nav();
        live.event(&mut e);
        assert_eq!(url(e), "http://a/?pw=hunter2");
        assert!(lock(&live.0).is_empty());
    }
}
