//! Secret workflow values (#812 R18): a workflow that names secrets has
//! each value replaced with [`SECRET_MARK`] in everything it returns, in
//! the evidence it keeps, and in its workspace's events while it runs.

use std::borrow::Cow;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::ops::Range;
use std::sync::Arc;
use std::time::{Duration, Instant};

use clast_browser_protocol::{
    Dialog, ErrorBody, ErrorCode, Event, Notice, Reply, SECRET_MARK, SecretValue, TraceSummary,
    Untrusted, WorkflowReport,
};

use clast_browser_engine::hidden::Hidden;
pub(crate) use clast_browser_engine::hidden::{host_forms, occurrences};

use sha2::{Digest, Sha256};

use crate::decoded::View;
use crate::lock;

/// How long a finished workflow's values stay redacted in events: the
/// engine reports a step's navigation or dialog a moment after the step.
const EVENT_GRACE: Duration = Duration::from_secs(2);

/// The shortest start of a value that is redacted where a snapshot string
/// ends. Shorter, it would take letters off ordinary text.
const MIN_CUT: usize = 4;

/// The shortest password field value that is redacted in any text. Shorter,
/// it would take letters off ordinary text: see [`Redactor::whole`].
const MIN_PASSWORD: usize = 4;

/// How many reads of a page [`Redactor::over`] looks at, all on one budget.
pub(crate) const MAX_READS: usize = 16;

// Short credentials can be ordinary words. Only look for them as whole
// tokens. Eight bytes is also the minimum for learning unnamed cookies.
pub(crate) const MIN_CREDENTIAL_BYTES: usize = 8;

/// The same for a value of a test setup, which can be a PIN that the page
/// shows right after a word.
const MIN_SETUP_BYTES: usize = 4;

/// The values one workflow's results must not show. Each value is also
/// matched as snapshots render it: with whitespace runs collapsed and
/// trimmed, and JSON-escaped, as they quote names and values; as a form
/// writes it, with `+` for a space; and however its characters are escaped
/// ([`View`]). Snapshots cut long names and values (WebKit's `page_dom.js`
/// at 256 UTF-16 units, surrounding text included), so a start of a value of
/// [`MIN_CUT`] characters or more that ends a quoted string, a parameter, a
/// line (extracts) or the text, is redacted too.
#[derive(Clone)]
pub(crate) struct Redactor {
    values: Vec<Value>,
    /// Values by their first bytes, [`HEAD`] or all of a shorter one, so that
    /// a text is searched once however many values there are. Pages choose
    /// password values, up to 256 of them.
    heads: HashMap<Vec<u8>, Vec<usize>>,
    /// Which hashes of [`HEAD`] bytes start a value: most text ends here.
    filter: Vec<u64>,
    /// Lengths of `heads` under [`HEAD`], and of `whole`.
    short: Vec<usize>,
    /// Password values too short to look for in any text: hidden only where
    /// one is all of a parameter or a string.
    whole: HashMap<String, Matching>,
    whole_lengths: Vec<usize>,
    /// The values as a host has them ([`Self::and_hosts`]).
    hosts: Option<Arc<Self>>,
    /// Whether one is [`Matching::Everything`].
    everything: bool,
}

#[derive(Clone, PartialEq, Eq, PartialOrd, Ord)]
struct Value {
    text: String,
    matching: Matching,
}

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Matching {
    Workflow,
    Password,
    /// A password in an address, where only the whole value counts: a path can
    /// be the start of one.
    Parameter,
    /// A password in what a page shows: like `Parameter`, as the label
    /// `Password` is also the start of `Password1`, but a short one only where
    /// it is all of the text.
    Held,
    Credential,
    Setup,
    /// Stands for values that took too long to work out: no text shows.
    Everything,
}

impl Matching {
    fn in_address(self) -> Self {
        match self {
            Self::Held => Self::Parameter,
            other => other,
        }
    }
}

const HEAD: usize = 4;

/// The bit of [`Redactor::filter`] for a text's next bytes.
fn filter_bit(head: [u8; HEAD]) -> (usize, u64) {
    let hash = u32::from_le_bytes(head).wrapping_mul(0x9E37_79B1) >> 16;
    (hash as usize / 64, 1 << (hash % 64))
}

impl Redactor {
    /// `None` for a workflow that names no secrets.
    pub(crate) fn new(secrets: &BTreeMap<String, SecretValue>) -> Option<Arc<Self>> {
        Self::from_values(secrets.values().map(|SecretValue(v)| v.as_str()))
    }

    pub(crate) fn from_values<'a>(values: impl Iterator<Item = &'a str>) -> Option<Arc<Self>> {
        Self::of(values.flat_map(written).map(|text| Value {
            text,
            matching: Matching::Workflow,
        }))
    }

    /// For what password fields held, in traffic: a page may send it on every
    /// key.
    pub(crate) fn passwords(values: &[String]) -> Option<Arc<Self>> {
        Self::of(values.iter().flat_map(|v| written(v)).map(|text| Value {
            text,
            matching: Matching::Password,
        }))
    }

    /// For what password fields held, in what a page shows and its address.
    pub(crate) fn held<'a>(values: impl Iterator<Item = &'a String>) -> Option<Arc<Self>> {
        Self::of(values.flat_map(|v| written(v)).map(|text| Value {
            text,
            matching: Matching::Held,
        }))
    }

    /// For what test setup gave a page. One shorter than [`MIN_SETUP_BYTES`],
    /// such as `2` or `en`, counts only where no letter or digit touches it.
    pub(crate) fn setup<'a>(values: impl Iterator<Item = &'a String>) -> Option<Arc<Self>> {
        Self::of(values.flat_map(|v| written(v)).map(|text| Value {
            text,
            matching: Matching::Setup,
        }))
    }

    /// One redactor for the values of several, so their matches are found
    /// together: applied one after another, a shorter value's replacement
    /// would leave the rest of a longer one.
    pub(crate) fn combined<'a>(redactors: impl IntoIterator<Item = &'a Self>) -> Option<Arc<Self>> {
        Self::of(redactors.into_iter().flat_map(|r| r.values.iter().cloned()))
    }

    pub(crate) fn for_brief<'a>(
        redactors: impl Iterator<Item = &'a Self>,
        // Traffic credentials already have their own budget in site_brief.
        credentials: impl Iterator<Item = String>,
    ) -> Result<Option<Arc<Self>>, ()> {
        let mut bytes: usize = 2 << 20;
        let mut values = Vec::new();
        for value in redactors.flat_map(|r| &r.values) {
            bytes = bytes.checked_sub(value.text.len()).ok_or(())?;
            if values.len() >= 16_384 {
                return Err(());
            }
            values.push(value.clone());
        }
        Ok(Self::of(values.into_iter().chain(credentials.map(
            |text| Value {
                text,
                matching: Matching::Credential,
            },
        ))))
    }

    pub(crate) fn for_host(&self) -> Option<Arc<Self>> {
        Self::of(self.values.iter().flat_map(|value| {
            host_forms(&value.text).map(|text| Value {
                text,
                matching: value.matching.in_address(),
            })
        }))
    }

    /// The values also as a host has them, however they were typed. An address
    /// can hold a host in any part.
    pub(crate) fn for_address(&self) -> Option<Arc<Self>> {
        let lowercase = self.for_host();
        let lowercase = lowercase.iter().flat_map(|r| r.values.iter().cloned());
        Self::of(self.in_address().chain(lowercase))
    }

    fn in_address(&self) -> impl Iterator<Item = Value> + '_ {
        self.values.iter().map(|value| Value {
            text: value.text.clone(),
            matching: value.matching.in_address(),
        })
    }

    /// The values also as a browser writes them in the name of a download, where
    /// it replaces what a file name cannot hold.
    pub(crate) fn and_file_names(&self) -> Option<Arc<Self>> {
        let kept = |c: char| !c.is_control() && !"\"*/:<>?\\|".contains(c);
        let mut all = Self::of(self.values.iter().flat_map(|value| {
            let text = value.text.replace(|c| !kept(c), "_");
            let matching = value.matching;
            [value.clone(), Value { text, matching }]
        }))?;
        Arc::make_mut(&mut all).hosts = self.hosts.clone();
        Some(all)
    }

    /// The values also as a host has them in the hosts of the URLs in a text. In
    /// all of it, the password `Password` would take an ordinary word with it.
    pub(crate) fn and_hosts(mut self: Arc<Self>) -> Arc<Self> {
        let hosts = self.for_host();
        Arc::make_mut(&mut self).hosts = hosts;
        self
    }

    /// The values also as an engine leaves them once it hid passwords in the
    /// text: one can be a part of a workflow's secret, or share one with the text
    /// around it. `reads` are the passwords it hid each time that parts of the
    /// text were read: a later one can hide what an earlier one left. Hides
    /// everything when that takes too long, or for more than [`MAX_READS`] times.
    pub(crate) fn over<'a>(
        &self,
        reads: impl IntoIterator<Item = &'a [String]>,
    ) -> Option<Arc<Self>> {
        let forms = |value: &Value| {
            let forms = std::iter::once(value.text.clone()).chain(host_forms(&value.text));
            (value.matching, forms.collect::<BTreeSet<_>>())
        };
        let forms: Vec<_> = self.values.iter().map(forms).collect();
        let mut values = self.values.clone();
        let mut hidden = Hidden::default();
        for (i, passwords) in reads.into_iter().enumerate() {
            if i == MAX_READS {
                return Some(Self::everything());
            }
            hidden = Hidden::again(passwords, &hidden);
            for in_host in [false, true] {
                // As a host has them in a frame's origin.
                if in_host {
                    hidden = hidden.in_host();
                }
                for (matching, texts) in &forms {
                    for text in texts {
                        let Some(left) = hidden.leftovers(text) else {
                            return Some(Self::everything());
                        };
                        values.extend(left.into_iter().map(|text| Value {
                            text,
                            matching: *matching,
                        }));
                    }
                }
            }
        }
        Self::of(values.into_iter())
    }

    /// Hides every text whole, where what to hide in it is not known.
    pub(crate) fn everything() -> Arc<Self> {
        Self::of(std::iter::once(Value {
            text: SECRET_MARK.to_owned(),
            matching: Matching::Everything,
        }))
        .expect("one value")
    }

    fn of(values: impl Iterator<Item = Value>) -> Option<Arc<Self>> {
        let mut values: Vec<_> = values.filter(|v| !v.text.is_empty()).collect();
        values.sort();
        values.dedup();
        let mut heads: HashMap<Vec<u8>, Vec<_>> = HashMap::new();
        let mut filter = vec![0; (1 << 16) / 64];
        let mut whole = HashMap::new();
        for (i, Value { text, matching }) in values.iter().enumerate() {
            let password = matches!(
                matching,
                Matching::Password | Matching::Parameter | Matching::Held
            );
            if password && text.chars().nth(MIN_PASSWORD - 1).is_none() {
                // Sorted: one that hides more comes first.
                whole.entry(text.clone()).or_insert(*matching);
                continue;
            }
            let head = &text.as_bytes()[..text.len().min(HEAD)];
            if let Ok(head) = head.try_into() {
                let (word, bit) = filter_bit(head);
                filter[word] |= bit;
            }
            heads.entry(head.to_vec()).or_default().push(i);
        }
        let lengths = |all: &mut dyn Iterator<Item = usize>| {
            all.collect::<BTreeSet<_>>().into_iter().collect::<Vec<_>>()
        };
        let short = lengths(&mut heads.keys().map(Vec::len).filter(|n| *n < HEAD));
        let whole_lengths = lengths(&mut whole.keys().map(String::len));
        let everything = values.iter().any(|v| v.matching == Matching::Everything);
        (!values.is_empty()).then(|| {
            Arc::new(Self {
                everything,
                values,
                heads,
                filter,
                short,
                whole,
                whole_lengths,
                hosts: None,
            })
        })
    }

    /// Every match is found in the text as it is, then each run of
    /// overlapping matches is replaced once, so one value's replacement
    /// never hides another's encoded form, and markers already there stay
    /// as they are: redacting twice changes nothing.
    pub(crate) fn str(&self, s: &mut String) {
        let Some(found) = self.spans(s) else {
            *s = SECRET_MARK.to_owned();
            return;
        };
        let mut spans: Vec<_> = found.into_iter().map(|at| (at.start, at.end)).collect();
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

    /// Where the values are in `s`, however they are escaped, in no order.
    /// `None` for text that keeps repeating the start of a value: rather
    /// than match it for seconds, none of it is to be shown.
    pub(crate) fn spans(&self, s: &str) -> Option<Vec<Range<usize>>> {
        if self.everything {
            return None;
        }
        let work = Work::for_text(s.len());
        let mut spans = Vec::new();
        for view in View::all(s) {
            let mut found = self.find(&view.text, &work);
            if let Some(values) = &self.hosts {
                for host in hosts(&view.text) {
                    let at = host.start;
                    let there = values.find(&view.text[host], &work).into_iter();
                    found.extend(there.map(|f| at + f.start..at + f.end));
                }
            }
            spans.extend(found.into_iter().map(|at| view.original(at)));
        }
        (!work.exhausted()).then_some(spans)
    }

    /// Where the values are in `s`, as they are and as starts that were cut
    /// off.
    fn find(&self, s: &str, work: &Work) -> Vec<Range<usize>> {
        let b = s.as_bytes();
        let mut found = Vec::new();
        for at in 0..b.len() {
            let head = b[at..].first_chunk::<HEAD>().is_some_and(|head| {
                let (word, bit) = filter_bit(*head);
                self.filter[word] & bit != 0
            });
            let lengths = head.then_some(HEAD).into_iter();
            let lengths = lengths.chain(self.short.iter().copied());
            for length in lengths.filter(|n| at + n <= b.len()) {
                for &i in self.heads.get(&b[at..at + length]).into_iter().flatten() {
                    let Value { text, matching } = &self.values[i];
                    let same = text.bytes().zip(&b[at..]).take_while(|(v, t)| v == *t);
                    let mut end = at + same.count();
                    if !work.spend(LOOKUP + end - at) {
                        return found;
                    }
                    if matches!(matching, Matching::Credential | Matching::Setup) {
                        let (anywhere, joins): (_, &[u8]) = match matching {
                            Matching::Credential => (MIN_CREDENTIAL_BYTES, b"_-"),
                            _ => (MIN_SETUP_BYTES, b""),
                        };
                        if end - at != text.len()
                            || (text.len() < anywhere && !whole_token(b, at, end, joins))
                        {
                            continue;
                        }
                    } else if end - at < text.len() {
                        while !s.is_char_boundary(end) {
                            end -= 1;
                        }
                        // The marks an engine left in the value are no part of it.
                        let mut own = at;
                        while text[own - at..].starts_with(SECRET_MARK) {
                            own += SECRET_MARK.len();
                        }
                        let own = s.get(own..end).unwrap_or_default();
                        let long = own.chars().nth(MIN_CUT - 1).is_some();
                        if !long
                            || matches!(matching, Matching::Parameter | Matching::Held)
                            || !is_cut(&s[end..], *matching == Matching::Password)
                        {
                            continue;
                        }
                    }
                    found.push(at..end);
                }
            }
            if self.whole.is_empty() || (at > 0 && !b"=\"'".contains(&b[at - 1])) {
                continue;
            }
            // Once for all lengths, of which there are a few: ordinary JSON
            // has a quote every few bytes.
            if !work.spend(LOOKUP) {
                return found;
            }
            for end in self.whole_lengths.iter().map(|n| at + n) {
                let value = s.get(at..end);
                let Some(matching) = value.and_then(|v| self.whole.get(v)) else {
                    continue;
                };
                let ends = match matching {
                    Matching::Held => at == 0 && end == s.len(),
                    _ => ends_value(&s[end..]),
                };
                if ends {
                    found.push(at..end);
                }
            }
        }
        found
    }

    fn untrusted(&self, u: &mut Untrusted) {
        self.str(&mut u.origin);
        self.str(&mut u.text);
    }

    /// Redact keys and leaves before encoding them, so the result stays JSON.
    pub(crate) fn json(&self, value: &mut serde_json::Value) {
        use serde_json::Value;
        match value {
            Value::String(text) => self.str(text),
            Value::Array(values) => values.iter_mut().for_each(|value| self.json(value)),
            Value::Object(object) => {
                for (mut key, mut value) in std::mem::take(object) {
                    self.str(&mut key);
                    self.json(&mut value);
                    object.insert(key, value);
                }
            }
            scalar => {
                let mut text = scalar.to_string();
                self.str(&mut text);
                if text.contains(SECRET_MARK) {
                    *scalar = Value::String(SECRET_MARK.to_owned());
                }
            }
        }
    }

    fn error(&self, e: &mut ErrorBody) {
        self.str(&mut e.message);
    }

    pub(crate) fn dialog(&self, d: &mut Dialog) {
        self.untrusted(&mut d.message);
        if let Some(prompt) = &mut d.default_prompt {
            self.untrusted(prompt);
        }
    }

    pub(crate) fn trace(&self, t: &mut TraceSummary) {
        for task in &mut t.long_tasks {
            task.function.iter_mut().for_each(|f| self.untrusted(f));
            task.url.iter_mut().for_each(|u| self.str(u));
        }
        let urls = t.contributors.iter_mut().flat_map(|c| &mut c.url);
        urls.for_each(|u| self.str(u));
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

    /// A dialog, trace, console, network, request or response body reply: the
    /// tab keeps what a workflow typed in it there, after the workflow.
    fn diagnostics(&self, reply: &mut Reply) {
        match reply {
            // A dialog the page opened may echo a value.
            Reply::DialogOpen { dialog } => self.dialog(dialog),
            Reply::WatchedDialog {
                dialog: Some(open), ..
            } => self.dialog(&mut open.dialog),
            Reply::Trace(trace) => self.trace(trace),
            Reply::Console(log) => log.messages.iter_mut().for_each(|m| {
                self.untrusted(&mut m.text);
                m.url.iter_mut().for_each(|u| self.str(u));
            }),
            Reply::Network(log) => log.requests.iter_mut().for_each(|r| {
                crate::traffic::each_listed(r, &mut |s| self.str(s));
            }),
            Reply::NetworkMessages(m) => crate::traffic::each_message(m, &mut |s| self.str(s)),
            Reply::RequestRules(rules) => {
                for r in &mut rules.rules {
                    let names = r.set_headers.iter_mut().chain(&mut r.remove_headers);
                    let chosen = names.chain(&mut r.method).chain([&mut r.url]);
                    chosen.for_each(|s| self.str(s));
                }
            }
            Reply::ResponseBody(body) => body.text.iter_mut().for_each(|t| self.untrusted(t)),
            Reply::RequestDetails(d) => {
                // First, or a shorter value hidden in it leaves the rest of a
                // longer one.
                let headers = (d.steps.iter_mut()).flat_map(|s| &mut s.request_headers);
                let named = |name: &str| [":authority", "host"].contains(&name);
                for header in headers.filter(|h| named(&h.name.to_ascii_lowercase())) {
                    if let Some(hosts) = &self.hosts {
                        hosts.str(&mut header.value);
                    }
                }
                crate::traffic::each_string(d, &mut |s| self.str(s));
            }
            _ => {}
        }
    }

    pub(crate) fn event(&self, e: &mut Event) {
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

/// Hides in a page's address what the tab's password fields held,
/// `passwords`, and the values of `known`, matched together: one can be a part
/// of another.
pub(crate) fn hide_address(passwords: &[String], known: Option<&Redactor>, url: &mut String) {
    if let Some(all) = shown_values(passwords, known).and_then(|all| all.for_address()) {
        all.str(url);
    }
}

/// The same for an error about the page, which has an address in other text.
pub(crate) fn hide_error(passwords: &[String], known: Option<&Redactor>, e: &mut ErrorBody) {
    if let Some(all) = shown_values(passwords, known).and_then(|all| Redactor::of(all.in_address()))
    {
        all.and_hosts().error(e);
    }
}

/// The same for a page's address and its title.
pub(crate) fn hide_page(
    passwords: &[String],
    known: Option<&Redactor>,
    url: &mut String,
    title: &mut String,
) {
    let Some(all) = shown_values(passwords, known) else {
        return;
    };
    let in_address = all.for_address();
    let for_title = if is_address(title, url) {
        &in_address
    } else {
        &Some(all.and_hosts())
    };
    for (values, text) in [(for_title, title), (&in_address, url)] {
        if let Some(values) = values {
            values.str(text);
        }
    }
}

/// Whether both addresses are of one page.
pub(crate) fn same_page(a: &str, b: &str) -> bool {
    without_fragment(a) == without_fragment(b)
}

/// Names the page at `url` to who cannot read all of its address, and says
/// nothing about it without `key`, which is random and as long for each page.
pub(crate) fn page_id(key: &str, url: &str) -> String {
    let named = Sha256::new()
        .chain_update(key)
        .chain_update(&*without_fragment(url))
        .finalize();
    named[..16].iter().map(|b| format!("{b:02x}")).collect()
}

fn without_fragment(url: &str) -> Cow<'_, str> {
    match url::Url::parse(url) {
        Ok(mut parsed) => {
            parsed.set_fragment(None);
            Cow::Owned(parsed.into())
        }
        Err(_) => Cow::Borrowed(url.split_once('#').map_or(url, |(page, _)| page)),
    }
}

/// Whether `title` is what a browser shows for the page at `url` when it has
/// none: its address, mostly without the scheme, never with a login, and with
/// the host's encoded letters readable.
pub(crate) fn is_address(title: &str, url: &str) -> bool {
    let Some(host) = hosts(url).next() else {
        return false;
    };
    let scheme = &url[..host.start];
    let shown = title.strip_prefix(scheme).unwrap_or(title);
    let (Ok(url), Ok(shown)) = (
        url::Url::parse(url),
        url::Url::parse(&format!("{scheme}{shown}")),
    ) else {
        return false;
    };
    // A title such as `Write to me@a.test` reads as a login.
    let login = !shown.username().is_empty() || shown.password().is_some();
    // One such as `blob:` has no host to compare.
    let host = url.host().is_some() && shown.host() == url.host();
    !login && host && shown.port() == url.port()
}

fn shown_values(passwords: &[String], known: Option<&Redactor>) -> Option<Arc<Redactor>> {
    let held = Redactor::held(passwords.iter());
    Redactor::combined(held.as_deref().into_iter().chain(known))
}

/// Where the hosts of the URLs in `s` are, with a login and a port. A page's
/// comments and paths have `//` too, so only one after a scheme counts, or one
/// that starts the text, as a link or a header can. A host can have a `'` in it.
fn hosts(s: &str) -> impl Iterator<Item = Range<usize>> + '_ {
    let relative = s.starts_with("//").then_some(2);
    let absolute = s.match_indices("://").map(|(at, mark)| at + mark.len());
    relative.into_iter().chain(absolute).filter_map(|start| {
        let ends = |c: char| c.is_whitespace() || "/?#\\\"`<>".contains(c);
        let end = s[start..].find(ends).map_or(s.len(), |len| start + len);
        (start < end).then_some(start..end)
    })
}

/// Whether neither a letter, a digit nor one of `joins` touches the bytes.
fn whole_token(bytes: &[u8], at: usize, end: usize, joins: &[u8]) -> bool {
    let word = |b: &u8| b.is_ascii_alphanumeric() || joins.contains(b);
    !at.checked_sub(1)
        .and_then(|i| bytes.get(i))
        .is_some_and(word)
        && !bytes.get(end).is_some_and(word)
}

/// `v` in the forms a page or a snapshot writes it, escapes aside.
fn written(v: &str) -> impl Iterator<Item = String> + use<> {
    let forms = [norm(v), v.replace(' ', "+"), v.to_owned()];
    forms.into_iter().flat_map(|v| {
        // A string always serializes, quoted.
        let quoted = serde_json::to_string(&v).unwrap_or_else(|_| "\"\"".into());
        [quoted[1..quoted.len() - 1].to_owned(), v]
    })
}

/// Whether a value's start that `after` follows was cut off there, by a
/// snapshot or an engine: a string, a parameter, a line or the text ends, or
/// the ` …` an engine puts where it clipped text follows. A `password` may
/// also have been sent before the rest was typed, as any part of a URL or a
/// body.
fn is_cut(after: &str, password: bool) -> bool {
    after.is_empty()
        || after.starts_with(['"', '\n', '&'])
        || after.starts_with(" …")
        || (password && after.starts_with(|c: char| !c.is_alphanumeric()))
}

/// Whether a parameter or a string ends before `after`. An error says why after
/// the address and a `: `.
fn ends_value(after: &str) -> bool {
    after.is_empty()
        || after.starts_with(['"', '\'', '&', '#', ';', ' ', '\n'])
        || after.starts_with(": ")
}

/// What one look into the index costs, in the bytes [`Work`] counts.
const LOOKUP: usize = 8;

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
            left: std::cell::Cell::new((len * 16 + (64 << 10)).min(64 << 20)),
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
/// its event stream names them: a tab's close there releases them, unless
/// a tab of that id opened again since.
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
    /// Dedicated clip connections, including the intervals between frames.
    clips: HashMap<u64, String>,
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
        if state.clips.values().any(|target| target == tab) {
            return Err(ErrorBody {
                code: ErrorCode::Busy,
                message: "Stop recording the element before running a secret workflow.".into(),
            });
        }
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
        if self.runs(tab) {
            return Err(ErrorBody {
                code: ErrorCode::Busy,
                message: "a workflow with secrets is running on this tab; record it after".into(),
            });
        }
        Ok(())
    }

    /// Called under the same recording lock as the workflow check.
    pub(crate) fn clip(&self, conn: u64, tab: &str) -> Result<(), ErrorBody> {
        self.may_record(tab)?;
        lock(&self.state).clips.insert(conn, tab.to_owned());
        Ok(())
    }

    pub(crate) fn end_clip(&self, conn: u64) {
        lock(&self.state).clips.remove(&conn);
    }

    pub(crate) fn clipping(&self, tab: &str) -> bool {
        lock(&self.state).clips.values().any(|target| target == tab)
    }

    /// The engine started recording `tab`.
    pub(crate) fn started(&self, tab: &str) {
        lock(&self.state).recording.insert(tab.to_owned());
    }

    /// Whether any tab is being recorded.
    pub(crate) fn any_recording(&self) -> bool {
        let state = lock(&self.state);
        !state.recording.is_empty() || !state.clips.is_empty()
    }

    /// The engine ended `tab`'s recording, saved or not.
    pub(crate) fn stopped(&self, tab: &str) {
        lock(&self.state).recording.remove(tab);
    }

    pub(crate) fn close(&self, tab: &str) {
        let mut state = lock(&self.state);
        state.typed.remove(tab);
        state.clips.retain(|_, target| target != tab);
        state.recording.remove(tab);
    }

    /// The tabs something is kept of.
    pub(crate) fn kept(&self) -> HashSet<String> {
        let state = lock(&self.state);
        let kept = state.typed.keys().chain(state.clips.values());
        kept.chain(&state.recording).cloned().collect()
    }

    /// Whether a secret workflow runs on `tab`.
    pub(crate) fn runs(&self, tab: &str) -> bool {
        lock(&self.state).running.contains_key(tab)
    }

    /// Its browser ended, and every tab with it.
    pub(crate) fn clear(&self) {
        let mut state = lock(&self.state);
        state.typed.clear();
        state.clips.clear();
        state.recording.clear();
    }

    /// Hides in a reply about `tab`'s traffic what workflows typed there and
    /// what its password fields held, `passwords`.
    pub(crate) fn hide(&self, tab: &str, passwords: &[String], reply: &mut Reply) {
        if let Some(r) = self.known(tab, passwords) {
            r.diagnostics(reply);
        }
    }

    /// What workflows typed in `tab` and what its password fields held,
    /// `passwords`.
    pub(crate) fn known(&self, tab: &str, passwords: &[String]) -> Option<Arc<Redactor>> {
        let fields = Redactor::passwords(passwords);
        let typed = self.typed(tab);
        let all = Redactor::combined(fields.iter().chain(&typed).map(|r| &**r));
        all.map(|all| all.and_hosts())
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

/// The processor time of `a` as a multiple of that of `b`. They run in turns,
/// and the best of three counts: a busy machine slows both, and on a virtual
/// one even a thread's own time includes what other guests took.
#[cfg(test)]
pub(crate) fn cost_ratio(mut a: impl FnMut(), mut b: impl FnMut()) -> f64 {
    // Windows counts a thread's time in steps of 16 ms, too coarse here.
    #[cfg(windows)]
    let begun = std::time::Instant::now();
    #[cfg(windows)]
    let used = || begun.elapsed().as_secs_f64();
    #[cfg(unix)]
    let used = || {
        let mut t = libc::timespec {
            tv_sec: 0,
            tv_nsec: 0,
        };
        // SAFETY: `t` is valid for the write.
        let rc = unsafe { libc::clock_gettime(libc::CLOCK_THREAD_CPUTIME_ID, &mut t) };
        assert_eq!(rc, 0);
        t.tv_sec as f64 + t.tv_nsec as f64 / 1e9
    };
    let mut best = [f64::INFINITY; 2];
    for _ in 0..3 {
        for (best, f) in best.iter_mut().zip([&mut a as &mut dyn FnMut(), &mut b]) {
            let started = used();
            f();
            *best = best.min(used() - started);
        }
    }
    best[0] / best[1]
}

#[cfg(test)]
mod tests {
    use clast_browser_engine::hidden;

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
    fn a_file_name_hides_the_longest_value_also_as_the_browser_wrote_it() {
        let typed = Redactor::from_values(["test-key-8734", "a/b:c phrase"].into_iter()).unwrap();
        let held = Redactor::passwords(&["test".into()]).unwrap();
        let known = Redactor::combined([&*typed, &*held]).unwrap();
        for name in ["test-key-8734.txt", "a_b_c phrase.txt", "test.txt"] {
            let mut shown = name.to_owned();
            known.and_file_names().unwrap().str(&mut shown);
            assert_eq!(shown, "[secret].txt", "{name}");
        }
        let held = Redactor::passwords(&["Hunter22".into()]).unwrap();
        let mut shown = "http%3A%2F%2Fhunter22.test%2Fx.txt".to_owned();
        held.and_hosts().and_file_names().unwrap().str(&mut shown);
        assert!(!shown.contains("hunter22"), "{shown}");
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
        let plain = "b".repeat(s.len());
        let ratio = cost_ratio(|| r.str(&mut s.clone()), || r.str(&mut plain.clone()));
        assert!(ratio < 20.0, "{ratio:.1} times the cost");
        r.str(&mut s);
        assert_eq!(s, "[secret]");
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
        // `~` stands for a backslash.
        let inner = r#"{"a":"p~u00e4~/ss~ud83d~ude001","b":"stays"}"#.replace('~', "\\");
        let mut s = inner.clone();
        r.str(&mut s);
        assert_eq!(s, r#"{"a":"[secret]","b":"stays"}"#);
        let mut s = serde_json::json!({ "body": inner, "c": "stays" }).to_string();
        r.str(&mut s);
        assert_eq!(
            s,
            r#"{"body":"{\"a\":\"[secret]\",\"b\":\"stays\"}","c":"stays"}"#
        );
        let mut s = r#"{"u":"http:\/\/a\/","v":"ä \x"}"#.to_owned();
        let before = s.clone();
        r.str(&mut s);
        assert_eq!(s, before, "other escaped text stays");
    }

    #[test]
    fn a_value_is_replaced_encoded_twice_and_next_to_url_delimiters() {
        let r = redactor(&["s3cr@t", "Käse/Brot1"]);
        let mut s = "/s?next=%2Flogin%3Fp%3Ds3cr%2540t&v=/K%C3%A4se/Brot1/x".to_owned();
        r.str(&mut s);
        assert_eq!(s, "/s?next=%2Flogin%3Fp%3D[secret]&v=/[secret]/x");
    }

    /// A page may send a password field on every key, anywhere.
    #[test]
    fn a_password_is_hidden_from_its_fourth_letter() {
        let r = Redactor::passwords(&["hunter2".to_owned(), "123456".to_owned()]).unwrap();
        for typed in ["hunt", "hunte", "hunter", "hunter2", "1234", "12345"] {
            let of = |v: &str| {
                format!(
                    "/s/{v}/x?p={v}&v=1;q={v};z=1 {{\"p\":\"{v}\",\"n\":{v}}} [{v}] /r/{v}?l=en"
                )
            };
            let mut s = of(typed);
            r.str(&mut s);
            assert_eq!(s, of("[secret]"));
        }
        let mut s = r#"{"id":1,"qty":12,"q":"hun","w":"hunting","n":12340}"#.to_owned();
        let before = s.clone();
        r.str(&mut s);
        assert_eq!(s, before, "ordinary text stays");
    }

    #[test]
    fn a_setup_value_is_hidden_beside_a_letter_unless_it_is_tiny() {
        let values = ["482913".to_owned(), "2".to_owned()];
        let r = Redactor::setup(values.iter()).unwrap();
        let mut text = "PIN482913x, page2, step 2".to_owned();
        r.str(&mut text);
        assert_eq!(text, "PIN[secret]x, page2, step [secret]");
    }

    #[test]
    fn a_short_password_is_hidden_where_it_is_a_whole_value() {
        let r = Redactor::passwords(&["123".to_owned(), "a&b".to_owned()]).unwrap();
        let mut s = r#"/?a=123&b=1234&c=a%26b {"x":123,"y":"1234","z": "123"}"#.to_owned();
        r.str(&mut s);
        assert_eq!(
            s,
            r#"/?a=[secret]&b=1234&c=[secret] {"x":123,"y":"1234","z": "[secret]"}"#
        );
    }

    #[test]
    fn a_page_address_hides_a_password_in_lowercase_too() {
        let held = ["Hunter22", "12", "Password1"].map(str::to_owned);
        for (url, shown) in [
            ("http://hunter22.test:12/a", "http://[secret].test:12/a"),
            (
                "http://a.test?p=Hunter22&n=12",
                "http://a.test?p=[secret]&n=[secret]",
            ),
            (
                "http://a.test/password?q=%48unter22",
                "http://a.test/password?q=[secret]",
            ),
            (
                "blob:http://hunter22.test/1-2",
                "blob:http://[secret].test/1-2",
            ),
            (
                "http://a.test?to=http%3A%2F%2Fhunter22.test",
                "http://a.test?to=http%3A%2F%2F[secret].test",
            ),
            (
                "data:text/html,Hünter Hunter22",
                "data:text/html,Hünter [secret]",
            ),
        ] {
            let mut s = url.to_owned();
            hide_address(&held, None, &mut s);
            assert_eq!(s, shown);
        }
    }

    #[test]
    fn a_reply_about_a_tab_hides_a_lowercase_password_only_in_hosts() {
        let known = Tabs::default().known("t1", &["Hunter22".to_owned()]);
        let known = known.unwrap();
        for (text, shown) in [
            (
                "at http://hunter22.test:12/hunter22?q=Hunter22 now",
                "at http://[secret].test:12/hunter22?q=[secret] now",
            ),
            (
                r#"{"to":"http:\/\/a.hunter22.test\/x"}"#,
                r#"{"to":"http:\/\/a.[secret].test\/x"}"#,
            ),
            (
                "/go?to=http%3A%2F%2Fhunter22.test%2Fhunter22",
                "/go?to=http%3A%2F%2F[secret].test%2Fhunter22",
            ),
            ("http://it'hunter22.test/", "http://it'[secret].test/"),
            ("//hunter22.test/hunter22", "//[secret].test/hunter22"),
            ("hunter22 //hunter22 ://", "hunter22 //hunter22 ://"),
        ] {
            let mut s = text.to_owned();
            known.str(&mut s);
            assert_eq!(s, shown);
        }

        // A shorter one hidden first would leave the end of the longer one.
        let details = serde_json::json!({
            "id": "r1", "origin": "", "nonce": "", "resource_type": "Fetch",
            "timing": {}, "steps": [{
                "method": "GET", "url": "http://hunter22.test/", "path": "/",
                "request_headers": [{ "name": "Host", "value": "hunter22.test" }],
            }],
        });
        let details = serde_json::from_value(details).unwrap();
        let mut reply = Reply::RequestDetails(Box::new(details));
        let held = ["hunter".to_owned(), "Hunter22".to_owned()];
        Tabs::default().hide("t1", &held, &mut reply);
        let Reply::RequestDetails(details) = reply else {
            unreachable!()
        };
        let step = &details.steps[0];
        assert_eq!(step.request_headers[0].value, "[secret].test");
        assert_eq!(step.url, "http://[secret].test/");
    }

    #[test]
    fn a_page_is_named_by_its_whole_address_without_the_fragment() {
        let key = "k".repeat(64);
        let id = |url: &str| page_id(&key, url);
        let page = id("http://a.test/x?q=Hunter22");
        assert_eq!(page, id("http://a.test/x?q=Hunter22#Hunter22"));
        assert_ne!(page, id("http://a.test/x?q=Other333"));
        assert_ne!(page, page_id(&"j".repeat(64), "http://a.test/x?q=Hunter22"));
    }

    #[test]
    fn a_reply_about_a_tab_that_closed_hides_every_text() {
        let untrusted = |text: &str| Untrusted {
            origin: "http://a".into(),
            nonce: String::new(),
            text: text.into(),
        };
        let mut reply = Reply::DialogOpen {
            dialog: Dialog {
                kind: clast_browser_protocol::DialogKind::Prompt,
                message: untrusted("Your code is Hunter22"),
                default_prompt: Some(untrusted("Hunter22")),
            },
        };
        Redactor::everything().diagnostics(&mut reply);
        assert!(!format!("{reply:?}").contains("Hunter22"), "{reply:?}");
    }

    #[test]
    fn a_page_hides_a_password_in_its_address_and_title() {
        for (password, page, shown) in [
            (
                "Hunter22",
                ["http://a.test/?q=Hunter22", "T Hunter22"],
                ["http://a.test/?q=[secret]", "T [secret]"],
            ),
            // A page without a title: the browser shows its address.
            (
                "Hunter22",
                ["http://hunter22.test/x", "hunter22.test/x"],
                ["http://[secret].test/x", "[secret].test/x"],
            ),
            (
                "Hunter22",
                [
                    "https://hunter22.test/http://b.test/",
                    "hunter22.test/http://b.test/",
                ],
                [
                    "https://[secret].test/http://b.test/",
                    "[secret].test/http://b.test/",
                ],
            ),
            (
                "Password1",
                ["http://a.test/password", "Forgot Password"],
                ["http://a.test/password", "Forgot Password"],
            ),
            (
                "Password",
                ["http://a.test/", "a.test: your password"],
                ["http://a.test/", "a.test: your password"],
            ),
            (
                "Hunter22",
                ["http://a.test/", "Go to http://hunter22.test/"],
                ["http://a.test/", "Go to http://[secret].test/"],
            ),
            (
                "12",
                ["http://a.test/?n=12", "12 items"],
                ["http://a.test/?n=[secret]", "12 items"],
            ),
            ("12", ["about:blank", "12"], ["about:blank", "[secret]"]),
            (
                "Bücher22",
                ["https://xn--bcher22-n2a.test/?q=Bücher22", "Bücher22"],
                ["https://[secret].test/?q=[secret]", "[secret]"],
            ),
            (
                "Password",
                ["http://a.test/", "Reset your password - help@a.test"],
                ["http://a.test/", "Reset your password - help@a.test"],
            ),
            (
                "Password",
                ["blob:http://a.test/12", "Reset your password"],
                ["blob:http://a.test/12", "Reset your password"],
            ),
            (
                "Bücher.22",
                ["https://xn--bcher-kva.22.test/", "bücher.22.test"],
                ["https://[secret].test/", "[secret].test"],
            ),
            (
                "Bu\u{308}cher22",
                ["https://xn--bcher22-n2a.test/", "bücher22.test"],
                ["https://[secret].test/", "[secret].test"],
            ),
            (
                "BÜCHER22",
                ["https://xn--bcher22-n2a.test:81/", "bücher22.test:81"],
                ["https://[secret].test:81/", "[secret].test:81"],
            ),
        ] {
            let [mut url, mut title] = page.map(str::to_owned);
            hide_page(&[password.to_owned()], None, &mut url, &mut title);
            assert_eq!([&*url, &*title], shown);
        }
        // A workflow's secret that holds one is hidden whole.
        let secret = redactor(&["Hunter22-key"]);
        let mut url = "http://hunter22-key.test/Hunter22".to_owned();
        let mut title = "Hunter22-key, Hunter22".to_owned();
        hide_page(&["Hunter22".into()], Some(&*secret), &mut url, &mut title);
        assert_eq!(url, "http://[secret].test/[secret]");
        assert_eq!(title, "[secret], [secret]");
    }

    /// An error is the engine's words around an address or a name of the page.
    #[test]
    fn an_error_hides_whole_passwords_only() {
        let held = ["Hunter22", "482", "login123"].map(str::to_owned);
        for (text, shown) in [
            (
                "http://a.test/?q=482: net::ERR_FAILED",
                "http://a.test/?q=[secret]: net::ERR_FAILED",
            ),
            (
                "load of http://hunter22.test/Hunter22?q=482",
                "load of http://[secret].test/[secret]?q=[secret]",
            ),
            // The start of one is no password, nor is a short one in a text.
            (
                "http://a.test:4820/login: revision 482",
                "http://a.test:4820/login: revision 482",
            ),
        ] {
            let mut e = ErrorBody {
                code: ErrorCode::NavigationFailed,
                message: text.to_owned(),
            };
            hide_error(&held, None, &mut e);
            assert_eq!(e.message, shown);
        }
    }

    /// The engine hides a password before the service sees the text.
    #[test]
    fn a_secret_that_holds_a_password_is_hidden_whole() {
        let held = ["Test".to_owned(), "test".to_owned()];
        let secret = redactor(&["test-key-8734"]);
        let mut url = "http://test-key-8734.test/".to_owned();
        hide_address(&held[..1], Some(&*secret), &mut url);
        assert_eq!(url, "http://[secret].[secret]/");
        // As the engine hides `test` in a frame's lowercase host.
        let typed = redactor(&["Test-key-8734"]).over([&held[1..]]).unwrap();
        let mut origin = "http://[secret]-key-8734.test".to_owned();
        typed.str(&mut origin);
        assert_eq!(origin, "http://[secret].test");
        // However the engine hid them: also a short one still in its field,
        // and never an encoded one.
        for (secret, password, shown) in [
            ("12 bluebird", "12", "[secret] bluebird"),
            ("blue 12 bird", "12", "blue [secret] bird"),
            ("bluebird 12", "12", "bluebird [secret]"),
            (
                "Hunter22-%48unter22-key",
                "Hunter22",
                "[secret]-%48unter22-key",
            ),
        ] {
            let held = [password.to_owned()];
            let r = redactor(&[secret]).over([&held[..]]).unwrap();
            for mut s in [secret.to_owned(), shown.to_owned()] {
                r.str(&mut s);
                assert_eq!(s, "[secret]");
            }
        }
        let r = secret.over([&held[..]]).unwrap();
        for shown in ["[secret]-key-8734", "test-key-8734"] {
            let mut s = format!("Echo: {shown}, [secret] and key");
            r.str(&mut s);
            assert_eq!(s, "Echo: [secret], [secret] and key");
        }
    }

    #[test]
    fn a_secret_that_shares_an_edge_with_a_password_is_hidden_whole() {
        let r = redactor(&["22-key-8734"]);
        let held = ["Hunter22", "8734-old", "Password"].map(str::to_owned);
        let r = r.over([&held[..]]).unwrap();
        for (shown, hidden) in [
            ("Your key: [secret]-key-8734.", "Your key: [secret]."),
            ("Your key: 22-key-[secret].", "Your key: [secret]."),
            ("Your key: [secret]-key-[secret].", "Your key: [secret]."),
            ("Your key: [secret]-key-8", "Your key: [secret]"),
            (
                "[secret]-keys, 22-keys, [secret] items",
                "[secret]-keys, 22-keys, [secret] items",
            ),
            // Ordinary text that only looks like the start of what is left.
            ("Password was [secret]-", "Password was [secret]-"),
            ("Section [sec", "Section [sec"),
        ] {
            let mut s = shown.to_owned();
            r.str(&mut s);
            assert_eq!(s, hidden);
        }
        // Two passwords next to each other leave two marks.
        let held = ["Hunter22", "abcd"].map(str::to_owned);
        let r = redactor(&["22abcd-key-8734"]).over([&held[..]]).unwrap();
        for (shown, hidden) in [
            ("[secret][secret]-key-8734.", "[secret]."),
            ("[secret][secret]-", "[secret][secret]-"),
        ] {
            let mut s = shown.to_owned();
            r.str(&mut s);
            assert_eq!(s, hidden);
        }
    }

    /// The engine hides a short password inside a text only while a field shows
    /// it, not one the tab held before.
    #[test]
    fn a_secret_is_hidden_whole_whichever_short_passwords_are_in_a_field() {
        let texts = |values: &[&str]| values.iter().map(|&v| v.to_owned()).collect::<Vec<_>>();
        let shown = |secret: &str, held: &[&str], fields: &[&str]| {
            let (held, fields) = (texts(held), texts(fields));
            let mut engine = Hidden::default();
            held.iter().for_each(|p| engine.add(p, hidden::MIN_COPIED));
            fields.iter().for_each(|p| engine.add(p, 1));
            let left = engine.redact(secret).unwrap();
            let r = redactor(&[secret]);
            let r = r.over([&engine.into_inside()[..]]).unwrap();
            let mut s = format!("Key: {left}.");
            r.str(&mut s);
            (left, s)
        };
        let whole = "Key: [secret].".to_owned();
        let (left, hidden) = shown("my-ab-data-key", &["a", "ab"], &["ab"]);
        assert_eq!(left, "my-[secret]-data-key");
        assert_eq!(hidden, whole);
        // One field for each digit of a PIN, after another one was typed.
        let held: Vec<_> = "0123456789".split("").filter(|d| !d.is_empty()).collect();
        let (left, hidden) = shown("key-90210-3-7", &held, &["0", "2", "7"]);
        assert_eq!(left, "key-9[secret][secret]1[secret]-3-[secret]");
        assert_eq!(hidden, whole);
        // Without its spaces, one is too short to hide inside a text.
        let (left, hidden) = shown("my-ab-data-key", &[" ab ", "data"], &[]);
        assert_eq!(left, "my-ab-[secret]-key");
        assert_eq!(hidden, whole);

        // Parts of it were read at different times.
        let held = texts(&["a", "ab"]);
        let r = redactor(&["my-ab-data-key"]);
        let r = r.over([&held[..1], &held[1..], &[]]).unwrap();
        for left in [
            "my-[secret]b-d[secret]t[secret]-key",
            "my-[secret]-data-key",
            "my-ab-data-key",
        ] {
            let mut s = left.to_owned();
            r.str(&mut s);
            assert_eq!(s, "[secret]");
        }

        // 256 short ones in fields at once take a bounded time.
        let many: Vec<_> = (0..256).map(|i| format!("{i:02x}")).collect();
        let secret = "0123456789abcdef".repeat(4);
        let many: Vec<_> = many.iter().map(String::as_str).collect();
        assert_eq!(shown(&secret, &many, &many[..128]).1, whole);
    }

    /// Several workflows typed secrets in the tab, and it keeps up to 256
    /// passwords.
    #[test]
    fn a_text_is_hidden_when_what_is_left_of_the_secrets_takes_too_long_to_find() {
        let long = |i| format!("{i:04}{}", "a".repeat(4092));
        let secrets: Vec<_> = (0..64).map(long).collect();
        let secrets: Vec<_> = secrets.iter().map(String::as_str).collect();
        let held: Vec<_> = (0..256)
            .map(|i| format!("{i}-{}", "ab".repeat(50)))
            .collect();
        let r = redactor(&secrets).over([&held[..]]).unwrap();
        let mut s = "[secret]aaaa and more".to_owned();
        r.str(&mut s);
        assert_eq!(s, "[secret]");
        // Whatever the fields showed, and for a page read too many times, or
        // often with many passwords.
        let few = ["ab".to_owned(), "a".to_owned()];
        let other: Vec<_> = (0..256)
            .map(|i| format!("{i:03}-{}", "other".repeat(5)))
            .collect();
        let own = redactor(&other.iter().map(String::as_str).collect::<Vec<_>>());
        assert!(own.over([&other[..]]).unwrap().spans("any").is_some());
        for r in [
            own.over(vec![&other[..]; MAX_READS]),
            redactor(&secrets).over([&held[..], &few]),
            redactor(&["my-key"]).over(vec![&few[..]; MAX_READS + 1]),
        ] {
            assert_eq!(r.unwrap().spans("any"), None);
        }
        // Also as part of others.
        for r in [
            r.for_address(),
            Redactor::combined([&*r, &*redactor(&["pw"])]),
        ] {
            assert_eq!(r.unwrap().spans("any"), None);
        }
    }

    /// Typing, deleting and retyping leaves short values of several lengths.
    #[test]
    fn ordinary_json_stays_within_the_budget_of_short_values() {
        let held = ["h", "hu", "hun", "hü", "hunter2"].map(str::to_owned);
        let r = Redactor::passwords(&held).unwrap();
        let item = r#"{"id":"1","sku":"A0","size":"S","c":"b","url":"~/p~/1?r=%20x","d":"A &amp; B <a href=~"x~">"},"#;
        let mut s = item.replace('~', "\\").repeat(4000);
        let before = s.clone();
        r.str(&mut s);
        assert!(s == before, "{} bytes left of {}", s.len(), before.len());
    }

    /// What ends in `%41` or holds an escape is a value as well.
    #[test]
    fn a_value_that_looks_escaped_is_found_where_it_is_escaped_itself() {
        let value = "x&y%41~n/z".replace('~', "\\");
        let r = redactor(&[&value]);
        let json = serde_json::to_string(&value).unwrap();
        let url: String = url::form_urlencoded::byte_serialize(value.as_bytes()).collect();
        let and = format!("{}u0026", '\\');
        for written in [json.replace('/', "\\/"), json.replace('&', &and), url, json] {
            let mut s = format!("a={written}");
            r.str(&mut s);
            assert!(s == "a=[secret]" || s == "a=\"[secret]\"", "{written}: {s}");
        }
    }

    /// A page can fill 256 password fields by itself, with what its traffic
    /// is made of.
    #[test]
    fn many_values_cost_no_more_than_a_few() {
        let letters = ["%", "2", "5", "4", "1", "a", "\\", "\"", "=", ":"];
        let pairs = letters
            .iter()
            .flat_map(|a| letters.map(|b| format!("{a}{b}")));
        let short: Vec<_> = pairs.collect();
        let twice: Vec<_> = short.iter().map(|v| v.repeat(3)).collect();
        let long: Vec<_> = (0..256).map(|i| format!("abc{i:03}-{i}")).collect();
        let few = Redactor::passwords(&["correct horse".to_owned()]).unwrap();
        for held in [&short, &twice, &long] {
            let many = Redactor::passwords(held).unwrap();
            for unit in ["\"\\/abcde\"", "%2525252541", "=25", "2525", "\"%2\""] {
                let s = unit.repeat((1 << 18) / unit.len());
                let ratio = cost_ratio(|| many.str(&mut s.clone()), || few.str(&mut s.clone()));
                // Looking for each value at every byte costs 10 to 28 times as much.
                assert!(ratio < 12.0, "{unit}: {ratio:.1} times the cost");
            }
        }
    }

    /// A recorded tab refuses secret workflows, and a running one refuses
    /// recordings. The service orders the steps under `Tabs::recording`.
    #[test]
    fn a_private_clip_blocks_workflows_between_samples_until_its_connection_ends() {
        let tabs = Tabs::default();
        let secret = redactor(&["pw"]);
        tabs.clip(7, "t1").unwrap();
        tabs.clip(7, "t1").unwrap();
        assert!(tabs.run("t1", &secret).is_err());
        assert!(tabs.run("t2", &secret).is_ok());
        tabs.end_clip(7);
        assert!(tabs.run("t1", &secret).is_ok());
        let running = tabs.run("t1", &secret).unwrap();
        assert!(tabs.clip(7, "t1").is_err());
        drop(running);
    }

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
                    script: None,
                    messages: None,
                }],
                missed_events: false,
                cursor: None,
                dropped: 0,
                navigated: false,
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
